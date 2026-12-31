//! Explicit host interoperability checks, separate from the fast std suite.
use std::{path::Path, process::Command};

use anyhow::{Context, ensure};

/// Run each former std profile independently so Cargo cannot unify the cache modes.
pub(super) fn filesystem_images(root: &Path) -> anyhow::Result<()> {
    ensure!(
        cfg!(target_os = "linux"),
        "filesystem image tests require a Linux host"
    );
    let mut paths =
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect::<Vec<_>>();
    paths.extend(["/usr/sbin".into(), "/sbin".into()]);
    let path = std::env::join_paths(paths)?;
    let ext4 = &["--test", "linux_image_repro", "--test", "filesystem_growth"][..];
    let mut failures = Vec::new();
    for (package, profile, targets) in [
        ("rsext4", &[][..], ext4),
        ("rsext4", &["--no-default-features"], ext4),
        ("ax-block", &[], &["--test", "partition_growth"]),
        (
            "ax-block",
            &["--features", "write-zeroes,reclaim"],
            &["--test", "partition_growth"],
        ),
        ("axfs-backends", &[], &["--lib", "ext4::boot_tests::"]),
        (
            "axfs-backends",
            &["--features", "vfs"],
            &["--lib", "ext4::boot_tests::"],
        ),
        (
            "axfs-backends",
            &["--features", "vfs,kext4"],
            &[
                "--lib",
                "ext4::kext4::tests::journaled_mount_open_unlink_and_reopen",
            ],
        ),
        (
            "starry-fatfs",
            &[],
            &[
                "--test", "format", "--test", "read", "--test", "write", "--test", "fsck",
            ],
        ),
        ("axbuild", &[], &["--lib", "image_tests::"]),
    ] {
        if let Err(error) = run(
            root,
            package,
            "host-image-tests",
            profile,
            targets,
            Some(&path),
        ) {
            failures.push(format!("{package} {profile:?}: {error:#}"));
        }
    }
    ensure!(
        failures.is_empty(),
        "failed or empty image suites: {}",
        failures.join(", ")
    );
    Ok(())
}

/// Each test builds its own target archive with explicit features, independently
/// of the two host profiles that exercise the someboot library.
pub(super) fn boot_artifacts(root: &Path) -> anyhow::Result<()> {
    ensure!(
        cfg!(all(target_os = "linux", target_arch = "x86_64")),
        "boot artifact tests require an x86_64 Linux host"
    );
    run(
        root,
        "someboot",
        "boot-artifact-tests",
        &[],
        &[
            "--test",
            "aarch64_efi_handoff_contract",
            "--test",
            "direct_boot_handoff_contract",
            "--test",
            "native_uefi_library_contract",
            "--test",
            "x86_relocation_contract",
        ],
        None,
    )
}

fn run(
    root: &Path,
    package: &str,
    feature: &str,
    profile: &[&str],
    targets: &[&str],
    path: Option<&std::ffi::OsStr>,
) -> anyhow::Result<()> {
    let scratch = tempfile::tempdir().context("creating host test directory")?;
    let mut command = Command::new("cargo");
    command
        .current_dir(root)
        .env("TMPDIR", scratch.path())
        .args([
            "test",
            "--no-fail-fast",
            "-p",
            package,
            "--features",
            feature,
        ])
        .args(profile)
        .args(targets);
    if let Some(path) = path {
        command.env("PATH", path);
    }
    println!(
        "cargo {}",
        command
            .get_args()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    );
    let output = command
        .output()
        .with_context(|| format!("running {package} tests"))?;
    scratch.close().context("cleaning up host test directory")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    print!("{stdout}");
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    let suites = targets
        .iter()
        .filter(|arg| **arg == "--test")
        .count()
        .max(1);
    ensure!(
        output.status.success(),
        "{package} tests exited with {}",
        output.status
    );
    ensure!(
        passed_suites(&stdout) == suites,
        "{package} did not run all {suites} suites"
    );
    Ok(())
}

fn passed_suites(stdout: &str) -> usize {
    stdout
        .lines()
        .filter_map(|line| line.strip_prefix("test result: ok. "))
        .filter_map(|summary| summary.split_once(" passed;"))
        .filter(|(count, _)| count.parse::<usize>().is_ok_and(|passed| passed > 0))
        .count()
}

#[cfg(test)]
mod tests {
    use super::passed_suites;

    #[test]
    fn only_successful_suites_with_executed_tests_count() {
        assert_eq!(
            passed_suites(
                "test result: ok. 2 passed; 0 failed;\ntest result: ok. 0 passed; 0 failed; 3 \
                 ignored;\ntest result: FAILED. 1 passed; 1 failed;"
            ),
            1
        );
    }
}
