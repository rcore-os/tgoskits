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
fn test_query_does_not_open_a_managed_run() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("tools/hardware-kit")).unwrap();
    for query in [
        &["test", "check"][..],
        &[
            "test", "qemu", "--os", "starry", "--arch", "riscv64", "--plan", "--json",
        ],
        &["starry", "test", "qemu", "--list"],
    ] {
        let result = cli(root, &["execute", "--"]).args(query).output().unwrap();
        assert!(!result.status.success(), "{query:?}");
        assert!(result.stdout.is_empty(), "{query:?}");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("测试查询不会生成运行记录"),
            "{query:?}: {:?}",
            result.stderr
        );
        assert!(!root.join(".tgos").exists(), "{query:?}");
    }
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

#[test]
fn experiment_clones_and_endpoint_overrides_are_per_run() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir_all(root.join("tools/hardware-kit")).unwrap();
    let base = root.join(".tgos/experiments/base");
    fs::create_dir_all(&base).unwrap();
    fs::write(base.join("experiment.toml"), "os='starry'\nkind='board'").unwrap();
    fs::write(base.join("build.toml"), "log='Info'").unwrap();
    fs::write(base.join("board.toml"), "board_type='test'").unwrap();
    let task = root.join("task");
    fs::write(
        &task,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > args\ncat \"$6\" > selected\n",
    )
    .unwrap();
    fs::set_permissions(&task, fs::Permissions::from_mode(0o700)).unwrap();
    let execute = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tg-studio"))
            .current_dir(root)
            .env("TG_XTASK", &task)
            .env_remove("TG_EXECUTION_DIR")
            .arg("experiment")
            .args(args)
            .output()
            .unwrap()
    };
    assert!(execute(&["clone", "base", "fork"]).status.success());
    assert!(!execute(&["clone", "base", "fork"]).status.success());
    fs::write(base.join("board.toml"), "board_type='changed'").unwrap();
    for (server, expected) in [
        (
            Some("https://lab.example.org:9443"),
            "--server\nhttps://lab.example.org:9443/\n--port\n9443\n",
        ),
        (Some("local"), "--server\nlocal://service/\n"),
        (None, ""),
    ] {
        let mut args = vec!["run", "fork"];
        if let Some(server) = server {
            args.extend(["--server", server]);
        }
        let result = execute(&args);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let actual = fs::read_to_string(root.join("args")).unwrap();
        assert_eq!(
            actual.lines().skip(6).collect::<Vec<_>>(),
            expected.lines().collect::<Vec<_>>()
        );
        assert_eq!(
            fs::read_to_string(root.join("selected")).unwrap(),
            "board_type='test'"
        );
    }
    assert!(
        !execute(&[
            "run",
            "fork",
            "--server",
            "https://user:password@lab.example.org"
        ])
        .status
        .success()
    );
}

#[test]
fn ordinary_execution_links_to_a_node_without_a_device_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    setup(root);
    let id = uuid::Uuid::new_v4().to_string();
    let dir = root.join(".tgos/runs").join(&id);
    fs::create_dir_all(&dir).unwrap();
    let args = [
        "node",
        "attach",
        "--plan",
        "qemu-input",
        "--node",
        "inspect",
        "--run",
        &id,
    ];
    let publish = |workspace: Value| {
        fs::write(
            dir.join("run.json"),
            json!({"id":id,"workspace":workspace,"ended":1,"exit":0}).to_string(),
        )
        .unwrap()
    };
    publish(json!(uuid::Uuid::new_v4()));
    assert!(!cli(root, &args).output().unwrap().status.success());
    publish(run(root, &["plan", "list"])["workspace"].clone());
    run(root, &args);
    run(root, &args);
    let state = run(root, &["plan", "list"]);
    assert_eq!(state["links"].as_array().unwrap().len(), 1);
    assert_eq!(state["links"][0]["run"], id);
    assert!(state["links"][0]["job"].is_null());
    assert_eq!(state["events"][0]["kind"], "attach");
}

