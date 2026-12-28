//! Preset-driven post-build packaging hooks.

use std::{collections::HashMap, path::Path, process::Command};

use anyhow::{Context, bail};
use ostool::build::config::Cargo;

/// Environment key naming a workspace-relative script to run after a build.
pub(crate) const ENV_SCRIPT: &str = "AXBUILD_POST_BUILD";

/// Runs the post-build hook configured in a build's environment map.
pub(crate) fn run_for_cargo(
    cargo: &Cargo,
    workspace_root: &Path,
    elf: &Path,
    package: &str,
    target_dir: &Path,
) -> anyhow::Result<()> {
    let target = cargo
        .env
        .get("AX_TARGET")
        .map(String::as_str)
        .unwrap_or(&cargo.target);
    run(&cargo.env, workspace_root, elf, target, package, target_dir)
}

/// Runs the preset's post-build script with build context in its environment.
pub(crate) fn run(
    env: &HashMap<String, String>,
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
                &HashMap::new(),
                root.path(),
                &elf,
                "target",
                "pkg",
                root.path()
            )
            .is_ok()
        );
        let env = HashMap::from([(ENV_SCRIPT.to_string(), "   ".to_string())]);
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
        let mut env = HashMap::from([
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

    #[cfg(unix)]
    #[test]
    fn cargo_build_env_drives_the_post_build_hook() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempdir().unwrap();
        let script = root.path().join("hook.sh");
        let observed = root.path().join("observed.txt");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$AXBUILD_POST_BUILD_TARGET\" \
                 \"$AXBUILD_POST_BUILD_PACKAGE\" \"$CUSTOM\" > '{}'\n",
                observed.display()
            ),
        )
        .unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script, permissions).unwrap();

        let cargo = Cargo {
            env: HashMap::from([
                (ENV_SCRIPT.to_string(), "hook.sh".to_string()),
                (
                    "AX_TARGET".to_string(),
                    "riscv32imac-unknown-none-elf".to_string(),
                ),
                ("CUSTOM".to_string(), "preset-value".to_string()),
            ]),
            target: "scripts/targets/bare/riscv32imac-unknown-none-elf.json".to_string(),
            package: "arceos-helloworld".to_string(),
            ..Default::default()
        };
        let elf = root.path().join("app");
        run_for_cargo(&cargo, root.path(), &elf, "packed-app", root.path()).unwrap();

        let observed_text = fs::read_to_string(&observed).unwrap();
        let lines: Vec<_> = observed_text.lines().collect();
        assert_eq!(lines[0], "riscv32imac-unknown-none-elf");
        assert_eq!(lines[1], "packed-app");
        assert_eq!(lines[2], "preset-value");
    }
}
