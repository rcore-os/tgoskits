//! Run a QEMU case whose kernel is supplied through the configuration's own
//! `-kernel` argument instead of a prepared StarryOS artifact.

use std::{io::Write, path::Path};

use anyhow::{Context, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use ostool::run::qemu::QemuConfig;
use ostool_service::{QemuSpec, jobs::Event, lifecycle::Endpoint};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest, http::HeaderValue},
};

/// Builds the managed QEMU job specification for an external-kernel case.
///
/// `ostool::run::qemu::run_qemu` always derives the boot kernel from prepared
/// runtime artifacts and appends its own `-kernel` argument, which would
/// override the external kernel image. Submitting the same specification to
/// the local service directly keeps timeout, fail-pattern, and shell-check
/// handling without injecting that extra kernel.
pub(crate) fn external_kernel_spec(
    arch: &str,
    workspace_root: &Path,
    debug: bool,
    qemu: &QemuConfig,
) -> anyhow::Result<QemuSpec> {
    ensure!(
        !arch.trim().is_empty(),
        "external kernel QEMU requires an architecture"
    );
    let workspace = workspace_root.canonicalize().with_context(|| {
        format!(
            "failed to resolve workspace root {}",
            workspace_root.display()
        )
    })?;
    ensure!(
        workspace.is_dir(),
        "workspace root is not a directory: {}",
        workspace.display()
    );

    let mut args = qemu.args.clone();
    if !args.iter().any(|arg| arg == "-machine" || arg == "-M") {
        let machine = match arch {
            "x86_64" | "i386" => "q35",
            _ => "virt",
        };
        args.push("-machine".into());
        args.push(machine.into());
    }
    if debug {
        args.push("-s".into());
        args.push("-S".into());
    }

    Ok(QemuSpec {
        arch: arch.to_string(),
        cwd: workspace.clone(),
        workspace,
        args,
        shell_check_steps: qemu.shell_check_steps.clone(),
        fail_regex: qemu.fail_regex.clone(),
        timeout_secs: qemu.timeout,
    })
}

/// Submits a prepared QEMU job to the local ostool service and streams its
/// serial output until the job reports completion.
pub(crate) async fn run_external_kernel_job(spec: QemuSpec) -> anyhow::Result<()> {
    let endpoint = ostool_service::lifecycle::connect(true)
        .await
        .context("failed to connect to local ostool service")?;
    run_job_with_endpoint(&endpoint, &spec).await
}

async fn run_job_with_endpoint(endpoint: &Endpoint, spec: &QemuSpec) -> anyhow::Result<()> {
    let ws_url = format!(
        "{}/api/v1/jobs/qemu/ws",
        endpoint.url().replacen("http:", "ws:", 1)
    );
    let mut request = ws_url
        .as_str()
        .into_client_request()
        .context("failed to build QEMU job websocket request")?;
    let mut authorization: HeaderValue = endpoint
        .authorization()
        .parse()
        .context("invalid local service authorization header")?;
    authorization.set_sensitive(true);
    request.headers_mut().insert("authorization", authorization);
    let (mut socket, _) = connect_async(request)
        .await
        .context("failed to connect QEMU job websocket")?;
    let payload = serde_json::to_string(spec).context("failed to encode QEMU job spec")?;
    socket
        .send(Message::Text(payload.into()))
        .await
        .context("failed to submit QEMU job")?;

    while let Some(message) = socket.next().await {
        match message.context("QEMU job websocket error")? {
            Message::Text(text) => {
                match serde_json::from_str::<Event>(text.as_str())
                    .context("invalid QEMU job event")?
                {
                    Event::Started { id } => log::info!("qemu job {id}"),
                    Event::Notice { message } => eprintln!("{message}"),
                    Event::Flushed => bail!("unexpected QEMU write acknowledgement"),
                    Event::Exit { code } => {
                        return match code {
                            Some(0) => Ok(()),
                            other => bail!("QEMU exited with status {other:?}"),
                        };
                    }
                    Event::Failed { message } => bail!("{message}"),
                }
            }
            Message::Binary(frame) => {
                let stream = frame.first().copied();
                ensure!(
                    matches!(stream, Some(1 | 2)),
                    "invalid QEMU output stream frame"
                );
                let bytes = &frame[1..];
                if stream == Some(1) {
                    let mut out = std::io::stdout().lock();
                    out.write_all(bytes)?;
                    out.flush()?;
                } else {
                    let mut err = std::io::stderr().lock();
                    err.write_all(bytes)?;
                    err.flush()?;
                }
            }
            Message::Close(_) => bail!("QEMU job attachment closed without status"),
            _ => {}
        }
    }
    bail!("QEMU job attachment closed without status")
}

