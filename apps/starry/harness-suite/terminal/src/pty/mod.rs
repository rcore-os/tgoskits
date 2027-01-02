//! Pure-std Linux PTY session driver, terminal query responder, and incremental ANSI stripper.

mod sys;
mod terminal;

use std::{
    ffi::c_int,
    fs::File,
    io::{self, ErrorKind},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

pub use terminal::{
    AnsiStream, KeyFilter, QueryResponder, QuerySummary, has_exact_rule_width, max_run_of,
    slice_from_offset,
};

/// Interactive child process attached to a real Linux PTY master/slave pair.
pub struct PtySession {
    master: Option<File>,
    child: Child,
    responder: QueryResponder,
    stream: AnsiStream,
    master_eof: bool,
    child_reaped: bool,
}

impl PtySession {
    /// Spawns `cmd` as session leader attached to a newly allocated PTY of `(rows, cols)`.
    pub fn spawn(mut cmd: Command, rows: u16, cols: u16) -> Result<Self, String> {
        let (master, slave) = sys::open_pty_pair(rows, cols)?;
        let slave_out = slave
            .try_clone()
            .map_err(|e| format!("clone slave stdout: {e}"))?;
        let slave_err = slave
            .try_clone()
            .map_err(|e| format!("clone slave stderr: {e}"))?;

        cmd.stdin(Stdio::from(slave))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(slave_err));

        sys::configure_child_ctty(&mut cmd);

        let child = cmd.spawn().map_err(|e| format!("spawn PTY child: {e}"))?;
        Ok(Self {
            master: Some(master),
            child,
            responder: QueryResponder::default(),
            stream: AnsiStream::default(),
            master_eof: false,
            child_reaped: false,
        })
    }

    pub fn plain_len(&self) -> usize {
        self.stream.output().len()
    }

    /// ANSI-stripped screen transcript (append-only). Byte offsets taken via
    /// [`PtySession::plain_len`] stay valid char boundaries into this text.
    pub fn screen(&self) -> &str {
        self.stream.output()
    }

    pub fn query_summary(&self) -> QuerySummary {
        self.responder.summary()
    }

    pub fn write_all(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.write_all_io(bytes)
            .map_err(|e| format!("write PTY master: {e}"))
    }

    fn write_all_io(&mut self, bytes: &[u8]) -> io::Result<()> {
        let master = self
            .master
            .as_ref()
            .ok_or_else(|| io::Error::new(ErrorKind::BrokenPipe, "PTY master already closed"))?;
        let mut written = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        while written < bytes.len() {
            match sys::write_fd(master, &bytes[written..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        ErrorKind::WriteZero,
                        "write PTY master returned 0 bytes",
                    ));
                }
                Ok(n) => {
                    written += n;
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            ErrorKind::TimedOut,
                            "timed out writing to PTY master",
                        ));
                    }
                    if let Err(poll_err) = sys::poll_single_fd(master, sys::POLLOUT, 50)
                        && poll_err.kind() != ErrorKind::Interrupted
                    {
                        return Err(poll_err);
                    }
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    /// Updates PTY window dimensions via `TIOCSWINSZ`, relying on kernel `SIGWINCH` delivery.
    pub fn resize(&mut self, rows: u16, cols: u16) -> Result<(), String> {
        let master = self
            .master
            .as_ref()
            .ok_or_else(|| "PTY master already closed".to_string())?;
        sys::set_winsize(master, rows, cols).map_err(|e| format!("resize TIOCSWINSZ: {e}"))
    }

    pub fn is_alive(&mut self) -> Result<bool, String> {
        let status = self
            .child
            .try_wait()
            .map_err(|e| format!("try_wait child: {e}"))?;
        if status.is_some() && !self.child_reaped {
            sys::kill_process_group(self.child.id());
            self.child_reaped = true;
        }
        Ok(status.is_none())
    }

    /// Polls PTY output (answering terminal queries automatically) until `predicate` holds.
    pub fn wait_until<F>(
        &mut self,
        label: &str,
        timeout: Duration,
        mut predicate: F,
    ) -> Result<(), String>
    where
        F: FnMut(&str) -> bool,
    {
        if predicate(self.stream.output()) {
            return Ok(());
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let remaining_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(50) as c_int;
            self.poll_once(remaining_ms.max(1))?;
            if predicate(self.stream.output()) {
                return Ok(());
            }
            if let Some(status) = self
                .child
                .try_wait()
                .map_err(|e| format!("try_wait during {label}: {e}"))?
            {
                if !self.child_reaped {
                    sys::kill_process_group(self.child.id());
                    self.child_reaped = true;
                }
                let _ = self.drain_nonblocking();
                self.stream.finish();
                if predicate(self.stream.output()) {
                    return Ok(());
                }
                return Err(format!(
                    "child exited early ({status}) while waiting for {label}; tail:\n{}",
                    self.tail_snippet(1200)
                ));
            }
        }
        Err(format!(
            "timed out after {:?} waiting for {label}; queries_answered={}; tail:\n{}",
            timeout,
            self.responder.queries_answered,
            self.tail_snippet(1200)
        ))
    }

    /// Waits for the child process to exit while continuing to drain PTY output & queries.
    pub fn wait_exit(&mut self, timeout: Duration) -> Result<ExitStatus, String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self
                .child
                .try_wait()
                .map_err(|e| format!("try_wait exit: {e}"))?
            {
                if !self.child_reaped {
                    sys::kill_process_group(self.child.id());
                    self.child_reaped = true;
                }
                let _ = self.drain_nonblocking();
                self.stream.finish();
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "timed out after {:?} waiting for child exit; tail:\n{}",
                    timeout,
                    self.tail_snippet(1200)
                ));
            }
            let remaining_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(50) as c_int;
            self.poll_once(remaining_ms.max(1))?;
        }
    }

    fn poll_once(&mut self, timeout_ms: c_int) -> Result<(), String> {
        if self.master_eof {
            sys::poll_timeout_only(timeout_ms);
            return Ok(());
        }
        let Some(master) = self.master.as_ref() else {
            self.master_eof = true;
            sys::poll_timeout_only(timeout_ms);
            return Ok(());
        };
        match sys::poll_single_fd(master, sys::POLLIN, timeout_ms) {
            Ok(Some(revents)) if (revents & (sys::POLLIN | sys::POLLHUP | sys::POLLERR)) != 0 => {
                self.drain_nonblocking()?;
            }
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(format!("poll PTY master: {err}")),
        }
        Ok(())
    }

    fn drain_nonblocking(&mut self) -> Result<(), String> {
        let mut buf = [0u8; 4096];
        loop {
            let Some(master) = self.master.as_ref() else {
                self.master_eof = true;
                break;
            };
            match sys::read_fd(master, &mut buf) {
                Ok(0) => {
                    self.master_eof = true;
                    break;
                }
                Ok(n) => {
                    let chunk = &buf[..n];
                    self.stream.push(chunk);
                    let (reply, matched) = self.responder.scan(chunk);
                    if !reply.is_empty() {
                        match self.write_all_io(&reply) {
                            Ok(()) => self.responder.record_answered(matched),
                            Err(err) if sys::is_pty_hangup(&err) => {
                                self.master_eof = true;
                                break;
                            }
                            Err(err) => {
                                return Err(format!("write PTY terminal query reply: {err}"));
                            }
                        }
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) if sys::is_pty_hangup(&err) => {
                    self.master_eof = true;
                    break;
                }
                Err(err) => return Err(format!("read PTY master: {err}")),
            }
        }
        Ok(())
    }

    fn tail_snippet(&self, max_bytes: usize) -> String {
        let out = self.stream.output();
        let start = out.len().saturating_sub(max_bytes);
        slice_from_offset(out, start).to_string()
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        // Close master first so the kernel delivers SIGHUP/EOF, then terminate the entire
        // child session/process group (`pgid == child.id()` from `setsid()`) before waiting
        // unconditionally on the direct child so neither zombies nor escaped descendants remain.
        drop(self.master.take());
        if !self.child_reaped {
            sys::kill_process_group(self.child.id());
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.child_reaped = true;
        }
    }
}