#[test]
fn interactive_presets_and_application_checks_keep_separate_run_configs() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir_all(root.join("tools/hardware-kit")).unwrap();
    let case = root.join("apps/starry/qemu/example");
    fs::create_dir_all(&case).unwrap();
    let original = case.join("qemu-x86_64.toml");
    fs::write(&original, "timeout=30").unwrap();
    let templates = root.join("platforms/axplat-dyn/boards/qemu-x86_64/starry");
    fs::create_dir_all(&templates).unwrap();
    let system = templates.join("qemu-x86_64.toml");
    let settings = r#"args=["-nographic"]
uefi=true
timeout=60
fail_regex=["panic"]
[[shell_check_steps]]
shell_cmd="run"
success_regex=["done"]
"#;
    fs::write(&system, settings).unwrap();
    let task = root.join("task");
    fs::write(
        &task,
        r#"#!/bin/sh
set -eu
case "$*" in
  'starry config ls') echo '[{"board":"qemu-x86_64","name":"qemu-x86_64","target":"x86_64-unknown-none"}]' ;;
  'starry defconfig qemu-x86_64 --output '*) echo 'target="x86_64-unknown-none"' > "$5" ;;
  'starry qemu --config '*)
    test "$AXBUILD_NO_SNAPSHOT" = 1
    grep -q x86_64 "$4"
    cat "$6" > executed ;;
  'starry app list --kind qemu') printf 'qemu\tqemu/example prebuild\n' ;;
  'starry app qemu -t qemu/example --arch x86_64 --qemu-config '*)
    test "$AXBUILD_NO_SNAPSHOT" = 1
    cat "$9" > executed ;;
  *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&task, fs::Permissions::from_mode(0o700)).unwrap();
    let execute = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tg-studio"))
            .env("TG_XTASK", &task)
            .env_remove("AXBUILD_NO_SNAPSHOT")
            .env_remove("TG_EXECUTION_DIR")
            .current_dir(root)
            .arg("experiment")
            .args(args)
            .output()
            .unwrap()
    };
    let create = |name, arch| {
        execute(&[
            "create",
            name,
            "--os",
            "starry",
            "--app",
            "qemu/example",
            "--arch",
            arch,
        ])
    };
    assert!(!create("wrong", "aarch64").status.success());
    assert!(create("demo", "x86_64").status.success());
    let shell = execute(&[
        "create",
        "shell",
        "--os",
        "starry",
        "--preset",
        "qemu-x86_64",
    ]);
    assert!(
        shell.status.success(),
        "{}",
        String::from_utf8_lossy(&shell.stderr)
    );
    let desktop = root.join("apps/starry/ubuntu-desktop");
    fs::create_dir_all(&desktop).unwrap();
    let original_display = r#"args=["-display","gtk","-monitor","none","-serial","stdio"]
timeout=0
uefi=true"#;
    fs::write(desktop.join("qemu-x86_64.toml"), original_display).unwrap();
    fs::write(
        desktop.join("build-x86_64-unknown-none.toml"),
        r#"target="x86_64-unknown-none""#,
    )
    .unwrap();
    assert!(
        execute(&[
            "create",
            "desktop",
            "--os",
            "starry",
            "--preset",
            "ubuntu-desktop"
        ])
        .status
        .success()
    );
    let shown = execute(&["show", "desktop"]);
    let experiment: Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(
        experiment["qemu"],
        json!({"args":["-serial","stdio","-vnc","none"],"uefi":true,"timeout":0})
    );
    assert_eq!(
        fs::read_to_string(desktop.join("qemu-x86_64.toml")).unwrap(),
        original_display
    );
    assert!(!root.join("executed").exists());
    assert!(execute(&["run", "shell"]).status.success());
    let qemu: toml::Table =
        toml::from_str(&fs::read_to_string(root.join("executed")).unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(qemu).unwrap(),
        serde_json::json!({
            "args": ["-nographic", "-snapshot"], "uefi": true, "fail_regex": []
        })
    );
    assert_eq!(fs::read_to_string(system).unwrap(), settings);
    fs::write(root.join(".tgos/experiments/demo/qemu.toml"), "timeout=42").unwrap();
    let run = execute(&["run", "demo"]);
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(
        fs::read_to_string(root.join("executed")).unwrap(),
        "timeout=42"
    );
    assert_eq!(fs::read_to_string(original).unwrap(), "timeout=30");
}
