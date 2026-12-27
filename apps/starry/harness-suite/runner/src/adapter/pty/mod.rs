//! Pure-std Linux PTY session driver, terminal query responder, and
//! incremental ANSI/UTF-8 screen decoder.
//!
//! Adapted from PR #3205 (`apps/starry/claude-code/runner/src/pty/`) with
//! attribution; the suite's D6 dimension drives real TUIs through this
//! module and nothing outside [`PtySession`] touches raw file descriptors.

mod sys;
mod terminal;

use std::{
    ffi::c_int,
    fs::File,
    io::{self, ErrorKind},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

pub use terminal::{AnsiStream, QueryResponder, QuerySummary, has_exact_rule_width, slice_from_offset};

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

    /// Length of the committed plain-text screen transcript, usable as a
    /// monotonic offset into [`PtySession::screen`].
    pub fn plain_len(&self) -> usize {
        self.stream.output().len()
    }

    /// ANSI-stripped screen transcript (append-only).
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
                    if let Err(poll_err) = sys::poll_single_fd(master, sys::POLLOUT, 50) {
                        if poll_err.kind() != ErrorKind::Interrupted {
                            return Err(poll_err);
                        }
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
    pub struct RawModeGuard {
        fd: i32,
        saved: sys::Termios,
    }

    /// Puts `tty` into raw mode so every keystroke (including `Ctrl-C`) is
    /// delivered to the application as plain input.
    pub fn set_raw_mode(tty: &File) -> io::Result<RawModeGuard> {
        let saved = sys::get_termios(tty)?;
        let mut raw = saved;
        sys::make_raw(&mut raw);
        sys::set_termios(tty, &raw)?;
        Ok(RawModeGuard {
            fd: sys::raw_fd(tty),
            saved,
        })
    }

    impl Drop for RawModeGuard {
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
