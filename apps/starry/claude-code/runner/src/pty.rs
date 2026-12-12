//! Pure-std Linux PTY session driver, terminal query responder, and incremental ANSI stripper.

use std::{
    ffi::{CStr, CString, c_char, c_int, c_short, c_ulong, c_void},
    fs::File,
    io::{self, ErrorKind},
    os::unix::{
        io::{AsRawFd, FromRawFd},
        process::CommandExt,
    },
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

#[cfg(target_env = "musl")]
type IoctlReq = c_int;
#[cfg(not(target_env = "musl"))]
type IoctlReq = c_ulong;

const O_RDWR: c_int = 0x2;
const O_NOCTTY: c_int = 0x100;
const O_NONBLOCK: c_int = 0x800;
const O_CLOEXEC: c_int = 0x80000;
const F_GETFL: c_int = 3;
const F_SETFL: c_int = 4;

const TIOCSCTTY: IoctlReq = 0x540E as IoctlReq;
const TIOCSWINSZ: IoctlReq = 0x5414 as IoctlReq;
const TIOCSPTLCK: IoctlReq = 0x4004_5431u32 as IoctlReq;
const TIOCGPTN: IoctlReq = 0x8004_5430u32 as IoctlReq;

const POLLIN: c_short = 0x001;
const POLLOUT: c_short = 0x004;
const POLLERR: c_short = 0x008;
const POLLHUP: c_short = 0x010;

const EIO_ERRNO: i32 = 5;

#[repr(C)]
struct Winsize {
    ws_row: u16,
    ws_col: u16,
    ws_xpixel: u16,
    ws_ypixel: u16,
}

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

// SAFETY: Standard POSIX / Linux libc C-ABI declarations matching musl and glibc on Linux x86_64.
unsafe extern "C" {
    fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn ioctl(fd: c_int, request: IoctlReq, ...) -> c_int;
    fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
    fn setsid() -> c_int;
}

/// Opens an existing PTY device path with `O_RDWR | O_NOCTTY | O_CLOEXEC` and owns the returned fd.
fn open_pty_device(path: &CStr) -> io::Result<File> {
    // SAFETY: `path` is a valid NUL-terminated C string alive across the call; the fixed flags
    // `O_RDWR | O_NOCTTY | O_CLOEXEC` omit `O_CREAT`/`O_TMPFILE`, so `open` reads no variadic
    // `mode_t` argument.
    let fd = unsafe { open(path.as_ptr(), O_RDWR | O_NOCTTY | O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `open` just returned a fresh, valid, non-negative descriptor with unique ownership.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Unlocks the slave PTY associated with `master` via `TIOCSPTLCK`.
fn unlock_ptmx(master: &File) -> io::Result<()> {
    let unlock: c_int = 0;
    // SAFETY: `master` owns a live fd for `&File`; Linux `TIOCSPTLCK` expects a single variadic
    // pointer to an initialized, aligned `c_int` readable for the duration of the ioctl.
    if unsafe { ioctl(master.as_raw_fd(), TIOCSPTLCK, &unlock as *const c_int) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Queries the allocated `/dev/pts/<n>` index for `master` via `TIOCGPTN`.
fn pts_number(master: &File) -> io::Result<u32> {
    let mut ptn: u32 = 0;
    // SAFETY: `master` owns a live fd for `&File`; Linux `TIOCGPTN` expects a single variadic
    // pointer to writable, aligned `u32` storage alive for the duration of the ioctl.
    if unsafe { ioctl(master.as_raw_fd(), TIOCGPTN, &mut ptn as *mut u32) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(ptn)
}

/// Updates the terminal window size on `master` via `TIOCSWINSZ`.
fn set_winsize(master: &File, rows: u16, cols: u16) -> io::Result<()> {
    let ws = Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `master` owns a live fd for `&File`; Linux `TIOCSWINSZ` expects a single variadic
    // pointer to an initialized, `#[repr(C)]`-aligned `Winsize` readable across the ioctl.
    if unsafe { ioctl(master.as_raw_fd(), TIOCSWINSZ, &ws as *const Winsize) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Enables `O_NONBLOCK` on `file` via `fcntl(F_GETFL)` / `fcntl(F_SETFL)`.
fn set_nonblocking(file: &File) -> io::Result<()> {
    // SAFETY: `file` owns a live fd for `&File`; `F_GETFL` takes no variadic argument.
    let flags = unsafe { fcntl(file.as_raw_fd(), F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `file` owns a live fd for `&File`; `F_SETFL` takes one variadic `c_int` flag mask.
    if unsafe { fcntl(file.as_raw_fd(), F_SETFL, flags | O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Polls a single owned file descriptor for `events` up to `timeout_ms`, returning `revents`.
fn poll_single_fd(file: &File, events: c_short, timeout_ms: c_int) -> io::Result<Option<c_short>> {
    let mut pfd = PollFd {
        fd: file.as_raw_fd(),
        events,
        revents: 0,
    };
    // SAFETY: `&mut pfd` points to one valid, aligned `PollFd` alive for the call, matching
    // `nfds = 1`, and `file` remains open for `&File`.
    let ready = unsafe { poll(&mut pfd as *mut PollFd, 1, timeout_ms) };
    if ready < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((ready > 0).then_some(pfd.revents))
}

/// Waits up to `timeout_ms` via `poll` with `nfds = 0`.
fn poll_timeout_only(timeout_ms: c_int) {
    let mut dummy = PollFd {
        fd: -1,
        events: 0,
        revents: 0,
    };
    // SAFETY: `nfds = 0` tells `poll` not to access any `PollFd` entries while `&mut dummy`
    // stays non-null and properly aligned for strict C ABI pointer checks.
    let _ = unsafe { poll(&mut dummy as *mut PollFd, 0, timeout_ms) };
}

/// Performs one non-blocking POSIX `write` to an owned file descriptor.
fn write_fd(file: &File, buf: &[u8]) -> io::Result<usize> {
    // SAFETY: `file` owns a live fd for `&File`, and `buf.as_ptr()` is valid for `buf.len()`
    // readable bytes across the call.
    let n = unsafe { write(file.as_raw_fd(), buf.as_ptr().cast::<c_void>(), buf.len()) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(n as usize)
}

/// Performs one non-blocking POSIX `read` from an owned file descriptor.
fn read_fd(file: &File, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: `file` owns a live fd for `&File`, and `buf.as_mut_ptr()` is valid for `buf.len()`
    // writable bytes across the call.
    let n = unsafe {
        read(
            file.as_raw_fd(),
            buf.as_mut_ptr().cast::<c_void>(),
            buf.len(),
        )
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(n as usize)
}

/// Incremental scanner for terminal capability queries emitted by Ink / xterm TUIs.
#[derive(Default)]
pub struct QueryResponder {
    pending: Vec<u8>,
    pub queries_answered: usize,
}

impl QueryResponder {
    /// Feeds raw PTY master bytes and returns any terminal query responses to write back.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.pending.extend_from_slice(chunk);
        let mut replies = Vec::new();
        let mut i = 0;

        while i < self.pending.len() {
            if self.pending[i] != 0x1b {
                i += 1;
                continue;
            }
            let rem = &self.pending[i..];
            if rem.len() < 2 {
                break;
            }
            match rem[1] {
                b'[' => {
                    let Some(end) = find_csi_end(rem) else {
                        if rem.len() <= 32 {
                            break;
                        }
                        i += 2;
                        continue;
                    };
                    let seq = &rem[..=end];
                    if let Some(reply) = csi_query_reply(seq) {
                        replies.extend_from_slice(reply);
                        self.queries_answered += 1;
                    }
                    i += end + 1;
                }
                b']' => {
                    let Some(end) = find_osc_end(rem) else {
                        if rem.len() <= 32 {
                            break;
                        }
                        i += 2;
                        continue;
                    };
                    let seq = &rem[..=end];
                    if let Some(reply) = osc_query_reply(seq) {
                        replies.extend_from_slice(reply);
                        self.queries_answered += 1;
                    }
                    i += end + 1;
                }
                _ => {
                    i += 2;
                }
            }
        }

        if i > 0 {
            self.pending.drain(..i);
        }
        replies
    }
}

fn find_csi_end(seq: &[u8]) -> Option<usize> {
    for (idx, &b) in seq.iter().enumerate().skip(2) {
        if (0x40..=0x7E).contains(&b) {
            return Some(idx);
        }
    }
    None
}

fn find_osc_end(seq: &[u8]) -> Option<usize> {
    let mut j = 2;
    while j < seq.len() {
        if seq[j] == 0x07 {
            return Some(j);
        }
        if seq[j] == 0x1b && j + 1 < seq.len() && seq[j + 1] == b'\\' {
            return Some(j + 1);
        }
        j += 1;
    }
    None
}

fn csi_query_reply(seq: &[u8]) -> Option<&'static [u8]> {
    match seq {
        b"\x1b[6n" => Some(b"\x1b[1;1R"),
        b"\x1b[c" | b"\x1b[0c" => Some(b"\x1b[?62;c"),
        b"\x1b[>c" | b"\x1b[>0c" => Some(b"\x1b[>0;0;0c"),
        b"\x1b[?u" => Some(b"\x1b[?0u"),
        _ => None,
    }
}

fn osc_query_reply(seq: &[u8]) -> Option<&'static [u8]> {
    if seq.starts_with(b"\x1b]10;?") {
        Some(b"\x1b]10;rgb:ffff/ffff/ffff\x07")
    } else if seq.starts_with(b"\x1b]11;?") {
        Some(b"\x1b]11;rgb:0000/0000/0000\x07")
    } else {
        None
    }
}

/// Append-only incremental ANSI escape & UTF-8 decoder.
///
/// Holds back incomplete trailing ANSI escape sequences and incomplete trailing UTF-8
/// multi-byte runes so committed text in `output()` grows strictly monotonically and
/// byte offsets saved via `output().len()` always remain valid char boundaries.
#[derive(Default)]
pub struct AnsiStream {
    esc_buf: Vec<u8>,
    utf8_buf: Vec<u8>,
    output: String,
}

impl AnsiStream {
    pub fn push(&mut self, chunk: &[u8]) {
        self.esc_buf.extend_from_slice(chunk);
        let mut i = 0;

        while i < self.esc_buf.len() {
            if self.esc_buf[i] != 0x1b {
                self.utf8_buf.push(self.esc_buf[i]);
                i += 1;
                continue;
            }
            let rem = &self.esc_buf[i..];
            if rem.len() < 2 {
                break;
            }
            match rem[1] {
                b'[' => {
                    let Some(end) = find_csi_end(rem) else {
                        if rem.len() <= 64 {
                            break;
                        }
                        i += 2;
                        continue;
                    };
                    i += end + 1;
                }
                b']' | b'P' | b'_' | b'^' => {
                    let Some(end) = find_osc_end(rem) else {
                        if rem.len() <= 256 {
                            break;
                        }
                        i += 2;
                        continue;
                    };
                    i += end + 1;
                }
                _ => {
                    i += 2;
                }
            }
        }

        if i > 0 {
            self.esc_buf.drain(..i);
        }
        self.flush_utf8(false);
    }

    pub fn finish(&mut self) {
        self.flush_utf8(true);
    }

    pub fn output(&self) -> &str {
        &self.output
    }

    fn flush_utf8(&mut self, force_eof: bool) {
        let mut pos = 0;
        while pos < self.utf8_buf.len() {
            match std::str::from_utf8(&self.utf8_buf[pos..]) {
                Ok(valid) => {
                    self.output.push_str(valid);
                    pos = self.utf8_buf.len();
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        let valid = std::str::from_utf8(&self.utf8_buf[pos..pos + valid_up_to])
                            .expect("valid UTF-8 prefix");
                        self.output.push_str(valid);
                        pos += valid_up_to;
                    }
                    match err.error_len() {
                        Some(invalid_len) => {
                            self.output.push('\u{FFFD}');
                            pos += invalid_len;
                        }
                        None => {
                            if force_eof {
                                self.output.push('\u{FFFD}');
                                pos = self.utf8_buf.len();
                            } else {
                                break;
                            }
                        }
                    }
                }
            }
        }
        if pos > 0 {
            self.utf8_buf.drain(..pos);
        }
    }
}

/// Safely slices `text` from `offset`, clamping to the nearest valid char boundary.
pub fn slice_from_offset(text: &str, offset: usize) -> &str {
    let mut start = offset.min(text.len());
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    &text[start..]
}

/// Checks whether `text` contains a maximal contiguous run of `U+2500` (`─`) of exact length `cols`.
pub fn has_exact_rule_width(text: &str, cols: usize) -> bool {
    let mut run = 0usize;
    for ch in text.chars() {
        if ch == '─' {
            run += 1;
        } else {
            if run == cols {
                return true;
            }
            run = 0;
        }
    }
    run == cols
}

fn open_pty_pair(rows: u16, cols: u16) -> Result<(File, File), String> {
    let ptmx = CString::new("/dev/ptmx").expect("static path");
    let master = open_pty_device(&ptmx).map_err(|e| format!("open /dev/ptmx: {e}"))?;

    unlock_ptmx(&master).map_err(|e| format!("ioctl TIOCSPTLCK: {e}"))?;
    let ptn = pts_number(&master).map_err(|e| format!("ioctl TIOCGPTN: {e}"))?;
    set_winsize(&master, rows, cols).map_err(|e| format!("ioctl TIOCSWINSZ: {e}"))?;
    set_nonblocking(&master).map_err(|e| format!("fcntl O_NONBLOCK: {e}"))?;

    let slave_path = CString::new(format!("/dev/pts/{ptn}")).expect("pts path");
    // Open slave with O_CLOEXEC: Command::spawn dup2's onto fds 0/1/2 (clearing CLOEXEC on
    // 0/1/2) while keeping the original descriptor closed across exec.
    let slave = open_pty_device(&slave_path).map_err(|e| format!("open /dev/pts/{ptn}: {e}"))?;
    Ok((master, slave))
}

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
        let (master, slave) = open_pty_pair(rows, cols)?;
        let slave_out = slave
            .try_clone()
            .map_err(|e| format!("clone slave stdout: {e}"))?;
        let slave_err = slave
            .try_clone()
            .map_err(|e| format!("clone slave stderr: {e}"))?;

        cmd.stdin(Stdio::from(slave))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(slave_err));

        // SAFETY: The closure runs in the forked child right before `exec` and invokes only
        // async-signal-safe syscalls: `setsid()` takes no arguments, and `ioctl(0, TIOCSCTTY, 0)`
        // targets fd 0 (already dup2'd to the PTY slave by `Command::stdin` above) with a
        // pointer-width `0` argument (do not steal an existing controlling terminal).
        unsafe {
            cmd.pre_exec(|| {
                if setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                if ioctl(0, TIOCSCTTY, 0 as c_ulong) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }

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
            match write_fd(&self.master, &bytes[written..]) {
                Ok(0) => return Err("write PTY master returned 0 bytes".to_string()),
                Ok(n) => {
                    written += n;
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err("timed out writing to PTY master".to_string());
                    }
                    let _ = poll_single_fd(&self.master, POLLOUT, 50);
                }
                Err(err) => return Err(format!("write PTY master: {err}")),
            }
        }
        Ok(())
    }

    /// Updates PTY window dimensions via `TIOCSWINSZ`, relying on kernel `SIGWINCH` delivery.
    pub fn resize(&mut self, rows: u16, cols: u16) -> Result<(), String> {
        set_winsize(&self.master, rows, cols).map_err(|e| format!("resize TIOCSWINSZ: {e}"))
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
            poll_timeout_only(timeout_ms);
            return Ok(());
        }
        match poll_single_fd(&self.master, POLLIN, timeout_ms) {
            Ok(Some(revents)) if (revents & (POLLIN | POLLHUP | POLLERR)) != 0 => {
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
            match read_fd(&self.master, &mut buf) {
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
                Err(err) if err.raw_os_error() == Some(EIO_ERRNO) => {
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
    fn query_responder_handles_split_escape_sequences() {
        let mut r = QueryResponder::default();
        assert!(r.feed(b"hello \x1b").is_empty());
        assert!(r.feed(b"[6").is_empty());
        assert_eq!(r.feed(b"n\x1b[?u"), b"\x1b[1;1R\x1b[?0u");
        assert_eq!(r.queries_answered, 2);

        assert_eq!(r.feed(b"\x1b[c\x1b[>0c"), b"\x1b[?62;c\x1b[>0;0;0c");
        assert_eq!(r.queries_answered, 4);

        assert!(r.feed(b"\x1b]11;").is_empty());
        assert_eq!(r.feed(b"?\x1b\\"), b"\x1b]11;rgb:0000/0000/0000\x07");
        assert_eq!(r.queries_answered, 5);
    }

    #[test]
    fn ansi_stream_is_monotonic_across_split_utf8_and_escapes() {
        let mut s = AnsiStream::default();
        // Split 2-byte UTF-8 middle-dot (0xC2 0xB7) + 3-byte rule char (0xE2 0x94 0x80)
        // across chunks along with a split CSI sequence.
        s.push(b"\x1b[32mOK\x1b[0m \xc2");
        let off1 = s.output().len();
        assert_eq!(s.output(), "OK ");

        s.push(b"\xb7\xe2\x94");
        let off2 = s.output().len();
        assert!(off2 >= off1);
        assert_eq!(slice_from_offset(s.output(), off1), "·");

        s.push(b"\x80\x1b]0;title\x07\x1b[?2004hL3_TURN1_ACK\x1b[?2004l");
        assert_eq!(slice_from_offset(s.output(), off2), "─L3_TURN1_ACK");
        assert_eq!(s.output(), "OK ·─L3_TURN1_ACK");
    }

    #[test]
    fn exact_rule_width_distinguishes_100_from_120() {
        let r120 = format!("top\n{}\nbottom\n", "─".repeat(120));
        assert!(has_exact_rule_width(&r120, 120));
        assert!(!has_exact_rule_width(&r120, 100));

        let r100 = format!("top\n{}\nbottom\n", "─".repeat(100));
        assert!(has_exact_rule_width(&r100, 100));
        assert!(!has_exact_rule_width(&r100, 120));
    }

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
