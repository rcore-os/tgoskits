//! Exercise the public CLI in isolated workspaces without a writable user registry.
#![cfg(target_os = "linux")]
use std::{fs, io::Read, path::Path, process::Command};

use serde_json::{Value, json};

fn cli(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tg-studio"));
    cmd.current_dir(root)
        .env("XDG_STATE_HOME", "/proc/self/no-studio-state")
        .arg("hardware")
        .args(args);
    cmd
}
fn run(root: &Path, args: &[&str]) -> Value {
    let result = cli(root, args).output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}
fn setup(root: &Path) -> Value {
    fs::create_dir_all(root.join("tools/hardware-kit")).unwrap();
    let mut p: Value =
        serde_json::from_slice(include_bytes!("../examples/qemu-input.json")).unwrap();
    p["stages"] = json!([{"id":"start","title":"准备"}]);
    p["steps"][0]["stage"] = json!("start");
    fs::write(root.join("plan.json"), p.to_string()).unwrap();
    run(root, &["plan", "check", "plan.json"]);
    assert!(!root.join(".tgos").exists());
    run(root, &["plan", "create", "--file", "plan.json"]);
    p
}

#[test]
fn concurrent_progress_revision_rollback_and_history() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut plan = setup(root);
    let mut children = ["inspect", "prepare"].map(|id| {
        cli(
            root,
            &[
                "node",
                "update",
                "--plan",
                "qemu-input",
                "--node",
                id,
                "--status",
                "running",
                "--message",
                id,
            ],
        )
        .spawn()
        .unwrap()
    });
    for child in &mut children {
        assert!(child.wait().unwrap().success());
    }
    let state = run(root, &["plan", "list"]);
    let prefix = format!(
        "tgos://workspace/{}/plan/qemu-input",
        state["workspace"].as_str().unwrap()
    );
    let stage = run(root, &["context", &format!("{prefix}/stage/start")]);
    assert_eq!(stage["selected"][0]["message"], "inspect");
    assert_eq!(stage["plan"]["steps"][1]["message"], "prepare");
    plan["revision"] = json!(3);
    plan["steps"][0]["id"] = json!("audit");
    plan["steps"][0]["replaces"] = json!(["inspect"]);
    plan["steps"][1]["needs"] = json!(["audit"]);
    let apply = ["plan", "apply", "--file", "plan.json"];
    fs::write(root.join("plan.json"), plan.to_string()).unwrap();
    run(root, &apply);
    let error = cli(root, &apply).output().unwrap();
    assert!(!error.status.success() && String::from_utf8_lossy(&error.stderr).contains("版本冲突"));
    let result = run(root, &["context", &format!("{prefix}/node/inspect?rev=2")]);
    assert_eq!(result["revision_changed"], true);
    assert_eq!(result["selected"], json!([]));
    assert_eq!(result["replaced_by"], json!(["audit"]));
    assert_eq!(result["plan"]["steps"][1]["status"], "pending");
    let before = run(root, &["plan", "list"]);
    plan["revision"] = json!(4);
    plan["steps"][0]["id"] = json!("inspect");
    plan["steps"][0]["replaces"] = json!(["audit"]);
    plan["steps"][1]["needs"] = json!(["inspect"]);
    fs::write(root.join("plan.json"), plan.to_string()).unwrap();
    assert!(!cli(root, &apply).output().unwrap().status.success());
    assert_eq!(run(root, &["plan", "list"]), before);
}

#[test]
fn moved_workspace_keeps_snapshots_copy_cannot_claim_them() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("original");
    setup(&root);
    let file = root.join("debug.bin");
    let attach = [
        "node",
        "attach",
        "--plan",
        "qemu-input",
        "--node",
        "inspect",
        "--file",
        "debug.bin",
    ];
    for bytes in ["", "ok", "ok"] {
        fs::write(&file, bytes).unwrap();
        run(&root, &attach);
    }
    fs::remove_file(&file).unwrap();
    let outside = tmp.path().join("outside");
    fs::write(&outside, b"not evidence").unwrap();
    std::os::unix::fs::symlink(outside, &file).unwrap();
    assert!(!cli(&root, &attach).output().unwrap().status.success());
    let state = run(&root, &["plan", "list"]);
    let reference = format!(
        "tgos://workspace/{}/plan/qemu-input/node/inspect",
        state["workspace"].as_str().unwrap()
    );
    let moved = tmp.path().join("moved");
    fs::rename(&root, &moved).unwrap();
    let context = run(&moved, &["context", &reference]);
    let files = context["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0]["size"], 2);
    assert_eq!(files[1]["size"], 0);
    run(&moved, &["export", "--output", "result.zip"]);
    let mut bundle =
        zip::ZipArchive::new(fs::File::open(moved.join("result.zip")).unwrap()).unwrap();
    let mut read = |name: &str| {
        let mut bytes = Vec::new();
        bundle
            .by_name(name)
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        bytes
    };
    assert!(
        String::from_utf8(read("report.md"))
            .unwrap()
            .contains("debug.bin · 0 B")
    );
    let report: Value = serde_json::from_slice(&read("report.json")).unwrap();
    assert_eq!(report["export_version"], 2);
    for (file, expected) in files.iter().zip(["ok", ""]) {
        assert_eq!(
            read(&format!("evidence/{}.bin", file["id"])),
            expected.as_bytes()
        );
    }
    fs::create_dir_all(root.join("tools/hardware-kit")).unwrap();
    fs::create_dir_all(root.join(".tgos/studio")).unwrap();
    for name in [".tgos/studio/studio.db", ".tgos/studio/workspace.json"] {
        fs::copy(moved.join(name), root.join(name)).unwrap();
    }
    let copy = run(&root, &["plan", "list"]);
    assert_ne!(copy["workspace"], state["workspace"]);
    assert_eq!(copy["plans"], state["plans"]);
    assert_eq!(copy["files"], json!([]));
    let error = cli(&root, &["context", &reference]).output().unwrap();
    assert!(String::from_utf8_lossy(&error.stderr).contains("工作区不匹配"));
}
