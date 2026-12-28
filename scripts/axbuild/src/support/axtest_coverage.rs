use std::{
    collections::hash_map::DefaultHasher,
    fs,
    hash::{Hash, Hasher},
    io,
    path::{Path, PathBuf},
};

use anyhow::Context;
use ostool::{build::config::Cargo, run::qemu::QemuConfig};

pub(crate) const AXTEST_COVERAGE_RUSTFLAGS: &[&str] = &[
    "--cfg",
    "axtest_coverage",
    "--check-cfg",
    "cfg(axtest_coverage)",
    "-Cinstrument-coverage",
    "-Cllvm-args=-instrprof-atomic-counter-update-all",
    "-Zno-profiler-runtime",
];

const COVERAGE_FEATURE: &str = "axtest/coverage";
const STARRY_COVERAGE_FEATURE: &str = "axtest-coverage";
const MARKER_PREFIX: &str = "AXTEST_COVERAGE status=ready";
const COVERAGE_ERROR_REGEX: &str = r"(?m)^AXTEST_COVERAGE status=error\b";
pub(crate) const COVERAGE_DONE_MARKER: &str = "AXTEST_COVERAGE_DONE";
pub(crate) const DEFERRED_FAIL_MARKER: &str = "AXTEST_COVERAGE_DEFERRED_FAIL";

pub(crate) fn enabled(cargo: &Cargo) -> bool {
    crate::build::env_truthy(&cargo.env, "AXTEST_COVERAGE")
}

pub(crate) fn prepare_cargo(cargo: &mut Cargo) {
    prepare_cargo_with_feature(cargo, COVERAGE_FEATURE);
}

pub(crate) fn prepare_starry_cargo(cargo: &mut Cargo) {
    prepare_cargo_with_feature(cargo, STARRY_COVERAGE_FEATURE);
}

fn prepare_cargo_with_feature(cargo: &mut Cargo, coverage_feature: &str) {
    // Coverage is enabled only after the caller explicitly selected coverage
    // mode; do not alter ordinary test builds.
    if !cargo
        .features
        .iter()
        .any(|feature| feature == coverage_feature)
    {
        cargo.features.push(coverage_feature.to_string());
    }
    crate::build::append_cargo_rustflags(cargo, AXTEST_COVERAGE_RUSTFLAGS);
}

#[derive(Debug, Clone)]
pub(crate) struct AxtestCoveragePaths {
    pub(crate) monitor_socket: PathBuf,
    pub(crate) profraw_path: PathBuf,
}

impl AxtestCoveragePaths {
    pub(crate) fn new(
        workspace_root: &Path,
        package: &str,
        test: &str,
        target: &str,
    ) -> anyhow::Result<Self> {
        let arch_triple = Path::new(target)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| sanitize_path_component(target));
        let package = sanitize_path_component(package);
        let test = sanitize_path_component(test);
        let profraw_filename = if package == test {
            format!("{package}-{arch_triple}.profraw")
        } else {
            format!("{package}-{test}-{arch_triple}.profraw")
        };
        let dir = workspace_root.join("coverage");
        fs::create_dir_all(&dir)?;
        let profraw_path = dir.join(profraw_filename);
        let mut hasher = DefaultHasher::new();
        profraw_path.hash(&mut hasher);
        let socket_name = format!("axcov-{}-{:016x}.sock", std::process::id(), hasher.finish());
        Ok(Self {
            monitor_socket: std::env::temp_dir().join(socket_name),
            profraw_path,
        })
    }
}

