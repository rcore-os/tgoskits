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

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn absent_or_blank_script_is_skipped() {
        let root = tempdir().unwrap();
        let elf = root.path().join("app");
        assert!(
            run(
                &BTreeMap::new(),
                root.path(),
                &elf,
                "target",
                "pkg",
                root.path()
            )
            .is_ok()
        );
        let env = BTreeMap::from([(ENV_SCRIPT.to_string(), "   ".to_string())]);
        assert!(run(&env, root.path(), &elf, "target", "pkg", root.path()).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn script_receives_build_context_and_failure_propagates() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempdir().unwrap();
        let script = root.path().join("hook.sh");
        let observed = root.path().join("observed.txt");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$PWD\" \"$AXBUILD_POST_BUILD_ELF\" \
                 \"$AXBUILD_POST_BUILD_TARGET\" \"$AXBUILD_POST_BUILD_PACKAGE\" \
                 \"$AXBUILD_POST_BUILD_TARGET_DIR\" \"$AXBUILD_POST_BUILD_WORKSPACE\" \"$CUSTOM\" \
                 > '{}'\n",
                observed.display()
            ),
        )
        .unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script, permissions).unwrap();

        let elf = root.path().join("app");
        let target_dir = root.path().join("target");
        let mut env = BTreeMap::from([
            (ENV_SCRIPT.to_string(), "hook.sh".to_string()),
            ("CUSTOM".to_string(), "preset-value".to_string()),
        ]);
        run(
            &env,
            root.path(),
            &elf,
            "riscv32imac-unknown-none-elf",
            "arceos-helloworld",
            &target_dir,
        )
        .unwrap();

        let observed_text = fs::read_to_string(&observed).unwrap();
        let lines: Vec<_> = observed_text.lines().collect();
        assert_eq!(
            std::path::Path::new(lines[0]).canonicalize().unwrap(),
            root.path().canonicalize().unwrap()
        );
        assert_eq!(lines[1], elf.display().to_string());
        assert_eq!(lines[2], "riscv32imac-unknown-none-elf");
        assert_eq!(lines[3], "arceos-helloworld");
        assert_eq!(lines[4], target_dir.display().to_string());
        assert_eq!(lines[5], root.path().display().to_string());
        assert_eq!(lines[6], "preset-value");

        fs::write(&script, "#!/bin/sh\nexit 7\n").unwrap();
        let error = run(&env, root.path(), &elf, "target", "pkg", &target_dir)
            .unwrap_err()
            .to_string();
        assert!(error.contains("failed with"), "{error}");
        assert!(error.contains("7"), "{error}");

        env.insert(ENV_SCRIPT.to_string(), "missing.sh".to_string());
        let error = run(&env, root.path(), &elf, "target", "pkg", &target_dir)
            .unwrap_err()
            .to_string();
        assert!(error.contains("is not a file"), "{error}");
    }
}
