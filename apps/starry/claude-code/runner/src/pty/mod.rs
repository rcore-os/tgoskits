//! Pure-std Linux PTY session driver, terminal query responder, and incremental ANSI stripper.

mod sys;
mod terminal;

use std::{
    ffi::c_int,
    fs::File,
    io::ErrorKind,
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

pub use terminal::{AnsiStream, QueryResponder, has_exact_rule_width, slice_from_offset};

/// Interactive child process attached to a real Linux PTY master/slave pair.
pub struct PtySession {
    master: File,
    child: Child,
    responder: QueryResponder,
    stream: AnsiStream,
    master_eof: bool,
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
            master,
            child,
            responder: QueryResponder::default(),
            stream: AnsiStream::default(),
            master_eof: false,
        })
    }

    pub fn plain_len(&self) -> usize {
        self.stream.output().len()
    }

    pub fn queries_answered(&self) -> usize {
        self.responder.queries_answered
    }

    pub fn write_all(&mut self, bytes: &[u8]) -> Result<(), String> {
        let mut written = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        while written < bytes.len() {
            match sys::write_fd(&self.master, &bytes[written..]) {
                Ok(0) => return Err("write PTY master returned 0 bytes".to_string()),
                Ok(n) => {
                    written += n;
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err("timed out writing to PTY master".to_string());
                    }
                    let _ = sys::poll_single_fd(&self.master, sys::POLLOUT, 50);
                }
                Err(err) => return Err(format!("write PTY master: {err}")),
            }
        }
        Ok(())
    }

    /// Updates PTY window dimensions via `TIOCSWINSZ`, relying on kernel `SIGWINCH` delivery.
    pub fn resize(&mut self, rows: u16, cols: u16) -> Result<(), String> {
        sys::set_winsize(&self.master, rows, cols).map_err(|e| format!("resize TIOCSWINSZ: {e}"))
    }

    pub fn is_alive(&mut self) -> Result<bool, String> {
        Ok(self
            .child
            .try_wait()
            .map_err(|e| format!("try_wait child: {e}"))?
            .is_none())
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
        match sys::poll_single_fd(&self.master, sys::POLLIN, timeout_ms) {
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
            match sys::read_fd(&self.master, &mut buf) {
                Ok(0) => {
                    self.master_eof = true;
                    break;
                }
                Ok(n) => {
                    let chunk = &buf[..n];
                    self.stream.push(chunk);
                    let reply = self.responder.feed(chunk);
                    if !reply.is_empty() {
                        let _ = self.write_all(&reply);
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) if err.raw_os_error() == Some(sys::EIO_ERRNO) => {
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
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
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
            "trap 'echo GOT_WINCH' WINCH; echo READY; read line; echo ECHO:$line",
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
}
