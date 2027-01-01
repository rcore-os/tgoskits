use std::{
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

const TARGET: &str = "riscv32imac-unknown-none-elf";
static NEXT_OUTPUT: AtomicUsize = AtomicUsize::new(0);

fn check(cfgs: &[&str]) -> std::process::Output {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let mut cmd = Command::new(rustc);
    cmd.args([
        "--edition=2024",
        "--crate-type=lib",
        "--crate-name=ax_atomic",
        "--emit=metadata",
        "--target",
        TARGET,
        "-o",
    ])
    .arg(std::env::temp_dir().join(format!(
        "ax-atomic-mode-{}-{}.rmeta",
        std::process::id(),
        NEXT_OUTPUT.fetch_add(1, Ordering::Relaxed)
    )))
    .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs"));
    for cfg in cfgs {
        cmd.args(["--cfg", cfg]);
    }
    cmd.output().expect("failed to invoke rustc")
}

#[test]
fn conflicting_bare_modes_fail_to_compile() {
    let output = check(&[
        r#"ax_atomic_mode="bare_m_single""#,
        r#"ax_atomic_mode="bare_s_single""#,
    ]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "both bare modes compiled successfully:\n{stderr}"
    );
    assert!(
        stderr.contains("mutually exclusive"),
        "missing mutual-exclusion diagnostic:\n{stderr}"
    );
}

#[test]
fn missing_mode_fails_to_compile() {
    let output = check(&[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "missing bare mode compiled successfully:\n{stderr}"
    );
    assert!(
        stderr.contains("require axbuild to pass"),
        "missing mode diagnostic:\n{stderr}"
    );
}

#[test]
fn smp_modes_fail_to_compile() {
    for cfg in [
        r#"ax_atomic_mode="bare_m_smp""#,
        r#"ax_atomic_mode="bare_s_smp""#,
    ] {
        let output = check(&[cfg]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "{cfg} compiled successfully:\n{stderr}"
        );
        assert!(
            stderr.contains("multi-hart"),
            "missing multi-hart diagnostic for {cfg}:\n{stderr}"
        );
    }
}

#[test]
fn single_bare_modes_compile_individually() {
    for cfg in [
        r#"ax_atomic_mode="bare_m_single""#,
        r#"ax_atomic_mode="bare_s_single""#,
    ] {
        let output = check(&[cfg]);
        assert!(
            output.status.success(),
            "{cfg} failed to compile:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
