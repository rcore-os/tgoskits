#![cfg(target_os = "linux")]

use std::{fs, process::Command};

#[test]
fn qemu_help_never_opens_a_service_or_run_record() {
    let temp = tempfile::tempdir().unwrap();
    let execution = temp.path().join("parent-run");
    fs::create_dir(&execution).unwrap();
    let service = execution.join("service");
    for args in [&["test", "qemu"][..], &["starry", "test", "qemu"]] {
        for inherited in [false, true] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_tg-xtask"));
            command
                .current_dir(temp.path())
                .args(args)
                .arg("--help")
                .env("TG_STUDIO_MANAGED", "1")
                .env_remove("TG_EXECUTION_DIR")
                .env_remove("OSTOOL_SERVICE_DIR");
            if inherited {
                command
                    .env("TG_EXECUTION_DIR", &execution)
                    .env("OSTOOL_SERVICE_DIR", &service);
            }
            let result = command.output().unwrap();
            assert!(
                result.status.success(),
                "{args:?} inherited={inherited}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            let help = String::from_utf8_lossy(&result.stdout);
            assert!(help.contains("--arch"));
            assert_eq!(help.contains("--portable"), args[0] == "test");
            assert!(!service.exists());
            assert!(!temp.path().join(".tgos").exists());
        }
    }
}

#[test]
fn product_board_plan_needs_no_ci_and_reports_optional_skip() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let marker = root.join("tools/axbuild");
    let board = root.join("tests/system/starry/board/test-bed");
    fs::create_dir_all(&marker).unwrap();
    fs::create_dir_all(board.join("wireless")).unwrap();
    fs::write(marker.join("Cargo.toml"), "").unwrap();
    fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = []").unwrap();
    fs::write(
        board.join("build-aarch64-unknown-none-softfloat.toml"),
        "target = 'aarch64-unknown-none-softfloat'",
    )
    .unwrap();
    fs::write(
        board.join("wireless/board-test-bed.toml"),
        "board_type = 'test-bed'\n[[shell_check_steps]]\nshell_cmd = 'check'\nsuccess_regex = \
         ['OK']",
    )
    .unwrap();
    fs::write(
        board.join("wireless/suite-policy.toml"),
        "[member.wireless]\noptional_env = ['TEST_CLI_WIFI']",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_tg-xtask"))
        .current_dir(root)
        .args([
            "test", "board", "--os", "starry", "--board", "test-bed", "--plan", "--json",
        ])
        .env("TG_STUDIO_MANAGED", "1")
        .env_remove("TG_EXECUTION_DIR")
        .env_remove("OSTOOL_SERVICE_DIR")
        .env_remove("TEST_CLI_WIFI")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let plan: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let [record] = &plan["records"].as_array().unwrap()[..] else {
        panic!("expected one discovered member");
    };
    assert_eq!(plan["schema_version"], 2);
    assert_eq!(record["id"], "wireless");
    assert_eq!(record["decision"], "skipped");
    assert_eq!(
        record["reason"][0],
        "missing optional environment: TEST_CLI_WIFI"
    );
    assert!(record.get("owner").is_none());
    for path in [".github", "target", ".tgos"] {
        assert!(!root.join(path).exists());
    }
}
