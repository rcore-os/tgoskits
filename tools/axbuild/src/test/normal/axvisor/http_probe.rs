//! Generic host-side probe runner for the AxVisor management HTTP control plane.
//!
//! Direction is host -> guest: the probe dials the axum management API running
//! *inside* the AxVisor guest through QEMU user-mode networking hostfwd, and
//! asserts the responses entirely host-side. The *test content* — the concrete
//! requests, fixtures, and assertions — lives with the tests/system case as an
//! executable probe asset (default `http_probe.py` in the case directory; see
//! [`AxvisorHttpProbeConfig::probe_script`](super::types::AxvisorHttpProbeConfig::probe_script)).
//! New HTTP scenarios or API-contract changes therefore edit the case asset,
//! never this crate.
//!
//! This module is generic orchestration only: resolve the probe asset, spawn it
//! once the forwarded port is reachable, and collect its exit code as the
//! verdict. The runner's
//! ordered QEMU check guard does the rest
//! of the orchestration: wait for the forwarded port, invoke this probe, store
//! its verdict, and quit QEMU over QMP.
//!
//! The probe asset is executed directly (its shebang selects the interpreter)
//! with the environment:
//!
//! ```text
//! AXVISOR_HTTP_BASE            http://127.0.0.1:<host_port> (forwarded)
//! AXVISOR_HTTP_CASE_DIR        case directory (fixtures like `vm-memory.toml`)
//! AXVISOR_HTTP_CONNECT_TIMEOUT seconds for the initial reachability wait
//! AXVISOR_HTTP_REQUEST_TIMEOUT seconds per HTTP request
//! ```
//!
//! Exit code 0 is a pass; any nonzero exit fails the case. The asset's combined
//! stdout/stderr is captured for replay after QEMU exits, so its diagnostics do
//! not interleave with the live serial stream.

use std::{
    io::{self, Read},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Context, bail};

use super::{host_probe::HostHttpProbeOutcome, types::AxvisorHttpProbeConfig};
use crate::support::process::retry_text_file_busy;

/// Poll interval while waiting for the probe asset to exit.
const PROBE_EXIT_POLL_INTERVAL: Duration = Duration::from_millis(100);
const MAX_PROBE_OUTPUT_BYTES: usize = 1024 * 1024;

/// Run the case's HTTP probe asset against one boot.
///
/// `addr` is the forwarded host address (`127.0.0.1:<port>`). `config` carries
/// the timeouts and the probe-asset name; `case_dir` locates the asset (and its
/// fixtures). `stop` is the shared abort flag: when the runner marks the case
/// over (QEMU failure, timeout), a still-running asset is killed instead of
/// waiting it out.
#[cfg(test)]
fn run(
    addr: &str,
    config: &AxvisorHttpProbeConfig,
    case_dir: &Path,
    builtin_configs: Option<&Path>,
    stop: Arc<AtomicBool>,
) -> HostHttpProbeOutcome {
    run_bounded(addr, config, case_dir, builtin_configs, stop, None)
}

#[cfg(test)]
pub(crate) fn run_bounded(
    addr: &str,
    config: &AxvisorHttpProbeConfig,
    case_dir: &Path,
    builtin_configs: Option<&Path>,
    stop: Arc<AtomicBool>,
    timeout: Option<Duration>,
) -> HostHttpProbeOutcome {
    let deadline = timeout
        .map(|d| {
            std::time::Instant::now()
                .checked_add(d)
                .context("HTTP deadline overflow")
        })
        .transpose();
    match deadline {
        Ok(deadline) => run_until(addr, config, case_dir, builtin_configs, stop, deadline),
        Err(error) => HostHttpProbeOutcome::failed(error),
    }
}

