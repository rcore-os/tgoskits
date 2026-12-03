//! Thin wrapper around the `git` executable for the built-in `git` tool.

use std::{path::Path, process::Command};

use anyhow::{Context, bail};

/// Run `git <args>` in `workdir` and return stdout.
///
/// A non-zero exit is an error carrying git's stderr, so callers and tests can
/// distinguish "the repository rejected the operation" from a spawn failure.
pub fn run(workdir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(workdir)
        .output()
        .with_context(|| format!("failed to run git {}", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "git {} failed ({}): {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