fn sanitize_path_component(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

pub(crate) fn apply_qemu_monitor(
    qemu: &mut QemuConfig,
    paths: &AxtestCoveragePaths,
) -> anyhow::Result<()> {
    let _ = fs::remove_file(&paths.monitor_socket);
    remove_stale_profraw(&paths.profraw_path).with_context(|| {
        format!(
            "failed to remove stale coverage profile at {}",
            paths.profraw_path.display()
        )
    })?;
    let monitor = format!("unix:{},server,nowait", paths.monitor_socket.display());
    qemu.args.extend([
        "-monitor".to_string(),
        monitor,
        "-D".to_string(),
        paths
            .profraw_path
            .with_extension("qemu.log")
            .display()
            .to_string(),
    ]);
    Ok(())
}

fn remove_stale_profraw(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Keep QEMU alive until the host has copied the profile out of guest memory.
///
/// The capture thread feeds this host-generated marker into the success
/// verifier after `memsave` completes and asks QEMU to quit through its monitor.
pub(crate) fn update_success_regex(qemu: &mut QemuConfig) {
    let patterns = super::qemu_success::configured_success_regex(qemu)
        .into_iter()
        .map(|pattern| format!("(?s:(?:{pattern}).*(?m:^{COVERAGE_DONE_MARKER}$))"))
        .collect();
    super::qemu_success::replace_configured_success_regex(qemu, patterns);
    let deferred_fail_regex = format!("(?m)^{DEFERRED_FAIL_MARKER}$");
    qemu.fail_regex
        .retain(|regex| regex != &deferred_fail_regex);
    if !qemu
        .fail_regex
        .iter()
        .any(|regex| regex == COVERAGE_ERROR_REGEX)
    {
        qemu.fail_regex.push(COVERAGE_ERROR_REGEX.to_string());
    }
}

#[cfg(unix)]
mod capture {
    use std::{
        fs,
        io::{self, Read, Write},
        os::{fd::FromRawFd, unix::net::UnixStream},
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
        thread::JoinHandle,
        time::{Duration, Instant},
    };

    use anyhow::{Context, bail};
    use regex::Regex;

    use super::{
        AxtestCoveragePaths, COVERAGE_DONE_MARKER, DEFERRED_FAIL_MARKER, MARKER_PREFIX,
        remove_stale_profraw,
    };
    use crate::support::qemu_success::QemuSuccessOutput;

    struct InstallRollback {
        saved_stdout: i32,
        saved_stderr: i32,
        tee_stdout: i32,
        read_fd: i32,
        write_fd: i32,
        redirected: bool,
    }

    impl InstallRollback {
        fn new() -> io::Result<Self> {
            let saved_stdout = unsafe { libc::dup(libc::STDOUT_FILENO) };
            if saved_stdout < 0 {
                return Err(io::Error::last_os_error());
            }
            let saved_stderr = unsafe { libc::dup(libc::STDERR_FILENO) };
            if saved_stderr < 0 {
                let err = io::Error::last_os_error();
                unsafe { libc::close(saved_stdout) };
                return Err(err);
            }
            let tee_stdout = unsafe { libc::dup(saved_stdout) };
            if tee_stdout < 0 {
                let err = io::Error::last_os_error();
                unsafe {
                    libc::close(saved_stdout);
                    libc::close(saved_stderr);
                }
                return Err(err);
            }

            let mut fds = [0i32; 2];
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                let err = io::Error::last_os_error();
                unsafe {
                    libc::close(saved_stdout);
                    libc::close(saved_stderr);
                    libc::close(tee_stdout);
                }
                return Err(err);
            }
            Ok(Self {
                saved_stdout,
                saved_stderr,
                tee_stdout,
                read_fd: fds[0],
                write_fd: fds[1],
                redirected: false,
            })
        }

        fn redirect_stdio(&mut self) -> io::Result<()> {
            self.redirected = true;
            if unsafe { libc::dup2(self.write_fd, libc::STDOUT_FILENO) } < 0
                || unsafe { libc::dup2(self.write_fd, libc::STDERR_FILENO) } < 0
            {
                return Err(io::Error::last_os_error());
            }
            unsafe { libc::close(self.write_fd) };
            self.write_fd = -1;
            Ok(())
        }

        fn take_read_file(&mut self) -> fs::File {
            let read_fd = std::mem::replace(&mut self.read_fd, -1);
            unsafe { fs::File::from_raw_fd(read_fd) }
        }

        fn take_terminal_file(&mut self) -> fs::File {
            let tee_stdout = std::mem::replace(&mut self.tee_stdout, -1);
            unsafe { fs::File::from_raw_fd(tee_stdout) }
        }

        fn commit(mut self) -> (i32, i32) {
            self.redirected = false;
            let saved_stdout = std::mem::replace(&mut self.saved_stdout, -1);
            let saved_stderr = std::mem::replace(&mut self.saved_stderr, -1);
            (saved_stdout, saved_stderr)
        }
    }

    impl Drop for InstallRollback {
        fn drop(&mut self) {
            if self.redirected {
                unsafe {
                    libc::dup2(self.saved_stdout, libc::STDOUT_FILENO);
                    libc::dup2(self.saved_stderr, libc::STDERR_FILENO);
                }
            }
            for fd in [
                self.saved_stdout,
                self.saved_stderr,
                self.tee_stdout,
                self.read_fd,
                self.write_fd,
            ] {
                if fd >= 0 {
                    unsafe { libc::close(fd) };
                }
            }
        }
    }

    pub(crate) struct AxtestCoverageCaptureGuard {
        saved_stdout: i32,
        saved_stderr: i32,
        reader: Option<JoinHandle<io::Result<()>>>,
        state: Arc<Mutex<AxtestCoverageState>>,
    }

    #[derive(Debug)]
    struct AxtestCoverageState {
        monitor_socket: PathBuf,
        profraw_path: PathBuf,
        line_buf: String,
        dumped: bool,
        completion_signaled: bool,
        deferred_fail: bool,
        error: Option<String>,
        monitor_conn: Option<UnixStream>,
    }

    impl AxtestCoverageCaptureGuard {
        pub(crate) fn install(
            paths: &AxtestCoveragePaths,
            success_output: QemuSuccessOutput,
        ) -> io::Result<Self> {
            let mut rollback = InstallRollback::new()?;
            rollback.redirect_stdio()?;

            let state = Arc::new(Mutex::new(AxtestCoverageState {
                monitor_socket: paths.monitor_socket.clone(),
                profraw_path: paths.profraw_path.clone(),
                line_buf: String::new(),
                dumped: false,
                completion_signaled: false,
                deferred_fail: false,
                error: None,
                monitor_conn: None,
            }));

            // Pre-connect to the QEMU monitor socket in a background thread.
            // This avoids a race condition where QEMU exits (after matching the
            // success pattern) before the reader thread can connect to the socket.
            let connector_state = state.clone();
            let socket_path = paths.monitor_socket.clone();
            std::thread::spawn(move || {
                if let Ok(conn) = wait_and_connect_monitor(&socket_path)
                    && let Ok(mut state) = connector_state.lock()
                {
                    state.monitor_conn = Some(conn);
                }
            });

            let reader_state = state.clone();
            let mut pipe = rollback.take_read_file();
            let mut terminal = rollback.take_terminal_file();
            let reader = std::thread::Builder::new()
                .name("axtest-coverage-capture".to_string())
                .spawn(move || {
                    let mut buf = [0u8; 8192];
                    loop {
                        match pipe.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                if let Ok(mut state) = reader_state.lock() {
                                    state.push_bytes(&buf[..n]);
                                    // The host-generated completion marker must reach the
                                    // same verifier that observes the QEMU transcript.
                                    if state.dumped && !state.completion_signaled {
                                        state.completion_signaled = true;
                                        signal_coverage_completion(&success_output, &mut terminal)?;
                                    }
                                }
                                terminal.write_all(&buf[..n])?;
                            }
                            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                            Err(err) => return Err(err),
                        }
                    }
                    terminal.flush()
                })?;
            let (saved_stdout, saved_stderr) = rollback.commit();

            Ok(Self {
                saved_stdout,
                saved_stderr,
                reader: Some(reader),
                state,
            })
        }

        pub(crate) fn finish(mut self) -> anyhow::Result<()> {
            self.restore();
            if let Some(reader) = self.reader.take() {
                reader.join().map_err(|payload| {
                    let msg = payload
                        .downcast_ref::<&'static str>()
                        .map(|s| s.to_string())
                        .or_else(|| payload.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "<non-string panic payload>".to_string());
                    anyhow::anyhow!("axtest coverage capture thread panicked: {msg}")
                })??;
            }
            let state = self.state.lock().unwrap();
            if let Some(error) = &state.error {
                bail!("{error}");
            }
            if state.dumped {
                println!("  coverage: {}", state.profraw_path.display());
            } else {
                bail!(
                    "axtest coverage was enabled but no coverage profile was captured at {}",
                    state.profraw_path.display()
                );
            }
            if state.deferred_fail {
                bail!("guest test failed after coverage was exported");
            }
            Ok(())
        }

        fn restore(&self) {
            let _ = io::stdout().flush();
            let _ = io::stderr().flush();
            unsafe {
                libc::dup2(self.saved_stdout, libc::STDOUT_FILENO);
                libc::dup2(self.saved_stderr, libc::STDERR_FILENO);
            }
        }
    }

    fn signal_coverage_completion(
        success_output: &QemuSuccessOutput,
        terminal: &mut impl Write,
    ) -> io::Result<()> {
        let marker = format!("{COVERAGE_DONE_MARKER}\n");
        success_output.append(marker.as_bytes());
        terminal.write_all(marker.as_bytes())
    }

    impl Drop for AxtestCoverageCaptureGuard {
        fn drop(&mut self) {
            self.restore();
            unsafe {
                libc::close(self.saved_stdout);
                libc::close(self.saved_stderr);
            }
            if let Some(reader) = self.reader.take() {
                let _ = reader.join();
            }
        }
    }

    impl AxtestCoverageState {
        fn push_bytes(&mut self, bytes: &[u8]) {
            self.line_buf.push_str(&String::from_utf8_lossy(bytes));
            while let Some(newline) = self.line_buf.find('\n') {
                let line = self.line_buf[..newline].trim_end_matches('\r').to_string();
                self.line_buf.drain(..=newline);
                self.process_line(&line);
            }
        }

        fn process_line(&mut self, line: &str) {
            if line.contains(DEFERRED_FAIL_MARKER) {
                self.deferred_fail = true;
                return;
            }
            if self.dumped || !line.starts_with(MARKER_PREFIX) {
                return;
            }
            match parse_coverage_marker(line).and_then(|(addr, size)| {
                self.dump_coverage(addr, size)
                    .map_err(|err| err.to_string())
            }) {
                Ok(()) => self.dumped = true,
                Err(err) => self.error = Some(err),
            }
        }

        fn dump_coverage(&mut self, addr: u64, size: usize) -> anyhow::Result<()> {
            let mut stream = self
                .monitor_conn
                .take()
                .or_else(|| {
                    // Fallback: connect on demand if pre-connection wasn't ready.
                    wait_and_connect_monitor(&self.monitor_socket).ok()
                })
                .with_context(|| {
                    format!(
                        "QEMU monitor socket was not available at {}",
                        self.monitor_socket.display()
                    )
                })?;
            remove_stale_profraw(&self.profraw_path).with_context(|| {
                format!(
                    "failed to remove stale coverage profile at {}",
                    self.profraw_path.display()
                )
            })?;
            let command = format!(
                "memsave 0x{addr:x} {size} \"{}\"\n",
                self.profraw_path.display()
            );
            stream
                .write_all(command.as_bytes())
                .context("failed to send QEMU memsave command")?;
            stream
                .flush()
                .context("failed to flush QEMU memsave command")?;
            wait_for_profraw(&self.profraw_path, size)?;
            stream
                .write_all(b"quit\n")
                .context("failed to request QEMU exit after coverage capture")?;
            stream.flush().context("failed to flush QEMU exit request")
        }
    }

    fn wait_for_profraw(path: &Path, size: usize) -> anyhow::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(metadata) = fs::metadata(path) {
                match metadata.len().cmp(&(size as u64)) {
                    std::cmp::Ordering::Equal => return Ok(()),
                    std::cmp::Ordering::Greater => bail!(
                        "QEMU memsave created coverage profile {} with unexpected size {}; \
                         expected {}",
                        path.display(),
                        metadata.len(),
                        size
                    ),
                    std::cmp::Ordering::Less => {}
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        bail!(
            "QEMU memsave did not create coverage profile {} with expected size {}",
            path.display(),
            size
        )
    }

    fn wait_and_connect_monitor(socket: &Path) -> anyhow::Result<UnixStream> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if socket.exists() {
                return UnixStream::connect(socket).with_context(|| {
                    format!("failed to connect QEMU monitor at {}", socket.display())
                });
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        bail!(
            "QEMU monitor socket was not created at {}",
            socket.display()
        )
    }

    fn parse_coverage_marker(line: &str) -> Result<(u64, usize), String> {
        let regex = Regex::new(r"\baddr=0x([0-9a-fA-F]+)\s+size=([0-9]+)\b").unwrap();
        let caps = regex
            .captures(line)
            .ok_or_else(|| format!("invalid axtest coverage marker: {line}"))?;
        let addr = u64::from_str_radix(&caps[1], 16)
            .map_err(|err| format!("invalid coverage address in `{line}`: {err}"))?;
        let size = caps[2]
            .parse::<usize>()
            .map_err(|err| format!("invalid coverage size in `{line}`: {err}"))?;
        if size == 0 {
            return Err("coverage profile size is zero".to_string());
        }
        Ok((addr, size))
    }

    #[cfg(test)]
    mod tests {
        use std::{io::BufRead, sync::mpsc};

        use super::*;
        use crate::support::qemu_success::{QemuSuccessOutput, verify_qemu_success_contract};

        #[test]
        fn completion_marker_reaches_qemu_success_contract() {
            let success_output = QemuSuccessOutput::new(&[COVERAGE_DONE_MARKER.to_string()]);
            let mut terminal = Vec::new();

            signal_coverage_completion(&success_output, &mut terminal).unwrap();

            verify_qemu_success_contract(
                Err(anyhow::anyhow!(
                    "QEMU stopped without matching a configured success regex"
                )),
                Some(&success_output),
            )
            .unwrap();
            assert_eq!(terminal, b"AXTEST_COVERAGE_DONE\n");
        }

        #[test]
        fn ignores_stale_profraw_before_memsave_completes() {
            let temp_dir = tempfile::tempdir().unwrap();
            let profraw_path = temp_dir.path().join("coverage.profraw");
            fs::write(&profraw_path, b"old-profile-data").unwrap();

            let (client, mut server) = UnixStream::pair().unwrap();
            let (written_tx, written_rx) = mpsc::channel();
            let writer_path = profraw_path.clone();
            let writer = std::thread::spawn(move || {
                let mut command = String::new();
                let mut reader = io::BufReader::new(&mut server);
                reader.read_line(&mut command).unwrap();
                assert!(command.starts_with("memsave 0x1234 4 "));
                assert!(
                    !writer_path.exists(),
                    "stale data must be removed before memsave"
                );
                fs::write(writer_path, b"new!").unwrap();
                let mut quit = String::new();
                reader.read_line(&mut quit).unwrap();
                assert_eq!(quit, "quit\n");
                written_tx.send(()).unwrap();
            });

            let mut state = AxtestCoverageState {
                monitor_socket: temp_dir.path().join("monitor.sock"),
                profraw_path: profraw_path.clone(),
                line_buf: String::new(),
                dumped: false,
                completion_signaled: false,
                deferred_fail: false,
                error: None,
                monitor_conn: Some(client),
            };

            state.dump_coverage(0x1234, 4).unwrap();
            let profile_after_dump = fs::read(&profraw_path).unwrap();
            written_rx.recv().unwrap();
            writer.join().unwrap();

            assert_eq!(profile_after_dump, b"new!");
        }

        #[test]
        fn exits_qemu_after_memsave_completes() {
            let temp_dir = tempfile::tempdir().unwrap();
            let profraw_path = temp_dir.path().join("coverage.profraw");

            let (client, mut server) = UnixStream::pair().unwrap();
            let writer_path = profraw_path.clone();
            let monitor = std::thread::spawn(move || {
                let mut reader = io::BufReader::new(&mut server);
                let mut memsave = String::new();
                reader.read_line(&mut memsave).unwrap();
                assert!(memsave.starts_with("memsave 0x1234 4 "));
                fs::write(writer_path, b"new!").unwrap();

                let mut quit = String::new();
                reader.read_line(&mut quit).unwrap();
                assert_eq!(quit, "quit\n");
            });

            let mut state = AxtestCoverageState {
                monitor_socket: temp_dir.path().join("monitor.sock"),
                profraw_path,
                line_buf: String::new(),
                dumped: false,
                completion_signaled: false,
                deferred_fail: false,
                error: None,
                monitor_conn: Some(client),
            };

            state.dump_coverage(0x1234, 4).unwrap();
            monitor.join().unwrap();
        }
    }
}