pub(crate) fn run_until(
    addr: &str,
    config: &AxvisorHttpProbeConfig,
    case_dir: &Path,
    builtin_configs: Option<&Path>,
    stop: Arc<AtomicBool>,
    deadline: Option<std::time::Instant>,
) -> HostHttpProbeOutcome {
    let script = case_dir.join(&config.probe_script);
    let captured = (|| -> anyhow::Result<(Vec<u8>, Option<ExitStatus>)> {
        ensure_probe_asset(&script)?;
        if stop.load(Ordering::Acquire) {
            bail!(
                "probe asset {} was not started because the case had already stopped",
                script.display()
            );
        }
        let (mut child, output_capture) =
            spawn_probe_asset(&script, addr, config, case_dir, builtin_configs)?;
        let status = wait_probe_asset(&mut child, &stop, deadline);
        let bytes = output_capture.finish()?;
        Ok((bytes, status))
    })();

    match captured {
        Ok((output, Some(status))) if status.success() => HostHttpProbeOutcome {
            output,
            verdict: Ok(()),
        },
        Ok((output, Some(status))) => HostHttpProbeOutcome {
            output,
            verdict: Err(anyhow::anyhow!(
                "probe asset {} exited with code {}",
                script.display(),
                status.code().unwrap_or(-1)
            )),
        },
        Ok((output, None)) => HostHttpProbeOutcome {
            output,
            verdict: Err(anyhow::anyhow!(
                "probe asset {} was killed",
                script.display()
            )),
        },
        Err(error) => HostHttpProbeOutcome::failed(error),
    }
}

#[derive(Default)]
struct BoundedProbeOutput {
    bytes: Vec<u8>,
    dropped_bytes: usize,
}

impl BoundedProbeOutput {
    fn append(&mut self, chunk: &[u8]) {
        let remaining = MAX_PROBE_OUTPUT_BYTES.saturating_sub(self.bytes.len());
        let keep = remaining.min(chunk.len());
        self.bytes.extend_from_slice(&chunk[..keep]);
        self.dropped_bytes = self
            .dropped_bytes
            .saturating_add(chunk.len().saturating_sub(keep));
    }

    fn finish(mut self) -> Vec<u8> {
        if self.dropped_bytes != 0 {
            use std::io::Write as _;
            let _ = writeln!(
                self.bytes,
                "\n[probe output truncated: dropped {} bytes]",
                self.dropped_bytes
            );
        }
        self.bytes
    }
}

struct ProbeOutputCapture {
    reader: JoinHandle<io::Result<BoundedProbeOutput>>,
}

impl ProbeOutputCapture {
    fn start(reader: io::PipeReader) -> Self {
        Self {
            reader: spawn_output_reader(reader),
        }
    }

    fn finish(self) -> anyhow::Result<Vec<u8>> {
        let output = self
            .reader
            .join()
            .map_err(|_| anyhow::anyhow!("probe output reader thread panicked"))?
            .context("failed to drain probe output pipe")?;
        Ok(output.finish())
    }
}

fn spawn_output_reader(
    mut reader: impl Read + Send + 'static,
) -> JoinHandle<io::Result<BoundedProbeOutput>> {
    thread::spawn(move || {
        let mut output = BoundedProbeOutput::default();
        let mut buffer = [0_u8; 8192];
        loop {
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                return Ok(output);
            }
            output.append(&buffer[..read]);
        }
    })
}

/// Fail fast when the configured probe asset is missing, so a case that
/// references a nonexistent asset errors clearly instead of spawning a `not
/// found` and misreporting it as a probe failure.
fn ensure_probe_asset(script: &Path) -> anyhow::Result<()> {
    if !script.is_file() {
        bail!(
            "probe asset {} does not exist; add it to the case directory (or set \
             [host_http_probe] probe_script)",
            script.display()
        );
    }
    Ok(())
}

