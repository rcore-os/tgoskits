use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use tempfile::TempDir;

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("repo");
        fs::create_dir_all(root.join("pkg/src")).unwrap();
        fs::create_dir_all(root.join("vendor/vstd/src")).unwrap();
        fs::create_dir_all(root.join("scripts/axbuild")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            r#"[workspace]
members = ["pkg", "vendor/vstd"]
exclude = ["scripts"]
resolver = "2"
"#,
        )
        .unwrap();
        fs::write(
            root.join("pkg/Cargo.toml"),
            r#"[package]
name = "dummy-pkg"
version = "0.1.0"
edition = "2021"

[lib]
path = "src/lib.rs"

[dependencies]
vstd = { path = "../vendor/vstd", version = "=0.0.0-2026-12-20-0236", optional = true }

[features]
default = []
verus = ["dep:vstd"]

[package.metadata.verus]
verify = true

[package.metadata.tgoskits.verification]
features = ["verus"]

[[package.metadata.tgoskits.verification.properties]]
id = "dummy_property"
production = ["dummy_pkg::answer"]
proofs = ["dummy_pkg::proof_answer"]
note = "dummy_property"
"#,
        )
        .unwrap();
        fs::write(
            root.join("pkg/src/lib.rs"),
            "pub fn answer() -> u32 { 42 }\n",
        )
        .unwrap();
        fs::write(
            root.join("vendor/vstd/Cargo.toml"),
            r#"[package]
name = "vstd"
version = "0.0.0-2026-12-20-0236"
edition = "2021"

[lib]
path = "src/lib.rs"
"#,
        )
        .unwrap();
        fs::write(root.join("vendor/vstd/src/lib.rs"), "pub fn dummy() {}\n").unwrap();
        fs::write(root.join("scripts/axbuild/Cargo.toml"), "[workspace]\n").unwrap();
        fs::write(root.join(".gitignore"), "target/\n.tgos/\n").unwrap();
        let status = Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(&root)
            .status()
            .expect("cargo generate-lockfile");
        assert!(status.success(), "generate lockfile");
        let status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .expect("git init");
        assert!(status.success());
        for (key, value) in [
            ("user.name", "Verify Test"),
            ("user.email", "verify@example.invalid"),
        ] {
            let status = Command::new("git")
                .args(["config", key, value])
                .current_dir(&root)
                .status()
                .unwrap();
            assert!(status.success());
        }
        let status = Command::new("git")
            .args(["add", "."])
            .current_dir(&root)
            .status()
            .unwrap();
        assert!(status.success());
        let status = Command::new("git")
            .args(["commit", "-q", "-m", "fixture"])
            .current_dir(&root)
            .status()
            .unwrap();
        assert!(status.success());
        Self { _temp: temp, root }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_tg-xtask"))
            .args(args)
            .current_dir(&self.root)
            .output()
            .expect("run tg-xtask")
    }

    fn report_dir(&self) -> PathBuf {
        self.root.join("target/formal-verification/verus")
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn find_report(root: &Path, package: &str) -> serde_json::Value {
    let mut found = None;
    let entries = fs::read_dir(root).expect("report root");
    for entry in entries {
        let candidate = entry.unwrap().path().join(package).join("report.json");
        if candidate.is_file() {
            found = Some(candidate);
        }
    }
    let path = found.expect("report.json");
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn verify_cli_rejects_conflicting_and_unknown_selection() {
    let fixture = Fixture::new();
    let output = fixture.run(&["verify", "--package", "dummy-pkg", "--all"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("cannot be used with"));

    let output = fixture.run(&["verify", "--package", "missing-package"]);
    assert!(!output.status.success());
    let text = format!("{}{}", stdout(&output), stderr(&output));
    assert!(text.contains("unknown or unregistered verification package"));
}

#[test]
fn verify_all_keeps_required_package_set_regression() {
    let fixture = Fixture::new();
    let output = fixture.run(&["verify", "--all"]);
    assert!(!output.status.success());
    let text = format!("{}{}", stdout(&output), stderr(&output));
    assert!(text.contains("requires registered verification package"));
    assert!(!fixture.report_dir().exists());
}

#[test]
fn verify_since_with_unrelated_or_empty_diff_selects_nothing() {
    let fixture = Fixture::new();
    let output = fixture.run(&["verify", "--since", "HEAD"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("no registered verification packages affected"));

    let output = fixture.run(&["verify", "--since", "missing-ref"]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("cannot resolve verification diff base"));
}

#[test]
fn verify_trust_violation_writes_report_and_fails() {
    let fixture = Fixture::new();
    fs::write(
        fixture.root.join("pkg/src/lib.rs"),
        "#[verifier::external_body]\npub fn answer() -> u32 { 42 }\n",
    )
    .unwrap();
    let output = fixture.run(&["verify", "--package", "dummy-pkg"]);
    assert!(!output.status.success());
    let report = find_report(&fixture.report_dir(), "dummy-pkg");
    assert_eq!(report["ok"], false);
    let findings = report["findings"].as_array().unwrap();
    assert!(
        findings
            .iter()
            .any(|finding| finding["category"] == "trust"),
        "{findings:?}"
    );
    assert!(stdout(&output).contains("PASS") == false);
}