#[cfg(not(unix))]
mod capture {
    use super::AxtestCoveragePaths;
    use crate::support::qemu_success::QemuSuccessOutput;

    pub(crate) struct AxtestCoverageCaptureGuard;

    impl AxtestCoverageCaptureGuard {
        pub(crate) fn install(
            _paths: &AxtestCoveragePaths,
            _success_output: QemuSuccessOutput,
        ) -> std::io::Result<Self> {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "axtest coverage capture requires Unix QEMU monitor sockets",
            ))
        }

        pub(crate) fn finish(self) -> anyhow::Result<()> {
            Ok(())
        }
    }
}

pub(crate) use capture::AxtestCoverageCaptureGuard;

#[cfg(test)]
mod tests {
    use ostool::run::qemu::QemuConfig;

    use super::{
        AxtestCoveragePaths, COVERAGE_ERROR_REGEX, COVERAGE_FEATURE, Cargo, DEFERRED_FAIL_MARKER,
        STARRY_COVERAGE_FEATURE, prepare_starry_cargo, update_success_regex,
    };

    #[test]
    fn package_named_binary_keeps_package_level_profile_name() {
        let root = tempfile::tempdir().unwrap();
        let paths = AxtestCoveragePaths::new(
            root.path(),
            "starryos",
            "starryos",
            "scripts/targets/bare/x86_64-unknown-none.json",
        )
        .unwrap();

        assert_eq!(
            paths.profraw_path.file_name().unwrap(),
            "starryos-x86_64-unknown-none.profraw"
        );
    }

