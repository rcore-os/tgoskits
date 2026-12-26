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
            ("commit.gpgsign", "false"),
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

#[cfg(unix)]
fn find_run_report(root: &Path) -> serde_json::Value {
    let mut found = None;
    let entries = fs::read_dir(root).expect("report root");
    for entry in entries {
        let candidate = entry.unwrap().path().join("report.json");
        if candidate.is_file() {
            found = Some(candidate);
        }
    }
    let path = found.expect("run report.json");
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

#[cfg(unix)]
mod fake_verifier_tests {
    use std::{env, ffi::OsString, os::unix::fs::PermissionsExt};

    use super::*;

    struct MultiPackageFixture {
        _temp: TempDir,
        root: PathBuf,
        bin_dir: PathBuf,
    }

    fn which(program: &str) -> PathBuf {
        let path = env::var_os("PATH").expect("PATH");
        env::split_paths(&path)
            .map(|dir| dir.join(program))
            .find(|candidate| candidate.is_file())
            .unwrap_or_else(|| panic!("{program} not found in PATH"))
    }

    fn write_executable(path: &Path, contents: &str) {
        fs::write(path, contents).unwrap();
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).unwrap();
    }

    fn git(root: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .expect("git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    impl MultiPackageFixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().expect("tempdir");
            let root = temp.path().join("repo");
            let bin_dir = temp.path().join("fake-bin");
            fs::create_dir_all(&bin_dir).unwrap();
            for dir in [
                "dep-pkg/src",
                "mid-pkg/src",
                "top-pkg/src",
                "vendor/vstd/src",
                "scripts/axbuild",
            ] {
                fs::create_dir_all(root.join(dir)).unwrap();
            }
            fs::write(
                root.join("Cargo.toml"),
                r#"[workspace]
members = ["dep-pkg", "mid-pkg", "top-pkg", "vendor/vstd"]
exclude = ["scripts"]
resolver = "2"
"#,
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

[features]
alloc = []
"#,
            )
            .unwrap();
            fs::write(root.join("vendor/vstd/src/lib.rs"), "pub fn dummy() {}\n").unwrap();
            fs::write(
                root.join("dep-pkg/Cargo.toml"),
                r#"[package]
name = "dep-pkg"
version = "0.1.0"
edition = "2021"

[lib]
path = "src/lib.rs"

[dependencies]
vstd = { path = "../vendor/vstd", version = "=0.0.0-2026-12-20-0236", optional = true, features = ["alloc"] }

[features]
default = []
verus = ["dep:vstd"]

[package.metadata.verus]
verify = true

[package.metadata.tgoskits.verification]
features = ["verus"]

[[package.metadata.tgoskits.verification.properties]]
id = "dep_property"
production = ["dep_pkg::answer"]
proofs = ["dep_pkg::proof_answer"]
note = "dep_property"
"#,
            )
            .unwrap();
            fs::write(
                root.join("dep-pkg/src/lib.rs"),
                "pub fn answer() -> u32 { 42 }\n",
            )
            .unwrap();
            fs::write(
                root.join("mid-pkg/Cargo.toml"),
                r#"[package]
name = "mid-pkg"
version = "0.1.0"
edition = "2021"

[lib]
path = "src/lib.rs"

[dependencies]
dep-pkg = { path = "../dep-pkg" }
vstd = { path = "../vendor/vstd", version = "=0.0.0-2026-12-20-0236", optional = true, features = ["alloc"] }

[features]
default = []
verus = ["dep:vstd", "dep-pkg/verus"]

[package.metadata.verus]
verify = true

[package.metadata.tgoskits.verification]
features = ["verus"]

[[package.metadata.tgoskits.verification.properties]]
id = "mid_property"
production = ["mid_pkg::answer"]
proofs = ["mid_pkg::proof_answer"]
note = "mid_property"
"#,
            )
            .unwrap();
            fs::write(
                root.join("mid-pkg/src/lib.rs"),
                "pub fn answer() -> u32 { dep_pkg::answer() }\n",
            )
            .unwrap();
            fs::write(
                root.join("top-pkg/Cargo.toml"),
                r#"[package]
name = "top-pkg"
version = "0.1.0"
edition = "2021"

[lib]
path = "src/lib.rs"

[dependencies]
mid-pkg = { path = "../mid-pkg" }
vstd = { path = "../vendor/vstd", version = "=0.0.0-2026-12-20-0236", optional = true, features = ["alloc"] }

[features]
default = []
verus = ["dep:vstd", "mid-pkg/verus"]

[package.metadata.verus]
verify = true

[package.metadata.tgoskits.verification]
features = ["verus"]

[[package.metadata.tgoskits.verification.properties]]
id = "top_property"
production = ["top_pkg::answer"]
proofs = ["top_pkg::proof_answer"]
note = "top_property"
"#,
            )
            .unwrap();
            fs::write(
                root.join("top-pkg/src/lib.rs"),
                "pub fn answer() -> u32 { mid_pkg::answer() }\n",
            )
            .unwrap();
            fs::write(root.join("scripts/axbuild/Cargo.toml"), "[workspace]\n").unwrap();
            fs::write(root.join(".gitignore"), "target/\n.tgos/\n").unwrap();

            let status = Command::new("cargo")
                .args(["generate-lockfile", "--offline"])
                .current_dir(&root)
                .status()
                .expect("cargo generate-lockfile");
            assert!(status.success(), "generate lockfile");

            git(&root, &["init", "-q"]);
            git(&root, &["config", "user.name", "Verify Test"]);
            git(&root, &["config", "user.email", "verify@example.invalid"]);
            git(&root, &["config", "commit.gpgsign", "false"]);
            git(&root, &["add", "."]);
            git(&root, &["commit", "-q", "-m", "fixture"]);

            let canonical_root = root.canonicalize().expect("canonical root");
            let real_cargo = which("cargo");
            let real_rustc = which("rustc");
            let real_git = which("git");

            write_executable(&bin_dir.join("cargo-verus"), "#!/bin/sh\nexit 0\n");
            write_executable(
                &bin_dir.join("verus"),
                "#!/bin/sh\nprintf 'Verus\n  Version: 0.2026.12.20.7c69201\n  Commit: \
                 7c69201dc9760da87be2306d74fc2f281a4fbf50\n'\n",
            );
            write_executable(
                &bin_dir.join("z3"),
                "#!/bin/sh\nprintf 'Z3 version 4.16.0 - 64 bit\n'\n",
            );
            write_executable(
                &bin_dir.join("rustc"),
                &format!(
                    "#!/bin/sh\nif [ \"${{1:-}}\" = \"--version\" ] && [ \
                     \"${{RUSTUP_TOOLCHAIN:-}}\" = \"1.100.1\" ]; then\n  printf 'rustc 1.100.1 \
                     (20ddd0171 2026-11-25)\n'\n  exit 0\nfi\nexec '{}' \"$@\"\n",
                    real_rustc.display()
                ),
            );
            write_executable(
                &bin_dir.join("cargo"),
                &format!(
                    r#"#!/bin/sh
if [ "${{1:-}}" = "metadata" ]; then
  has_features=0
  for arg in "$@"; do
    if [ "$arg" = "--features" ]; then
      has_features=1
    fi
  done
  if [ "$has_features" = "1" ]; then
    printf '{{"packages":[{{"name":"vstd","version":"0.0.0-2026-12-20-0236","source":"registry+https://github.com/rust-lang/crates.io-index"}}]}}\n'
    exit 0
  fi
  unset RUSTUP_TOOLCHAIN
  exec '{real_cargo}' "$@"
fi
if [ "${{1:-}}" = "tree" ]; then
  pkg=""
  while [ $# -gt 0 ]; do
    if [ "$1" = "-p" ]; then
      shift
      pkg="${{1:-}}"
      break
    fi
    shift
  done
  printf '0|%s v0.1.0 ({root}/%s)|verus\n' "$pkg" "$pkg"
  printf '1|vstd v0.0.0-2026-12-20-0236|alloc\n'
  exit 0
fi
if [ "${{1:-}}" = "verus" ]; then
  pkg=""
  while [ $# -gt 0 ]; do
    if [ "$1" = "-p" ]; then
      shift
      pkg="${{1:-}}"
      break
    fi
    shift
  done
  if [ -n "${{FAKE_VERUS_LOG:-}}" ]; then
    printf '%s\n' "$pkg" >> "$FAKE_VERUS_LOG"
  fi
  case "$pkg" in
    dep-pkg) crate="dep_pkg"; note="dep_property" ;;
    mid-pkg) crate="mid_pkg"; note="mid_property" ;;
    top-pkg) crate="top_pkg"; note="top_property" ;;
    *) exit 1 ;;
  esac
  printf 'verification results:: 2 verified, 0 errors\n'
  printf '{{"verus":{{"version":"0.2026.12.20.7c69201","commit":"7c69201dc9760da87be2306d74fc2f281a4fbf50","platform":{{"os":"linux","arch":"x86_64"}},"profile":"release","toolchain":"1.100.1-x86_64-unknown-linux-gnu"}},"verification-results":{{"success":true,"errors":0,"verified":2,"encountered-error":false,"encountered-vir-error":false,"is-verifying-entire-crate":true}},"func-details":{{"%s::answer":{{"obligation_proof_notes":["%s"],"failed_proof_notes":[]}},"%s::proof_answer":{{"obligation_proof_notes":[],"failed_proof_notes":[]}}}}}}\n' "$crate" "$note" "$crate"
  exit 0
fi
unset RUSTUP_TOOLCHAIN
exec '{real_cargo}' "$@"
"#,
                    real_cargo = real_cargo.display(),
                    root = canonical_root.display()
                ),
            );
            write_executable(
                &bin_dir.join("git"),
                &format!(
                    r#"#!/bin/sh
if [ -n "${{FAKE_MUTATE_AFTER_PKG:-}}" ] && [ -n "${{FAKE_MUTATE_FILE:-}}" ] && [ -n "${{FAKE_MUTATE_DONE:-}}" ] && [ ! -f "$FAKE_MUTATE_DONE" ]; then
  for report in '{root}'/target/formal-verification/verus/run-*/"$FAKE_MUTATE_AFTER_PKG"/report.json; do
    if [ -f "$report" ]; then
      printf '%s\n' "${{FAKE_MUTATE_APPEND:-// mutated}}" >> "$FAKE_MUTATE_FILE"
      : > "$FAKE_MUTATE_DONE"
      break
    fi
  done
fi
exec '{real_git}' "$@"
"#,
                    root = canonical_root.display(),
                    real_git = real_git.display()
                ),
            );
            Self {
                _temp: temp,
                root,
                bin_dir,
            }
        }

        fn run(&self, args: &[&str], extra_envs: &[(&str, &str)]) -> Output {
            let mut paths = vec![self.bin_dir.clone()];
            if let Some(existing) = env::var_os("PATH") {
                paths.extend(env::split_paths(&existing));
            }
            let joined_path: OsString = env::join_paths(paths).expect("join PATH");
            let mut command = Command::new(env!("CARGO_BIN_EXE_tg-xtask"));
            command
                .args(args)
                .current_dir(&self.root)
                .env("PATH", joined_path)
                .env_remove("VERUS_Z3_PATH");
            for (key, value) in extra_envs {
                command.env(key, value);
            }
            command.output().expect("run tg-xtask")
        }

        fn report_dir(&self) -> PathBuf {
            self.root.join("target/formal-verification/verus")
        }
    }

    #[test]
    fn multi_package_same_source_passes_with_unified_run_source() {
        let fixture = MultiPackageFixture::new();
        let verus_log = fixture._temp.path().join("verus.log");
        let output = fixture.run(
            &["verify", "--package", "top-pkg"],
            &[("FAKE_VERUS_LOG", verus_log.to_str().unwrap())],
        );
        assert!(
            output.status.success(),
            "stdout:\n{}\nstderr:\n{}",
            stdout(&output),
            stderr(&output)
        );
        let executed = fs::read_to_string(&verus_log).unwrap();
        assert_eq!(
            executed.lines().collect::<Vec<_>>(),
            vec!["dep-pkg", "mid-pkg", "top-pkg"]
        );

        let run_report = find_run_report(&fixture.report_dir());
        assert_eq!(run_report["ok"], true);
        assert_eq!(run_report["stale_source"], false);
        assert_eq!(run_report["run_source"], run_report["source_after"]);

        for pkg in ["dep-pkg", "mid-pkg", "top-pkg"] {
            let report = find_report(&fixture.report_dir(), pkg);
            assert_eq!(report["ok"], true, "{pkg}: {report}");
            assert_eq!(report["stale_source"], false, "{pkg}: {report}");
            assert_eq!(report["run_source"], run_report["run_source"], "{pkg}");
            assert_eq!(report["source"], run_report["run_source"], "{pkg}");
            assert_eq!(report["source_after"], run_report["run_source"], "{pkg}");
        }
    }

    #[test]
    fn mid_run_source_change_between_packages_rejects_mixed_proof_set() {
        for (relative_path, line) in [
            ("dep-pkg/src/lib.rs", "// changed between packages"),
            ("Cargo.lock", "# mutated lockfile"),
        ] {
            let fixture = MultiPackageFixture::new();
            let verus_log = fixture._temp.path().join("verus.log");
            let mutate_done = fixture._temp.path().join("mutated.flag");
            let mutate_file = fixture.root.join(relative_path);
            let output = fixture.run(
                &["verify", "--package", "top-pkg"],
                &[
                    ("FAKE_VERUS_LOG", verus_log.to_str().unwrap()),
                    ("FAKE_MUTATE_AFTER_PKG", "dep-pkg"),
                    ("FAKE_MUTATE_FILE", mutate_file.to_str().unwrap()),
                    ("FAKE_MUTATE_APPEND", line),
                    ("FAKE_MUTATE_DONE", mutate_done.to_str().unwrap()),
                ],
            );
            assert!(
                !output.status.success(),
                "{relative_path}: expected non-zero exit\nstdout:\n{}\nstderr:\n{}",
                stdout(&output),
                stderr(&output)
            );
            let executed = fs::read_to_string(&verus_log).unwrap();
            assert_eq!(
                executed.lines().collect::<Vec<_>>(),
                vec!["dep-pkg"],
                "{relative_path}: only dep-pkg should have executed Verus"
            );

            let dep_report = find_report(&fixture.report_dir(), "dep-pkg");
            let mid_report = find_report(&fixture.report_dir(), "mid-pkg");
            let top_report = find_report(&fixture.report_dir(), "top-pkg");
            let run_report = find_run_report(&fixture.report_dir());

            assert_eq!(dep_report["ok"], true, "{relative_path}: {dep_report}");
            assert_eq!(dep_report["stale_source"], false, "{relative_path}");
            assert_eq!(dep_report["run_source"], run_report["run_source"]);

            assert_eq!(mid_report["ok"], false, "{relative_path}: {mid_report}");
            assert_eq!(mid_report["stale_source"], true, "{relative_path}");
            assert_eq!(mid_report["observed"]["executed"], false, "{relative_path}");
            assert_eq!(mid_report["run_source"], run_report["run_source"]);
            assert_ne!(mid_report["source"], run_report["run_source"]);
            assert!(
                mid_report["findings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|finding| finding["category"] == "stale"),
                "{relative_path}: {mid_report}"
            );

            assert_eq!(top_report["ok"], false, "{relative_path}: {top_report}");
            assert_eq!(top_report["blocked"], true, "{relative_path}");
            assert_eq!(top_report["blocked_by"], serde_json::json!(["mid-pkg"]));
            assert_eq!(top_report["run_source"], run_report["run_source"]);

            assert_eq!(run_report["ok"], false, "{relative_path}: {run_report}");
            assert_eq!(run_report["stale_source"], true, "{relative_path}");
            assert_ne!(run_report["run_source"], run_report["source_after"]);
            assert!(
                run_report["findings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|finding| finding["category"] == "stale"),
                "{relative_path}: {run_report}"
            );
        }
    }

    #[test]
    fn hidden_git_index_flag_fails_run_before_executing_verus() {
        let fixture = MultiPackageFixture::new();
        let verus_log = fixture._temp.path().join("verus.log");
        git(
            &fixture.root,
            &["update-index", "--assume-unchanged", "dep-pkg/src/lib.rs"],
        );
        let output = fixture.run(
            &["verify", "--package", "top-pkg"],
            &[("FAKE_VERUS_LOG", verus_log.to_str().unwrap())],
        );
        assert!(!output.status.success());
        assert!(
            !verus_log.exists(),
            "Verus must not execute when run source is invalid"
        );

        let dep_report = find_report(&fixture.report_dir(), "dep-pkg");
        let run_report = find_run_report(&fixture.report_dir());
        assert_eq!(dep_report["ok"], false);
        assert_eq!(run_report["ok"], false);
        assert_eq!(run_report["stale_source"], true);
        assert!(
            run_report["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|finding| finding["category"] == "incomplete"),
            "{run_report}"
        );
    }
}