/// TUI-side helpers: raw mode, `SIGWINCH` notification and window-size
/// queries for interactive apps spawned inside a [`PtySession`].
pub mod ui {
    use std::{
        fs::File,
        io,
        sync::atomic::{AtomicBool, AtomicPtr, Ordering},
    };

    use super::sys;

    static SIGWINCH_FLAG: AtomicPtr<AtomicBool> = AtomicPtr::new(std::ptr::null_mut());

    extern "C" fn on_sigwinch(_sig: i32) {
        let ptr = SIGWINCH_FLAG.load(Ordering::SeqCst);
        if !ptr.is_null() {
            // SAFETY: only ever stored from a `&'static AtomicBool`.
            unsafe { &*ptr }.store(true, Ordering::SeqCst);
        }
    }

    /// RAII raw-mode switch: disables ICANON/ECHO/ISIG on `tty` and restores
    /// the previous terminal mode when dropped.
    ///
    /// The guard borrows the `File` it was created from, so the descriptor
    /// cannot be closed before the restore runs; the stored `fd` is therefore
    /// always still open while `Drop` uses it.
    pub struct RawModeGuard<'tty> {
        fd: i32,
        saved: sys::Termios,
        _tty: std::marker::PhantomData<&'tty File>,
    }

    /// Puts `tty` into raw mode so every keystroke (including `Ctrl-C`) is
    /// delivered to the application as plain input.
    pub fn set_raw_mode(tty: &File) -> io::Result<RawModeGuard<'_>> {
        let saved = sys::get_termios(tty)?;
        let mut raw = saved;
        sys::make_raw(&mut raw);
        sys::set_termios(tty, &raw)?;
        Ok(RawModeGuard {
            fd: sys::raw_fd(tty),
            saved,
            _tty: std::marker::PhantomData,
        })
    }

    impl Drop for RawModeGuard<'_> {
        fn drop(&mut self) {
            // Restoring is best-effort: the process is usually exiting anyway.
            let _ = sys::set_termios_fd(self.fd, &self.saved);
        }
    }

    /// Installs a `SIGWINCH` handler that raises `flag`; the app polls the
    /// flag and re-renders. Returns `false` when the platform has no signal
    /// plumbing (the flag then never fires).
    pub fn install_sigwinch_flag(flag: &'static AtomicBool) -> bool {
        SIGWINCH_FLAG.store(
            flag as *const AtomicBool as *mut AtomicBool,
            Ordering::SeqCst,
        );
        sys::install_signal_handler(on_sigwinch)
    }

    /// Returns `(rows, cols)` of the terminal behind `tty`.
    pub fn window_size(tty: &File) -> io::Result<(u16, u16)> {
        sys::get_winsize(tty)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "linux")]
    fn pty_session_runs_command_and_receives_sigwinch() {
        if !std::path::Path::new("/dev/ptmx").exists() {
            return;
        }
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "got=0; trap 'got=1; echo GOT_WINCH' WINCH; echo READY;              while ! read \
             line; do [ \"$got\" -eq 1 ] || exit 1; got=0; done;              echo ECHO:$line",
        ]);
        let mut pty = PtySession::spawn(cmd, 40, 120).expect("spawn sh in PTY");
        pty.wait_until("READY", Duration::from_secs(5), |s| s.contains("READY"))
            .expect("wait READY");
        pty.resize(30, 100).expect("resize PTY");
        pty.write_all(b"hello_pty\r").expect("write line");
        pty.wait_until("ECHO_AND_WINCH", Duration::from_secs(5), |s| {
            s.contains("ECHO:hello_pty") && s.contains("GOT_WINCH")
        })
        .expect("must observe both ECHO and kernel TIOCSWINSZ SIGWINCH");
        let status = pty.wait_exit(Duration::from_secs(5)).expect("wait exit");
        assert!(status.success(), "unexpected status: {status}");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn timeout_drop_kills_process_group_and_reaps_session_leader() {
        use std::path::Path;
        if !Path::new("/dev/ptmx").exists() || !Path::new("/proc/self").exists() {
            return;
        }

        struct PgCleanupGuard(u32);
        impl Drop for PgCleanupGuard {
            fn drop(&mut self) {
                if self.0 > 1 {
                    sys::kill_process_group(self.0);
                }
            }
        }

        let dir = tempfile::tempdir().expect("create temp dir for PTY drop test");
        let fifo = dir.path().join("hold.fifo");

        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(
                r#"trap '' HUP TERM INT; mkfifo "$1"; (trap '' HUP TERM INT; exec 9<>"$1"; read _x <&9) & sub=$!; exec 9<>"$1"; echo "PIDS:$$:$sub"; read _y <&9"#,
            )
            .arg("sh")
            .arg(&fifo);

        let mut pty = PtySession::spawn(cmd, 24, 80).expect("spawn PTY session");
        let mut parsed_pids: Option<(u32, u32)> = None;
        pty.wait_until("SPAWN_PIDS", Duration::from_secs(5), |out| {
            for line in out.lines() {
                if let Some(rest) = line.trim().strip_prefix("PIDS:")
                    && let Some((l_str, g_str)) = rest.split_once(':')
                    && let (Ok(l_pid), Ok(g_pid)) = (l_str.parse::<u32>(), g_str.parse::<u32>())
                {
                    parsed_pids = Some((l_pid, g_pid));
                    return true;
                }
            }
            false
        })
        .expect("read leader and grandchild PIDs");

        let (leader_pid, grandchild_pid) = parsed_pids.expect("PIDs parsed");
        let _cleanup = PgCleanupGuard(leader_pid);

        assert!(Path::new(&format!("/proc/{leader_pid}")).exists());
        assert!(Path::new(&format!("/proc/{grandchild_pid}")).exists());

        // Trigger real timeout error path, then drop PtySession.
        let err = pty
            .wait_until("NEVER_READY", Duration::from_millis(20), |out| {
                out.contains("UNREACHABLE_SENTINEL")
            })
            .expect_err("wait_until must time out");
        assert!(err.contains("timed out"), "unexpected error: {err}");
        drop(pty);

        // Direct child must already be waited/reaped synchronously before Drop returns.
        assert!(
            !Path::new(&format!("/proc/{leader_pid}")).exists(),
            "session leader {leader_pid} still present (alive or zombie) after PtySession::Drop"
        );

        // Derived grandchild in the same session/process group must also be killed (either fully
        // reaped by init/systemd or in terminal Z/X state if container PID 1 does not reap orphans).
        fn proc_terminated(pid: u32) -> bool {
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                return true;
            };
            let Some((_, after_comm)) = stat.rsplit_once(')') else {
                return false;
            };
            matches!(
                after_comm.trim_start().as_bytes().first(),
                Some(b'Z' | b'X' | b'x')
            )
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        while !proc_terminated(grandchild_pid) && Instant::now() < deadline {
            sys::poll_timeout_only(10);
        }
        assert!(
            proc_terminated(grandchild_pid),
            "derived grandchild {grandchild_pid} escaped PtySession::Drop cleanup"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn pty_session_answers_terminal_queries_over_real_pty() {
        if !std::path::Path::new("/dev/ptmx").exists() {
            return;
        }
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            r#"stty -icanon -echo && printf '\033[?u\033[c' && hex=$(dd bs=1 count=12 2>/dev/null | od -An -tx1 | tr -d ' \n') && printf '\nREPLY_HEX:%s\n' "$hex""#,
        ]);
        let mut pty = PtySession::spawn(cmd, 24, 80).expect("spawn sh for PTY query test");
        // Expected reply bytes: `\x1b[?0u` (`1b5b3f3075`) + `\x1b[?62;c` (`1b5b3f36323b63`).
        pty.wait_until("QUERY_REPLY_HEX", Duration::from_secs(5), |s| {
            s.contains("REPLY_HEX:1b5b3f30751b5b3f36323b63")
        })
        .expect("child must read back exact Kitty + DA1 replies from PTY slave stdin");
        let status = pty.wait_exit(Duration::from_secs(5)).expect("wait exit");
        assert!(status.success(), "unexpected status: {status}");
        let summary = pty.query_summary();
        assert_eq!(summary.answered, 2);
        assert!(summary.has_kitty_keyboard());
        assert!(summary.has_primary_da1());
    }
}