    #[test]
    fn starry_coverage_uses_package_forwarding_feature() {
        let mut cargo = Cargo::default();
        prepare_starry_cargo(&mut cargo);

        assert!(
            cargo
                .features
                .iter()
                .any(|feature| feature == STARRY_COVERAGE_FEATURE)
        );
        assert!(
            cargo
                .features
                .iter()
                .all(|feature| feature != COVERAGE_FEATURE)
        );
        assert!(
            cargo.env["CARGO_ENCODED_RUSTFLAGS"]
                .split('\x1f')
                .any(|flag| flag == "-Cllvm-args=-instrprof-atomic-counter-update-all")
        );
    }

    #[test]
    fn coverage_waits_for_host_profile_completion() {
        use crate::support::qemu_success::{
            QemuSuccessOutput, configured_success_regex, verify_qemu_success_contract,
        };

        let mut qemu = QemuConfig {
            shell_check_steps: vec![ostool::run::ShellCheckStep {
                success_regex: Some(vec!["(?m)^guest-suite-ok$".to_string()]),
                ..Default::default()
            }],
            ..QemuConfig::default()
        };

        update_success_regex(&mut qemu);

        let patterns = configured_success_regex(&qemu);
        for (transcript, expected) in [
            ("AXTEST_COVERAGE_DONE\n", false),
            ("guest-suite-ok\n", false),
            ("guest-suite-ok\nAXTEST_COVERAGE_DONE\n", true),
        ] {
            let output = QemuSuccessOutput::new(&patterns);
            output.append(transcript.as_bytes());
            assert_eq!(
                verify_qemu_success_contract(Ok(()), Some(&output)).is_ok(),
                expected,
                "suite and profile completion must both succeed: {transcript:?}"
            );
        }
        let error_regex = qemu
            .fail_regex
            .iter()
            .find(|regex| regex.contains("AXTEST_COVERAGE status=error"))
            .expect("coverage errors must fail QEMU without waiting for a profile");
        assert!(
            regex::Regex::new(error_regex)
                .unwrap()
                .is_match("AXTEST_COVERAGE status=error reason=unsupported bitmap")
        );
    }

    #[test]
    fn deferred_failure_cannot_stop_qemu_before_profile_capture() {
        let immediate_failure = "(?i)panic".to_string();
        let mut qemu = QemuConfig {
            fail_regex: vec![
                immediate_failure.clone(),
                format!("(?m)^{DEFERRED_FAIL_MARKER}$"),
            ],
            ..QemuConfig::default()
        };

        update_success_regex(&mut qemu);

        assert_eq!(
            qemu.fail_regex,
            vec![immediate_failure, COVERAGE_ERROR_REGEX.to_string()]
        );
    }
}
