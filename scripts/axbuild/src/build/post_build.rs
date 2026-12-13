//! Preset-driven post-build packaging hooks.

use std::{collections::BTreeMap, path::Path, process::Command};

use anyhow::{Context, bail};

/// Environment key naming a workspace-relative script to run after a build.
pub(crate) const ENV_SCRIPT: &str = "AXBUILD_POST_BUILD";

/// Runs the preset's post-build script with build context in its environment.
pub(crate) fn run(
    env: &BTreeMap<String, String>,
    workspace_root: &Path,
    elf: &Path,
    target: &str,
    package: &str,
    target_dir: &Path,
) -> anyhow::Result<()> {
    let Some(script) = env.get(ENV_SCRIPT) else {
        return Ok(());
    };
    if script.trim().is_empty() {
        return Ok(());
    }

    let script = workspace_root.join(script);
    if !script.is_file() {
        bail!("{ENV_SCRIPT} `{}` is not a file", script.display());
    }

    let is_python = script.extension().and_then(|ext| ext.to_str()) == Some("py");
    let mut command = if is_python {
        let mut command = Command::new("python3");
        command.arg(&script);
        command
    } else {
        Command::new(&script)
    };
    command
        .current_dir(workspace_root)
        .envs(env)
        .env("AXBUILD_POST_BUILD_ELF", elf)
        .env("AXBUILD_POST_BUILD_TARGET", target)
        .env("AXBUILD_POST_BUILD_PACKAGE", package)
        .env("AXBUILD_POST_BUILD_TARGET_DIR", target_dir)
        .env("AXBUILD_POST_BUILD_WORKSPACE", workspace_root);

    let status = command
        .status()
        .with_context(|| format!("failed to run {ENV_SCRIPT} `{}`", script.display()))?;
    if !status.success() {
        bail!("{ENV_SCRIPT} `{}` failed with {status}", script.display());
    }
    println!("[axbuild] post-build {} ... done", script.display());
    Ok(())
}
