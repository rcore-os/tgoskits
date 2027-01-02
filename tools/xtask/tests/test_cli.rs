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
            assert!(String::from_utf8_lossy(&result.stdout).contains("--arch"));
            assert!(!service.exists());
            assert!(!temp.path().join(".tgos").exists());
        }
    }
}
