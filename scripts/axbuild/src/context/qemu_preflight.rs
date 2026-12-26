//! Optional per-run tool selection for trusted QEMU test configurations.
//! The workspace command receives the architecture and effective boot options
//! (JSON). It must return the absolute executable and, for an `@firmware@`
//! argument, an absolute firmware path. It cannot append runner arguments.

use std::{path::Path, process::Stdio, time::Duration};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;
use tokio::{process::Command, time::timeout};

use super::{Cargo, QemuConfig, arch_for_target_checked};

#[derive(Deserialize)]
struct Config {
    qemu_preflight: Option<Vec<String>>,
}

#[derive(Serialize)]
struct BootOptions<'a> {
    args: &'a [String],
    uefi: bool,
    to_bin: bool,
    cmdline: Option<&'a str>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tools {
    executable: String,
    firmware: Option<String>,
}

pub(super) async fn prepare(
    workspace: &Path,
    config_path: &Path,
    cargo: &Cargo,
    debug: bool,
    qemu: &mut QemuConfig,
) -> anyhow::Result<Option<TempDir>> {
    let config: Config = toml::from_str(&tokio::fs::read_to_string(config_path).await?)?;
    let Some(command) = config.qemu_preflight else {
        return Ok(None);
    };
    // These modes let the runner add a debugger or a writable monitor outside
    // the declared boot options. They cannot run in a checked environment.
    ensure!(!debug, "QEMU preflight does not support debugging");
    ensure!(
        !crate::support::axtest_coverage::enabled(cargo),
        "QEMU preflight does not support coverage monitor injection"
    );
    // Cargo may receive a custom target specification instead of a triple.
    let target = Path::new(&cargo.target);
    let triple = if target.extension().is_some_and(|ext| ext == "json") {
        target
            .file_stem()
            .and_then(|stem| stem.to_str())
            .context("invalid target specification name")?
    } else {
        &cargo.target
    };
    let arch = arch_for_target_checked(triple)?;
    check(workspace, &command, arch, qemu).await.map(Some)
}

async fn check(
    workspace: &Path,
    command: &[String],
    arch: &str,
    qemu: &mut QemuConfig,
) -> anyhow::Result<TempDir> {
    let (program, args) = command.split_first().context("empty qemu_preflight")?;
    let options = BootOptions {
        args: &qemu.args,
        uefi: qemu.uefi,
        to_bin: qemu.to_bin,
        cmdline: qemu.boot.cmdline.as_deref(),
    };
    let options = serde_json::to_string(&options)?;
    // ostool expands placeholders again when it renders the command.
    ensure!(!options.contains("${"), "unresolved QEMU boot option");
    let output = timeout(
        Duration::from_secs(30),
        Command::new(program)
            .args(args)
            .arg(arch)
            .arg(options)
            .current_dir(workspace)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("QEMU preflight timed out")?
    .with_context(|| format!("failed to execute {program}"))?;
    ensure!(
        output.status.success(),
        "{program} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let tools: Tools =
        serde_json::from_slice(&output.stdout).context("invalid preflight response")?;
    let dir = isolated_tool(arch, &tools.executable)?;
    for arg in &mut qemu.args {
        if arg == "@firmware@" {
            let path = tools
                .firmware
                .as_deref()
                .context("preflight omitted firmware")?;
            ensure!(
                Path::new(path).is_absolute() && Path::new(path).is_file() && !path.contains("${"),
                "invalid firmware path: {path}"
            );
            *arg = path.to_owned();
        }
    }
    Ok(dir)
}

// ostool selects qemu-system-<arch> by name and inherits the host environment.
// Expose only the checked executable, without leaking loader or plugin settings.
// All argument construction, I/O, exit handling and timeouts stay with ostool.
#[cfg(unix)]
fn isolated_tool(arch: &str, executable: &str) -> anyhow::Result<TempDir> {
    use std::{fs, os::unix::fs::PermissionsExt};

    let path = Path::new(executable);
    ensure!(
        path.is_absolute() && path.is_file(),
        "invalid QEMU executable: {executable}"
    );
    let tool = shlex::try_quote(executable)
        .map_err(|err| anyhow::anyhow!("invalid executable name: {err}"))?;
    let dir = tempfile::tempdir()?;
    let entry = dir.path().join(format!("qemu-system-{arch}"));
    fs::write(
        &entry,
        format!("#!/bin/sh\nexec /usr/bin/env -i {tool} \"$@\"\n"),
    )?;
    fs::set_permissions(entry, fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

#[cfg(not(unix))]
fn isolated_tool(_: &str, _: &str) -> anyhow::Result<TempDir> {
    anyhow::bail!("isolated QEMU preflight requires a Unix host")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn preflight_binds_only_the_checked_tool_and_rechecks_each_run() -> anyhow::Result<()> {
        let workspace = tempfile::tempdir()?;
        let root = workspace.path();
        let firmware = root.join("firmware image");
        std::fs::write(&firmware, b"image")?;
        let result = serde_json::json!({"executable": "/bin/sh", "firmware": firmware});
        std::fs::write(root.join("result"), result.to_string())?;
        let command = [
            "/bin/sh".into(),
            "-c".into(),
            "test ! -e denied || { echo refused >&2; exit 1; }; cat result".into(),
        ];
        let mut qemu = QemuConfig {
            args: vec!["-bios".into(), "@firmware@".into()],
            ..Default::default()
        };
        let mut retry = qemu.clone();
        let dir = check(root, &command, "sample", &mut qemu).await?;
        let output = Command::new("qemu-system-sample")
            .env("PATH", dir.path())
            .env("UNWANTED", "inherited")
            .args([
                "-c",
                "test -z \"$UNWANTED\" && test \"$1\" = -bios && printf %s \"$2\"",
                "probe",
            ])
            .args(&qemu.args)
            .output()
            .await?;
        assert!(output.status.success());
        assert_eq!(output.stdout, firmware.as_os_str().as_encoded_bytes());
        std::fs::write(root.join("denied"), b"")?;
        let error = check(root, &command, "sample", &mut retry)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("refused"));
        std::fs::remove_file(root.join("denied"))?;
        std::fs::write(root.join("result"), r#"{"executable":"/bin/sh"}"#)?;
        let error = check(root, &command, "sample", &mut retry)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("omitted firmware"));
        Ok(())
    }
}