/// Spawn the probe asset with the forwarded base URL and timeouts as
/// environment. The asset is executed directly so its shebang picks the
/// interpreter; stdout/stderr share one pipe drained by a bounded reader so a
/// noisy probe cannot grow temporary storage or block on a full pipe.
fn spawn_probe_asset(
    script: &Path,
    addr: &str,
    config: &AxvisorHttpProbeConfig,
    case_dir: &Path,
    builtin_configs: Option<&Path>,
) -> anyhow::Result<(Child, ProbeOutputCapture)> {
    let (reader, stdout) = io::pipe().context("failed to create probe output pipe")?;
    let stderr = stdout
        .try_clone()
        .context("failed to clone probe output pipe")?;
    let mut command = Command::new(script);
    command.envs(&config.env);
    if let Some(configs) = builtin_configs {
        command.env("AXVISOR_BUILTIN_CONFIG_DIR", configs);
    }
    command
        .env("AXVISOR_HTTP_BASE", format!("http://{addr}"))
        .env(
            "AXVISOR_HTTP_CASE_DIR",
            config
                .asset_dir
                .as_ref()
                .map_or_else(|| case_dir.to_path_buf(), |path| case_dir.join(path)),
        )
        .env(
            "AXVISOR_HTTP_CONNECT_TIMEOUT",
            config.connect_timeout_secs.to_string(),
        )
        .env(
            "AXVISOR_HTTP_REQUEST_TIMEOUT",
            config.request_timeout_secs.to_string(),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    let child = retry_text_file_busy(|| command.spawn())
        .with_context(|| format!("failed to spawn probe asset {}", script.display()))?;
    Ok((child, ProbeOutputCapture::start(reader)))
}

/// Wait for the probe asset to exit, killing it if the runner marks the case
/// over. Returns `Some(status)` on a normal exit and `None` if it was killed.
fn wait_probe_asset(
    child: &mut Child,
    stop: &AtomicBool,
    deadline: Option<std::time::Instant>,
) -> Option<ExitStatus> {
    loop {
        if stop.load(Ordering::Acquire)
            || deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        if let Some(status) = child.try_wait().ok().flatten() {
            return Some(status);
        }
        thread::sleep(PROBE_EXIT_POLL_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::fs;
    use std::path::PathBuf;

    use super::*;

    fn fixture_dir() -> tempfile::TempDir {
        #[cfg(unix)]
        {
            // Some CI runners mount their system temporary directory with
            // `noexec`. Probe fixtures are deliberately executable, so keep
            // them below the workspace build directory instead.
            let root = crate::context::WorkspaceContext::discover(None)
                .unwrap()
                .target_dir()
                .join("axbuild-http-probe-fixtures");
            fs::create_dir_all(&root).unwrap();
            tempfile::Builder::new()
                .prefix("probe-")
                .tempdir_in(root)
                .unwrap()
        }

        #[cfg(not(unix))]
        {
            tempfile::tempdir().unwrap()
        }
    }

    fn test_config(probe_script: PathBuf) -> AxvisorHttpProbeConfig {
        AxvisorHttpProbeConfig {
            nic_model: "virtio-net-pci".to_string(),
            guest_port: 8080,
            connect_timeout_secs: 120,
            request_timeout_secs: 5,
            probe_script,
            asset_dir: None,
            env: Default::default(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn bounded_probe_reaps_a_running_child_and_does_not_report_success() {
        let dir = fixture_dir();
        let script = write_blocking_fixture_probe(dir.path(), "blocking.sh");
        let mut config = test_config(script);
        let ready = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        config.env.insert(
            "PROBE_READY_PORT".into(),
            ready.local_addr().unwrap().port().to_string(),
        );
        let outcome = run_bounded(
            "127.0.0.1:1",
            &config,
            dir.path(),
            None,
            Arc::new(AtomicBool::new(false)),
            Some(Duration::ZERO),
        );
        assert!(
            outcome
                .verdict
                .unwrap_err()
                .to_string()
                .contains("was killed")
        );
    }

    /// Write an executable probe asset that records its environment and exits
    /// with `code`.
    #[cfg(unix)]
    fn write_fixture_probe(dir: &Path, name: &str, code: i32) -> PathBuf {
        use std::{fs, os::unix::fs::PermissionsExt};
        let path = dir.join(name);
        let script = format!(
            "#!/bin/sh\nprintf '%s' \"$AXVISOR_HTTP_BASE|$AXVISOR_HTTP_CASE_DIR|$CASE_PROFILE\" > \
             \"$AXVISOR_HTTP_CASE_DIR/env.txt\"\nexit {code}\n"
        );
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// A private datagram socket acknowledges startup without polling the filesystem.
    #[cfg(unix)]
    fn write_blocking_fixture_probe(dir: &Path, name: &str) -> PathBuf {
        use std::{fs, os::unix::fs::PermissionsExt};
        let path = dir.join(name);
        let script = r#"#!/usr/bin/env python3
import os, signal, socket
with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
    sock.sendto(b"started", ("127.0.0.1", int(os.environ["PROBE_READY_PORT"])))
signal.pause()
"#;
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(target_os = "linux")]
    fn write_large_output_fixture_probe(dir: &Path, name: &str) -> PathBuf {
        use std::{fs, os::unix::fs::PermissionsExt};
        let path = dir.join(name);
        fs::write(
            &path,
            format!(
                "#!/usr/bin/env python3\nimport os, \
                 sys\nprint(os.readlink('/proc/self/fd/1'))\nsys.stdout.write('x' * {})\n",
                MAX_PROBE_OUTPUT_BYTES + 64 * 1024
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn run_executes_the_case_probe_asset_with_env() {
        let dir = fixture_dir();
        let probe = write_fixture_probe(dir.path(), "http_probe.py", 0);
        let mut config = test_config(PathBuf::from("http_probe.py"));
        config
            .env
            .insert("CASE_PROFILE".into(), "fixture-profile".into());
        config.env.insert(
            "AXVISOR_HTTP_BASE".into(),
            "must-not-override-runner".into(),
        );
        let stop = Arc::new(AtomicBool::new(false));

        let outcome = run("127.0.0.1:12345", &config, dir.path(), None, stop);

        assert!(
            outcome.verdict.is_ok(),
            "probe asset should pass: {:?}",
            outcome.verdict
        );
        // The generic mechanism really executed the asset and forwarded the
        // env the asset needs to dial the guest API.
        let recorded = std::fs::read_to_string(dir.path().join("env.txt")).unwrap();
        assert_eq!(
            recorded,
            "http://127.0.0.1:12345|".to_string()
                + &dir.path().to_string_lossy()
                + "|fixture-profile"
        );
        assert!(probe.exists());
    }

    #[cfg(unix)]
    #[cfg(target_os = "linux")]
    #[test]
    fn run_bounds_a_real_probe_while_it_writes_to_a_pipe() {
        let dir = fixture_dir();
        write_large_output_fixture_probe(dir.path(), "http_probe.py");
        let config = test_config(PathBuf::from("http_probe.py"));
        let stop = Arc::new(AtomicBool::new(false));

        let outcome = run("127.0.0.1:12345", &config, dir.path(), None, stop);

        assert!(outcome.verdict.is_ok());
        assert!(outcome.output.starts_with(b"pipe:["));
        assert!(
            outcome
                .output
                .windows(b"[probe output truncated: dropped ".len())
                .any(|window| window == b"[probe output truncated: dropped ")
        );
        assert!(outcome.output.len() <= MAX_PROBE_OUTPUT_BYTES + 80);
    }

    #[cfg(unix)]
    #[test]
    fn run_propagates_nonzero_probe_exit() {
        let dir = fixture_dir();
        write_fixture_probe(dir.path(), "http_probe.py", 1);
        let config = test_config(PathBuf::from("http_probe.py"));
        let stop = Arc::new(AtomicBool::new(false));

        let error = run("127.0.0.1:12345", &config, dir.path(), None, stop)
            .verdict
            .unwrap_err();
        assert!(
            error.to_string().contains("exited with code 1"),
            "unexpected probe error: {error:#}"
        );
    }

    #[test]
    fn run_rejects_a_missing_probe_asset() {
        let dir = fixture_dir();
        let config = test_config(PathBuf::from("http_probe.py"));
        let stop = Arc::new(AtomicBool::new(false));

        let error = run("127.0.0.1:12345", &config, dir.path(), None, stop)
            .verdict
            .unwrap_err();
        assert!(error.to_string().contains("does not exist"));
    }

    #[cfg(unix)]
    #[test]
    fn run_kills_the_probe_asset_when_stop_is_requested() {
        let dir = fixture_dir();
        write_blocking_fixture_probe(dir.path(), "http_probe.py");
        let ready = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        ready
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut config = test_config(PathBuf::from("http_probe.py"));
        config.env.insert(
            "PROBE_READY_PORT".into(),
            ready.local_addr().unwrap().port().to_string(),
        );
        let case_dir = dir.path().to_path_buf();
        let stop = Arc::new(AtomicBool::new(false));
        let run_stop = stop.clone();
        let probe_thread =
            thread::spawn(move || run("127.0.0.1:12345", &config, &case_dir, None, run_stop));

        let mut message = [0; 7];
        let received = ready.recv(&mut message);
        stop.store(true, Ordering::Release);
        let outcome = probe_thread.join().unwrap();
        assert_eq!(received.unwrap(), message.len(), "{:?}", outcome.verdict);
        assert_eq!(&message, b"started");
        let error = outcome.verdict.unwrap_err();
        assert!(
            error.to_string().contains("was killed"),
            "unexpected error: {error:#}"
        );
    }
}
