//! Explicit host interoperability checks, separate from the fast std suite.
use std::{path::Path, process::Command};

use anyhow::{Context, ensure};

/// Run each former std profile independently so Cargo cannot unify the cache modes.
pub(super) fn run(root: &Path) -> anyhow::Result<()> {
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
            "starry-fatfs",
            &[],
            &[
                "--test", "format", "--test", "read", "--test", "write", "--test", "fsck",
            ],
        ),
        ("axbuild", &[], &["--lib", "image_tests::"]),
    ] {
        let scratch = tempfile::tempdir().context("creating image test directory")?;
        let mut command = Command::new("cargo");
        command
            .current_dir(root)
            .env("PATH", &path)
            .env("TMPDIR", scratch.path())
            .args([
                "test",
                "--no-fail-fast",
                "-p",
                package,
                "--features",
                "host-image-tests",
            ])
            .args(profile)
            .args(targets);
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
            .with_context(|| format!("running {package} image tests"))?;
        scratch.close().context("cleaning up test images")?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        print!("{stdout}");
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        let suites = targets
            .iter()
            .filter(|arg| **arg == "--test")
            .count()
            .max(1);
        if !output.status.success() || passed_suites(&stdout) != suites {
            failures.push(format!("{package} {profile:?}"));
        }
    }
    ensure!(
        failures.is_empty(),
        "failed or empty image suites: {}",
        failures.join(", ")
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