#[cfg(test)]
mod tests {
    use ostool::run::ShellCheckStep;
    use tempfile::tempdir;

    use super::*;

    fn external_kernel_config() -> QemuConfig {
        QemuConfig {
            args: vec![
                "-machine".into(),
                "virt".into(),
                "-cpu".into(),
                "rv64".into(),
                "-kernel".into(),
                "/tmp/linux/Image".into(),
                "-initrd".into(),
                "/tmp/linux/linux.cpio".into(),
                "-append".into(),
                "earlycon console=ttyS0 rdinit=/init panic=1".into(),
            ],
            timeout: Some(30),
            fail_regex: vec!["(?i)\\bpanic\\b".into()],
            shell_check_steps: vec![
                ShellCheckStep {
                    success_regex: Some(vec!["(?m)^LINUX_KEXEC_LOADED\\s*$".into()]),
                    ..Default::default()
                },
                ShellCheckStep {
                    success_regex: Some(vec!["(?m)^STARRY_LINUX_KEXEC_PASSED\\s*$".into()]),
                    ..Default::default()
                },
            ],
            to_bin: true,
            ..Default::default()
        }
    }

    #[test]
    fn external_kernel_spec_preserves_configured_kernel_and_checks() {
        let workspace = tempdir().unwrap();
        let qemu = external_kernel_config();

        let spec = external_kernel_spec("riscv64", workspace.path(), false, &qemu).unwrap();

        assert_eq!(spec.arch, "riscv64");
        assert_eq!(spec.cwd, workspace.path().canonicalize().unwrap());
        assert_eq!(spec.workspace, workspace.path().canonicalize().unwrap());
        assert_eq!(spec.args, qemu.args);
        assert_eq!(
            spec.args
                .iter()
                .filter(|arg| arg.as_str() == "-kernel")
                .count(),
            1
        );
        assert_eq!(spec.timeout_secs, Some(30));
        assert_eq!(spec.fail_regex, qemu.fail_regex);
        assert_eq!(spec.shell_check_steps, qemu.shell_check_steps);
    }

    #[test]
    fn external_kernel_spec_adds_default_machine_and_debug_flags() {
        let workspace = tempdir().unwrap();
        let qemu = QemuConfig {
            args: vec!["-kernel".into(), "/tmp/Image".into()],
            ..Default::default()
        };

        let aarch64 = external_kernel_spec("aarch64", workspace.path(), true, &qemu).unwrap();
        assert_eq!(
            aarch64.args,
            vec!["-kernel", "/tmp/Image", "-machine", "virt", "-s", "-S"]
        );

        let x86_64 = external_kernel_spec("x86_64", workspace.path(), false, &qemu).unwrap();
        assert_eq!(
            x86_64.args,
            vec!["-kernel", "/tmp/Image", "-machine", "q35"]
        );
    }

    #[test]
    fn external_kernel_spec_rejects_missing_architecture() {
        let workspace = tempdir().unwrap();
        let error = external_kernel_spec(" ", workspace.path(), false, &external_kernel_config())
            .unwrap_err();
        assert!(error.to_string().contains("architecture"));
    }

    #[test]
    fn linux_kexec_fail_patterns_ignore_kernel_command_line() {
        let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for name in ["qemu-riscv64.toml", "qemu-aarch64.toml"] {
            let path = workspace
                .join("test-suit/starryos/qemu/linux-kexec")
                .join(name);
            let value: toml::Value =
                toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let patterns = value["fail_regex"]
                .as_array()
                .unwrap()
                .iter()
                .map(|pattern| regex::Regex::new(pattern.as_str().unwrap()).unwrap())
                .collect::<Vec<_>>();
            let matches = |line: &str| patterns.iter().any(|pattern| pattern.is_match(line));

            assert!(
                !matches("Kernel command line: earlycon console=ttyS0 rdinit=/init panic=1"),
                "{name} fail_regex must not match the kernel command line"
            );
            assert!(
                matches("[    0.000000] Kernel panic - not syncing: test"),
                "{name} must fail on a kernel panic"
            );
            assert!(
                matches("panicked at src/main.rs:1:1"),
                "{name} must fail on a Starry panic"
            );
            assert!(
                matches("LINUX_KEXEC_FAILED: open /starry.bin: No such file"),
                "{name} must fail on Linux kexec failure"
            );
            assert!(
                matches("STARRY_LINUX_KEXEC_FAILED: pid=1"),
                "{name} must fail on Starry handoff failure"
            );
        }
    }
}
