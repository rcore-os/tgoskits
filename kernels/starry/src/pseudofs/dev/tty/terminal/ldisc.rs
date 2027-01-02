use alloc::{
    boxed::Box,
    collections::VecDeque,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
    task::Poll,
};

use axpoll::{IoEvents, Source};
use linux_raw_sys::general::{
    ECHOCTL, ECHOK, ICRNL, IGNCR, ISIG, ONLCR, OPOST, VEOF, VERASE, VKILL, VMIN, VTIME,
};
use ringbuf::{
    CachingCons, CachingProd,
    traits::{Consumer, Observer, Producer, Split},
};

use super::{Terminal, packet::PacketModeControl, termios::Termios2};
use crate::{
    StarryError, StarryResult,
    signal::SignalInfo,
    sync::Mutex,
    task::{
        future::{block_on, try_poll_shared},
        send_signal_to_process_group,
    },
};

const BUF_SIZE: usize = 4096;
const ECHO_QUEUE_CAP: usize = 4096;
const ECHO_WRITE_CHUNK: usize = 256;

type ReadBuf = Arc<ringbuf::StaticRb<u8, BUF_SIZE>>;

/// How should we process inputs?
pub enum ProcessMode {
    /// Spawns task for processing inputs, relying on an external event source
    /// to wake it up.
    InterruptDriven {
        input: Arc<Source>,
        output: Option<Arc<Source>>,
    },
    /// Do not process inputs.
    ///
    /// This is only used by the master side of pseudo tty. The argument is the
    /// [`Source`] for incoming data.
    Passive(Arc<Source>),
}

pub struct TtyConfig<R, W> {
    pub reader: R,
    pub writer: W,
    pub process_mode: ProcessMode,
}

pub trait TtyRead: Send + Sync + 'static {
    fn read(&mut self, buf: &mut [u8]) -> usize;

    /// Reads incoming bytes together with the backend session identity that
    /// produced them.
    ///
    /// Backends whose physical transport can disconnect and reconnect (such as
    /// USB serial) override this to capture the source generation atomically
    /// with the read batch so echo inherits that exact generation. PTY, UART
    /// serial, and local terminal keep the default unpinned
    /// [`TxWriteSession::ANY`].
    fn read_with_session(&mut self, buf: &mut [u8]) -> (usize, TxWriteSession) {
        (self.read(buf), TxWriteSession::ANY)
    }

    /// Discards bytes already queued by the underlying input source.
    ///
    /// Once this returns, a later [`Self::read`] must not expose bytes that
    /// were observable by this reader before the discard began.
    fn discard_input(&mut self) -> StarryResult<()>;

    /// Whether the writer peer has been fully closed (last fd dropped).
    /// A passive master can observe a later reopen. An interrupt-driven
    /// reader reports closure only when its input stream ends permanently.
    fn closed(&self) -> bool {
        false
    }
}
/// Bounded non-blocking transmit window held inside a TTY backend's producer
/// critical section.
///
/// The backend reserves up to [`Self::room`] bytes in its ordered output queue
/// before invoking the line-discipline closure. [`Self::append_exact`] must
/// accept every slice within the remaining room without allocating, waiting on
/// hardware or user locks, or triggering re-entrant wakes.
pub trait TxWindow {
    /// Remaining byte capacity guaranteed to be accepted by
    /// [`Self::append_exact`] during this transaction.
    fn room(&self) -> usize;

    /// Appends `bytes` into the reserved output window.
    ///
    /// # Panics
    /// Panics if `bytes.len() > self.room()`.
    fn append_exact(&mut self, bytes: &[u8]);
}

/// Opaque write-session identity captured when an endpoint-level
/// [`crate::device::StreamWrite`] write begins.
///
/// Backends whose physical transport can disconnect and reconnect across a
/// blocked write (such as USB serial) pin their current generation here and
/// re-verify it inside the same producer lock on every staged retry so a
/// staged suffix from generation `G1` can never leak into a reopened `G2`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxWriteSession(Option<u64>);

impl TxWriteSession {
    /// Unpinned session used by backends without reconnectable generations
    /// (PTY, UART serial, local terminal).
    pub const ANY: Self = Self(None);

    /// Pins the write session to a specific backend generation.
    #[cfg(feature = "usb")]
    pub const fn pinned(generation: u64) -> Self {
        Self(Some(generation))
    }

    /// Returns the pinned backend generation, if any.
    #[cfg(feature = "usb")]
    pub const fn generation(self) -> Option<u64> {
        self.0
    }

    pub(crate) const fn to_raw(self) -> u64 {
        match self.0 {
            Some(gen_id) => gen_id,
            None => u64::MAX,
        }
    }

    pub(crate) const fn from_raw(raw: u64) -> Self {
        if raw == u64::MAX {
            Self::ANY
        } else {
            Self(Some(raw))
        }
    }
}

/// Backend output contract shared by PTY, hardware serial, and USB serial TTYs.
///
/// # Commit point and lock ordering
/// - User writes are serialized per endpoint by [`crate::device::StreamWrite`]
///   (`Tty::write_lock`) outside all backend locks. Backends, TX workers, echo,
///   input readers, flush, termios updates, and close must never wait on the
///   user write lock.
/// - Asynchronous backends (PTY, UART, USB serial) treat acceptance into their
///   ordered output queue inside [`Self::with_tx`] as the user-visible commit
///   point. Subsequent hardware faults are reported through [`Self::tx_faulted`],
///   later writes, and [`Self::drain`] without rolling back returned input counts.
/// - Readiness snapshots ([`Self::poll_write`], [`Self::tx_faulted`],
///   [`Self::peer_closed`]) are advisory for `poll`/`epoll`; actual writes
///   always re-validate state inside [`Self::with_tx`].
pub trait TtyWrite: Send + Sync + 'static {
    #[cfg(feature = "local-terminal")]
    fn device_ioctl(
        &self,
        _current: &crate::task::UserTaskRef,
        _cmd: u32,
        _arg: usize,
    ) -> StarryResult<usize> {
        Err(StarryError::NotATty)
    }

    fn open(&self) -> StarryResult<()> {
        Ok(())
    }

    /// Called for every open of this side before the descriptor exists, so the
    /// side can account for it and refuse an open it cannot serve.
    fn opened(&self) -> StarryResult<()> {
        Ok(())
    }

    /// Account for each close and publish the last-close transition.
    fn closing(&self) {}

    /// Captures the backend's current write-session identity before waiting on
    /// `Tty::write_lock`; the captured snapshot is published only after
    /// acquiring `Tty::write_lock` so a reconnect while waiting on the lock
    /// rejects the stale write before its first commit.
    fn capture_write_session(&self) -> TxWriteSession {
        TxWriteSession::ANY
    }

    /// Enters the backend's non-blocking producer critical section with a
    /// bounded [`TxWindow`], validating under the same producer lock that the
    /// commit still belongs to `session`.
    ///
    /// Implementations must:
    /// - Validate session identity and terminal / faulted state before exposing
    ///   room (even if `f` appends zero bytes, so empty writes observe `EIO` /
    ///   hardware faults).
    /// - Never allocate, block on hardware I/O or `Tty::write_lock`, or invoke
    ///   re-entrant wakes while holding producer locks.
    /// - Commit appended bytes atomically in FIFO order and notify consumers
    ///   only after releasing producer locks.
    fn with_tx<R>(
        &self,
        session: TxWriteSession,
        f: impl FnOnce(&mut dyn TxWindow) -> R,
    ) -> StarryResult<R>
    where
        Self: Sized;

    /// Best-effort, non-blocking kernel-internal raw output (used by line
    /// discipline echo) bound to `session`, without re-running output
    /// translation and without acquiring `Tty::write_lock`.
    ///
    /// Returns `Ok(n)` (`0` for temporary backpressure) or `Err(_)` when
    /// `session` is invalidated or the backend has faulted/closed.
    fn try_write_echo(&self, session: TxWriteSession, buf: &[u8]) -> StarryResult<usize>
    where
        Self: Sized,
    {
        try_write_raw_in_session(self, session, buf)
    }

    /// Returns whether the output path can accept at least one ordinary byte
    /// (Linux `tty_write_room() > 0`), or preserves PTY slave hangup
    /// compatibility where `POLLOUT | POLLHUP` is reported after master close.
    fn poll_write(&self) -> bool {
        true
    }

    /// Readiness source notified whenever output buffer space is released
    /// (including `1 -> 2` transitions needed by `OPOST | ONLCR` newline
    /// writers), output is flushed, reconfigure resumes, `termios` relaxes
    /// newline width, `Tty::write_lock` unlocks, or a terminal close/fault
    /// occurs.
    fn tx_poll_source(&self) -> Option<Arc<Source>> {
        None
    }

    /// Returns whether the peer end of this terminal has closed (Linux
    /// `TTY_OTHER_CLOSED`), so `Tty::poll_ready()` reports `IoEvents::HUP`.
    fn peer_closed(&self) -> bool {
        false
    }

    /// Returns whether the transmit backend has entered a faulted/stopped
    /// terminal state, so `Tty::poll()` reports `IoEvents::ERR | IoEvents::HUP`.
    fn tx_faulted(&self) -> bool {
        false
    }

    /// Notifies TX waiters after a `termios` update lowers the atomic newline
    /// byte count (for example disabling `OPOST | ONLCR` from 2 bytes to 1).
    fn notify_output_threshold_relaxed(&self) {
        if let Some(source) = self.tx_poll_source() {
            source.notify(IoEvents::OUT);
        }
    }

    /// Publish peer events after the input or ioctl locks have been released.
    fn publish_pending(&self) {}

    fn flush_echo_before_input(&self) -> bool {
        false
    }

    fn max_sync_echo_bytes(&self) -> usize {
        if self.flush_echo_before_input() {
            usize::MAX
        } else {
            0
        }
    }

    fn drain(&self) -> StarryResult<()> {
        Ok(())
    }

    fn discard_output(&self) -> StarryResult<()> {
        Err(StarryError::Unsupported)
    }

    /// Only PTY masters expose packet control. Serial and slave terminals
    /// keep their normal byte stream and reject packet-mode ioctls.
    fn packet_mode(&self) -> Option<&dyn PacketModeControl> {
        None
    }
    /// Updates the PTY slave lock flag (`TIOCSPTLCK`).
    fn set_pty_lock(&self, _locked: bool) -> StarryResult<()> {
        Err(StarryError::NotATty)
    }

    /// Returns the PTY slave lock flag (`TIOCGPTLCK`).
    fn pty_lock(&self) -> StarryResult<bool> {
        Err(StarryError::NotATty)
    }

    fn termios_changed(&self, _old: &Termios2, _new: &Termios2) -> StarryResult<()> {
        Ok(())
    }

    /// Applies an output-side termios transaction and publishes it last.
    ///
    /// Serial backends override this to hold their shared output lock across
    /// drain, hardware configuration, and publication. The callback must only
    /// publish the already-validated terminal state.
    fn update_termios(
        &self,
        old: &Termios2,
        new: &Termios2,
        drain: bool,
        publish: &mut dyn FnMut(),
    ) -> StarryResult<()> {
        if drain {
            self.drain()?;
        }
        self.termios_changed(old, new)?;
        publish();
        Ok(())
    }
}

/// Returns whether `OPOST | ONLCR` (`\n` -> `\r\n`) output translation is active.
pub(crate) fn onlcr_enabled(term: &Termios2) -> bool {
    term.has_oflag(OPOST) && term.has_oflag(ONLCR)
}

/// Returns the byte count required to emit a single `\n` atomically under
/// `term` (`2` when `OPOST | ONLCR` expands `\n` to `\r\n`, else `1`).
///
/// General `POLLOUT` readiness uses positive write room (`> 0`) to match Linux
/// `n_tty_poll` / `pty_write_room`; this helper is used only to decide whether
/// a `termios` update may unblock a writer waiting for `\r\n` room.
pub(crate) fn output_newline_bytes(term: &Termios2) -> usize {
    if onlcr_enabled(term) { 2 } else { 1 }
}

/// Translates the longest prefix of `buf` whose output fits in `max_out` bytes
/// without splitting `\r\n`, emitting contiguous slices to `emit` and
/// returning the exact number of consumed input bytes.
pub(crate) fn translate_output_prefix(
    term: Option<&Termios2>,
    buf: &[u8],
    max_out: usize,
    mut emit: impl FnMut(&[u8]),
) -> usize {
    if buf.is_empty() || max_out == 0 {
        return 0;
    }
    if !term.is_some_and(onlcr_enabled) {
        let n = buf.len().min(max_out);
        emit(&buf[..n]);
        return n;
    }

    let mut used = 0usize;
    let mut consumed = 0usize;
    let mut run_start = 0usize;
    while consumed < buf.len() {
        if buf[consumed] == b'\n' {
            if used + 2 > max_out {
                break;
            }
            if run_start < consumed {
                emit(&buf[run_start..consumed]);
            }
            emit(b"\r\n");
            used += 2;
            consumed += 1;
            run_start = consumed;
        } else {
            if used + 1 > max_out {
                break;
            }
            used += 1;
            consumed += 1;
        }
    }
    if run_start < consumed {
        emit(&buf[run_start..consumed]);
    }
    consumed
}

/// Appends as many raw (already-translated) bytes from `buf` as fit in
/// `window`, returning the number of committed bytes.
pub(crate) fn append_raw_bytes_to_window(window: &mut dyn TxWindow, buf: &[u8]) -> usize {
    let take = buf.len().min(window.room());
    if take > 0 {
        window.append_exact(&buf[..take]);
    }
    take
}

/// Submits raw (already-translated) bytes to `writer` under `session`,
/// returning `Ok(0)` on temporary backpressure and `Err(_)` when `session` is
/// invalidated or the backend is faulted/closed.
pub(crate) fn try_write_raw_in_session<W: TtyWrite>(
    writer: &W,
    session: TxWriteSession,
    buf: &[u8],
) -> StarryResult<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    writer.with_tx(session, |window| append_raw_bytes_to_window(window, buf))
}

/// Translates and commits the longest prefix of `buf` accepted by `writer`'s
/// bounded non-blocking [`TxWindow`], applying `OPOST | ONLCR` when `term` is
/// `Some`.
///
/// - Empty `buf` still enters [`TtyWrite::with_tx`] once so terminal errors
///   (`EIO`, hardware fault) are checked without waiting for capacity.
/// - Non-empty `buf` returns `Ok(consumed)` with `1 <= consumed <= buf.len()`,
///   or `Err(StarryError::WouldBlock)` when the current window cannot accept
///   even the first input byte (including `room == 1` when the first byte is
///   `\n` under `OPOST | ONLCR`).
#[cfg(all(test, not(axtest)))]
pub(crate) fn write_tty_output<W: TtyWrite>(
    writer: &W,
    term: Option<&Termios2>,
    buf: &[u8],
) -> StarryResult<usize> {
    write_tty_output_in_session(writer, writer.capture_write_session(), term, buf)
}

/// Writes a prefix of `buf` into the backend's bounded non-blocking [`TxWindow`]
/// while enforcing that the commit occurs within `session` inside the backend's
/// producer lock, applying `OPOST | ONLCR` when `term` is `Some`.
pub(crate) fn write_tty_output_in_session<W: TtyWrite>(
    writer: &W,
    session: TxWriteSession,
    term: Option<&Termios2>,
    buf: &[u8],
) -> StarryResult<usize> {
    if buf.is_empty() {
        writer.with_tx(session, |_| ())?;
        return Ok(0);
    }
    let consumed = writer.with_tx(session, |window| {
        let room = window.room();
        translate_output_prefix(term, buf, room, |chunk| {
            window.append_exact(chunk);
        })
    })?;
    if consumed == 0 {
        return Err(StarryError::WouldBlock);
    }
    Ok(consumed)
}

struct InputReader<R, W> {
    terminal: Arc<Terminal>,

    reader: R,
    echo: EchoQueue<W>,

    buf_tx: CachingProd<ReadBuf>,
    read_buf: [u8; BUF_SIZE],
    read_range: Range<usize>,
    read_session: TxWriteSession,

    line_buf: Vec<u8>,
    line_read: Option<usize>,
    eof_ready: Arc<AtomicBool>,
}
impl<R: TtyRead, W: TtyWrite> InputReader<R, W> {
    fn discard_input(&mut self) -> StarryResult<()> {
        self.reader.discard_input()?;
        self.read_range = 0..0;
        self.read_session = TxWriteSession::ANY;
        self.line_buf.clear();
        self.line_read = None;
        Ok(())
    }

    pub fn drain_source_into_line_buffer(&mut self) -> bool {
        let mut progressed = false;
        if self.read_range.is_empty() {
            let (read, session) = self.reader.read_with_session(&mut self.read_buf);
            self.read_range = 0..read;
            self.read_session = if read > 0 {
                session
            } else {
                TxWriteSession::ANY
            };
            progressed |= read > 0;
        }
        let echo_session = self.read_session;
        let term = self.terminal.load_termios();
        let mut sent = 0;
        let mut echo = Vec::new();
        // Match Linux n_tty_set_termios(): switching from canonical to
        // non-canonical mode immediately commits any buffered partial line so
        // it is delivered in FIFO order ahead of subsequent input rather than
        // stranded in `line_buf`.
        if !term.canonical() && self.line_read.is_none() && !self.line_buf.is_empty() {
            self.line_read = Some(0);
        }
        loop {
            if let Some(offset) = &mut self.line_read {
                let read = self.buf_tx.push_slice(&self.line_buf[*offset..]);
                if read == 0 {
                    break;
                }
                sent += read;
                *offset += read;
                if *offset == self.line_buf.len() {
                    self.line_read = None;
                    self.line_buf.clear();
                }
                continue;
            }
            if self.buf_tx.is_full() || self.read_range.is_empty() {
                break;
            }
            let mut ch = self.read_buf[self.read_range.start];
            self.read_range.start += 1;
            progressed = true;

            if ch == b'\r' {
                if term.has_iflag(IGNCR) {
                    continue;
                }
                if term.has_iflag(ICRNL) {
                    ch = b'\n';
                }
            }

            let signaled = self.check_send_signal(&term, ch);

            let eof = term.canonical() && ch == term.special_char(VEOF);
            if term.echo() && !eof {
                Self::append_echo_char(&term, ch, &mut echo);
            }
            if signaled {
                self.line_buf.clear();
                self.line_read = None;
                continue;
            }
            if !term.canonical() {
                self.buf_tx.try_push(ch).unwrap();
                sent += 1;
                continue;
            }

            // Canonical mode
            if term.has_lflag(ECHOK) && ch == term.special_char(VKILL) {
                self.line_buf.clear();
                continue;
            }
            if ch == term.special_char(VERASE) {
                self.line_buf.pop();
                continue;
            }

            if ch == term.special_char(VEOF) {
                if self.line_buf.is_empty() {
                    self.eof_ready.store(true, Ordering::Release);
                    sent += 1;
                } else {
                    self.line_read = Some(0);
                }
                continue;
            }

            if term.is_eol(ch) {
                self.line_buf.push(ch);
                self.line_read = Some(0);
                continue;
            }

            if ch == b'\t' || !ch.is_ascii_control() {
                self.line_buf.push(ch);
                continue;
            }
        }

        if self.read_range.is_empty() {
            self.read_session = TxWriteSession::ANY;
        }

        if !echo.is_empty() {
            if echo.len() <= self.echo.max_sync_bytes() {
                self.echo.write_now(echo_session, &echo);
            } else {
                self.echo.enqueue(echo_session, &echo);
            }
        }

        sent > 0 || progressed
    }

    fn check_send_signal(&self, term: &Termios2, ch: u8) -> bool {
        if !term.has_lflag(ISIG) {
            return false;
        }
        if let Some(signo) = term.signo_for(ch) {
            if let Some(pg) = self.terminal.job_control.foreground() {
                let sig = SignalInfo::new_kernel(signo);
                if let Err(err) = send_signal_to_process_group(pg.pgid_number(), Some(sig)) {
                    warn!("Failed to send signal: {err:?}");
                }
            }
            true
        } else {
            false
        }
    }

    fn append_echo_char(term: &Termios2, ch: u8, out: &mut Vec<u8>) {
        match ch {
            b'\n' if term.has_oflag(OPOST) && term.has_oflag(ONLCR) => {
                out.extend_from_slice(b"\r\n");
            }
            b'\n' => out.push(b'\n'),
            b'\t' => out.push(b'\t'),
            ch if ch == term.special_char(VERASE) => out.extend_from_slice(b"\x08 \x08"),
            ch if ch == b' ' || ch.is_ascii_graphic() || !ch.is_ascii() => {
                out.push(ch);
            }
            ch if ch.is_ascii_control() && term.has_lflag(ECHOCTL) => {
                let escaped = if ch == b'\x7f' { b'?' } else { ch + 0x40 };
                out.extend_from_slice(&[b'^', escaped]);
            }
            ch if ch.is_ascii_control() => {
                out.push(ch);
            }
            other => {
                warn!("Ignored echo char: {other:#x}");
            }
        }
    }
}

#[cfg(all(test, not(axtest), feature = "usb"))]
type EchoSubmitHook = Box<dyn Fn(TxWriteSession, &[u8]) + Send + Sync>;

struct EchoSegment {
    session: TxWriteSession,
    bytes: VecDeque<u8>,
}

struct EchoQueue<W> {
    writer: W,
    segments: VecDeque<EchoSegment>,
    total_bytes: usize,
    dropped: usize,
    #[cfg(all(test, not(axtest), feature = "usb"))]
    before_submit: Option<EchoSubmitHook>,
}

impl<W: TtyWrite> EchoQueue<W> {
    fn new(writer: W) -> Self {
        Self {
            writer,
            segments: VecDeque::new(),
            total_bytes: 0,
            dropped: 0,
            #[cfg(all(test, not(axtest), feature = "usb"))]
            before_submit: None,
        }
    }

    #[cfg(all(test, not(axtest)))]
    fn len(&self) -> usize {
        self.total_bytes
    }

    fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    fn enqueue(&mut self, session: TxWriteSession, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }

        let space = ECHO_QUEUE_CAP.saturating_sub(self.total_bytes);
        let queued = bytes.len().min(space);
        if queued > 0 {
            if let Some(back) = self.segments.back_mut()
                && back.session == session
            {
                back.bytes.extend(bytes[..queued].iter().copied());
            } else {
                let mut seg_bytes = VecDeque::with_capacity(queued);
                seg_bytes.extend(bytes[..queued].iter().copied());
                self.segments.push_back(EchoSegment {
                    session,
                    bytes: seg_bytes,
                });
            }
            self.total_bytes += queued;
        }

        if queued < bytes.len() {
            self.dropped += bytes.len() - queued;
        }
    }

    fn max_sync_bytes(&self) -> usize {
        self.writer.max_sync_echo_bytes()
    }

    fn write_now(&mut self, session: TxWriteSession, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if !self.is_empty() {
            self.enqueue(session, bytes);
            return;
        }
        match self.writer.try_write_echo(session, bytes) {
            Ok(written) => {
                if written < bytes.len() {
                    self.enqueue(session, &bytes[written..]);
                }
            }
            Err(StarryError::WouldBlock) => {
                self.enqueue(session, bytes);
            }
            Err(_) => {
                // Session invalidated or backend faulted: drop stale echo
                // without queuing it behind newer sessions.
            }
        }
    }

    fn discard_pending(&mut self) {
        self.segments.clear();
        self.total_bytes = 0;
        self.dropped = 0;
    }

    #[cfg(all(test, not(axtest), feature = "usb"))]
    fn set_before_submit_hook(&mut self, hook: Option<EchoSubmitHook>) {
        self.before_submit = hook;
    }

    fn drain_available(&mut self) -> bool {
        let mut progressed = false;
        let mut chunk = [0u8; ECHO_WRITE_CHUNK];
        while let Some((session, len)) = self.segments.front().map(|front| {
            let len = front.bytes.len().min(ECHO_WRITE_CHUNK);
            let (head, tail) = front.bytes.as_slices();
            let head_len = head.len().min(len);
            chunk[..head_len].copy_from_slice(&head[..head_len]);
            if head_len < len {
                chunk[head_len..len].copy_from_slice(&tail[..len - head_len]);
            }
            (front.session, len)
        }) {
            #[cfg(all(test, not(axtest), feature = "usb"))]
            if let Some(hook) = self.before_submit.take() {
                hook(session, &chunk[..len]);
            }

            match self.writer.try_write_echo(session, &chunk[..len]) {
                Ok(0) | Err(StarryError::WouldBlock) => {
                    // Temporary backpressure: keep the uncommitted suffix
                    // queued until an OUT wakeup frees backend room.
                    break;
                }
                Ok(written) => {
                    let remove = written.min(len);
                    if let Some(front) = self.segments.front_mut() {
                        front.bytes.drain(..remove);
                        self.total_bytes -= remove;
                        if front.bytes.is_empty() {
                            self.segments.pop_front();
                        }
                    }
                    progressed = true;
                    if written < len {
                        break;
                    }
                }
                Err(_) => {
                    // Session invalidated or backend faulted: discard only this
                    // invalidated head segment and continue draining any
                    // newer-generation segments queued behind it.
                    if let Some(dropped_seg) = self.segments.pop_front() {
                        self.total_bytes -= dropped_seg.bytes.len();
                    }
                    progressed = true;
                }
            }
        }

        if self.dropped > 0 {
            let dropped = core::mem::take(&mut self.dropped);
            warn!("Dropped {dropped} tty echo byte(s)");
            progressed = true;
        }
        progressed
    }
}

struct SimpleReader<R> {
    reader: R,
    read_buf: [u8; BUF_SIZE],
    buf_tx: CachingProd<ReadBuf>,
}
impl<R: TtyRead> SimpleReader<R> {
    fn discard_input(&mut self) -> StarryResult<()> {
        self.reader.discard_input()
    }

    pub fn closed(&self) -> bool {
        self.reader.closed()
    }

    pub fn poll(&mut self) {
        let available = self.buf_tx.vacant_len().min(self.read_buf.len());
        if available == 0 {
            return;
        }

        let read = self.reader.read(&mut self.read_buf[..available]);
        let pushed = self.buf_tx.push_slice(&self.read_buf[..read]);
        debug_assert_eq!(pushed, read);
    }
}

enum Processor<R, W> {
    InterruptDriven(Arc<Mutex<InputReader<R, W>>>),
    Passive(Box<SimpleReader<R>>, Arc<Source>),
}

pub struct LineDiscipline<R, W> {
    terminal: Arc<Terminal>,
    buf_rx: CachingCons<ReadBuf>,
    input_ready: Arc<Source>,
    worker_source: Arc<Source>,
    input_ended: Arc<AtomicBool>,
    eof_ready: Arc<AtomicBool>,
    processor: Processor<R, W>,
}

impl<R, W> Drop for LineDiscipline<R, W> {
    fn drop(&mut self) {
        // A slave may be reopened. Only retirement of the owner, not the
        // transient last slave close, cancels its input worker here.
        if matches!(self.processor, Processor::InterruptDriven(_)) {
            self.input_ended.store(true, Ordering::Release);
            self.worker_source.notify_all(IoEvents::HUP);
        }
    }
}

impl<R: TtyRead, W: TtyWrite + Clone> LineDiscipline<R, W> {
    pub fn new(terminal: Arc<Terminal>, config: TtyConfig<R, W>) -> Self {
        let (buf_tx, buf_rx) = ReadBuf::default().split();

        let eof_ready = Arc::new(AtomicBool::new(false));
        let input_ready = Arc::new(Source::new());
        let worker_source = Arc::new(Source::new());
        let input_ended = Arc::new(AtomicBool::new(false));
        let worker_writer = config.writer.clone();
        let echo = EchoQueue::new(config.writer);
        let reader = InputReader {
            terminal: terminal.clone(),

            reader: config.reader,
            echo,

            buf_tx,
            read_buf: [0; BUF_SIZE],
            read_range: 0..0,
            read_session: TxWriteSession::ANY,

            line_buf: Vec::new(),
            line_read: None,
            eof_ready: eof_ready.clone(),
        };

        let processor = match config.process_mode {
            ProcessMode::InterruptDriven { input, output } => {
                let reader = Arc::new(Mutex::new(reader));
                Self::spawn_interrupt_driven_reader(
                    Arc::downgrade(&reader),
                    worker_writer,
                    input,
                    output,
                    input_ready.clone(),
                    worker_source.clone(),
                    input_ended.clone(),
                );
                Processor::InterruptDriven(reader)
            }
            ProcessMode::Passive(poll_rx) => {
                let InputReader { reader, buf_tx, .. } = reader;
                Processor::Passive(
                    Box::new(SimpleReader {
                        reader,
                        read_buf: [0; BUF_SIZE],
                        buf_tx,
                    }),
                    poll_rx,
                )
            }
        };
        Self {
            terminal,
            buf_rx,
            input_ready,
            worker_source,
            input_ended,
            eof_ready,
            processor,
        }
    }

    fn spawn_interrupt_driven_reader(
        reader: Weak<Mutex<InputReader<R, W>>>,
        writer: W,
        input_source: Arc<Source>,
        output_source: Option<Arc<Source>>,
        input_ready: Arc<Source>,
        worker_source: Arc<Source>,
        input_ended: Arc<AtomicBool>,
    ) {
        crate::task::kernel_thread_builder("tty-reader".into())
            .spawn(move || {
                loop {
                    let result = block_on(try_poll_shared(
                        || Self::pump_input(&reader, &writer, &input_ready, &input_ended),
                        |q| {
                            q.watch(&input_source, IoEvents::IN | IoEvents::HUP);
                            if let Some(output) = &output_source {
                                q.watch(output, IoEvents::OUT);
                            }
                            q.watch(&worker_source, IoEvents::OUT | IoEvents::HUP);
                        },
                    ));
                    if result.is_ok() {
                        break;
                    }
                    // A worker has no caller to report ENOMEM to.
                    crate::task::yield_now();
                }
            })
            .expect("failed to spawn kernel thread");
    }

    fn pump_input(
        reader: &Weak<Mutex<InputReader<R, W>>>,
        writer: &W,
        input_ready: &Source,
        input_ended: &AtomicBool,
    ) -> Poll<()> {
        if input_ended.load(Ordering::Acquire) {
            return Poll::Ready(());
        }
        let Some(reader) = reader.upgrade() else {
            return Poll::Ready(());
        };
        let (progressed, closed) = {
            let mut reader = reader.lock();
            // Only the slave has a PTY worker. Its master cannot reopen.
            // Sample closure before draining so a racing final write is seen.
            let closed = reader.reader.closed();
            let progressed = Self::drive_input_locked(&mut reader);
            (progressed, closed)
        };
        if input_ended.load(Ordering::Acquire) {
            return Poll::Ready(());
        }
        writer.publish_pending();
        if closed {
            input_ended.store(true, Ordering::Release);
            input_ready.notify_all(IoEvents::HUP);
            return Poll::Ready(());
        }
        if progressed {
            input_ready.notify(IoEvents::IN);
        }
        Poll::Pending
    }
}

impl<R: TtyRead, W: TtyWrite> LineDiscipline<R, W> {
    fn drive_input_locked(reader: &mut InputReader<R, W>) -> bool {
        // Echo is queued only by this pump. Drain it here rather than waking
        // ourselves under the reader lock; backend OUT signals resume retries.
        let mut progressed = false;
        reader.echo.drain_available();
        while reader.drain_source_into_line_buffer() {
            progressed = true;
            reader.echo.drain_available();
        }
        reader.echo.drain_available();
        progressed
    }

    pub fn drain_input(&mut self) -> StarryResult<()> {
        match &mut self.processor {
            Processor::InterruptDriven(reader) => {
                let mut reader = reader.lock();
                reader.discard_input()?;
                self.buf_rx.clear();
            }
            Processor::Passive(reader, _) => {
                reader.discard_input()?;
                self.buf_rx.clear();
            }
        }
        self.eof_ready.store(false, Ordering::Release);
        Ok(())
    }

    pub fn discard_pending_echo(&self) {
        if let Processor::InterruptDriven(reader) = &self.processor {
            // Synchronize with the input worker so echo generated before this
            // flush is either pending here or already queued in the backend.
            reader.lock().echo.discard_pending();
        }
    }

    /// Synchronizes line-discipline input state after a termios update
    /// (`TCSETS*` and `TCSETS*2`).
    ///
    /// Leaving `ICANON` must release any partial line buffered in `line_buf`
    /// before returning to userspace, and lowering `VMIN` (including down to
    /// `VMIN=0, VTIME=0` with an empty buffer) or releasing buffered bytes
    /// must wake waiting readers immediately.
    pub fn on_termios_updated(&mut self) -> Option<Arc<Source>> {
        let Processor::InterruptDriven(reader) = &self.processor else {
            return None;
        };
        let reader = reader.clone();
        self.sync_termios_update_locked(&mut reader.lock())
    }

    fn sync_termios_update_locked(
        &mut self,
        reader: &mut InputReader<R, W>,
    ) -> Option<Arc<Source>> {
        let progressed = Self::drive_input_locked(reader);
        let term = self.terminal.load_termios();
        let noncanon_zero_vmin =
            !term.canonical() && term.special_char(VMIN) == 0 && term.special_char(VTIME) == 0;
        (progressed || self.poll_read() || noncanon_zero_vmin).then(|| self.input_ready.clone())
    }

    pub fn input_events(&mut self, foreground: bool) -> IoEvents {
        let mut events = IoEvents::empty();
        if let Processor::Passive(reader, _) = &mut self.processor {
            // A last close is independent of queued data. Reopening the
            // slave clears the hangup without replacing the master's source.
            events.set(IoEvents::HUP, reader.closed());
            reader.poll();
            events.set(IoEvents::IN, !self.buf_rx.is_empty());
        } else {
            let ended = self.input_ended.load(Ordering::Acquire);
            events.set(IoEvents::HUP, ended);
            if foreground {
                let readable = if ended {
                    !self.buf_rx.is_empty()
                } else {
                    self.poll_read()
                };
                events.set(IoEvents::IN, readable);
            }
        }
        events
    }

    fn poll_read(&self) -> bool {
        let term = self.terminal.termios.lock_irqsave().clone();
        if term.canonical() {
            return self.eof_ready.load(Ordering::Acquire) || !self.buf_rx.is_empty();
        }
        // VMIN=0 means read() returns immediately with 0 bytes if empty, but
        // poll() should still only report POLLIN when actual data is present.
        // This matches Linux n_tty behavior: minimum_chars_to_read() treats
        // VMIN=0 as requiring at least 1 byte to wake poll().
        let vmin = term.special_char(VMIN) as usize;
        !self.buf_rx.is_empty() && (vmin == 0 || self.buf_rx.occupied_len() >= vmin)
    }

    pub fn rx_poll_source(&self) -> Arc<Source> {
        match &self.processor {
            Processor::InterruptDriven(_) => Arc::clone(&self.input_ready),
            Processor::Passive(_, set) => Arc::clone(set),
        }
    }

    pub fn read(&mut self, buf: &mut [u8]) -> StarryResult<usize> {
        self.read_with_prefix(buf, None)
    }

    /// Frames a single master read, rather than each backend buffer refill.
    pub fn read_packet(&mut self, buf: &mut [u8]) -> StarryResult<usize> {
        self.read_with_prefix(buf, Some(linux_raw_sys::general::TIOCPKT_DATA as u8))
    }

    fn read_with_prefix(&mut self, buf: &mut [u8], prefix: Option<u8>) -> StarryResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if let Processor::Passive(reader, _) = &mut self.processor {
            let closed = reader.closed();
            reader.poll();
            if !self.buf_rx.is_empty() {
                let prefix_len = if let Some(prefix) = prefix {
                    buf[0] = prefix;
                    1
                } else {
                    0
                };
                let consumed = self.buf_rx.pop_slice(&mut buf[prefix_len..]);
                if consumed > 0 {
                    // Refill the passive upper buffer immediately after
                    // consuming payload bytes so freed capacity propagates to
                    // the underlying reader (and wakes blocked PTY writers)
                    // without waiting for another read/poll.
                    reader.poll();
                }
                return Ok(prefix_len + consumed);
            }
            // An empty stream has no data header, including at EOF.
            return if closed {
                Ok(0)
            } else {
                Err(StarryError::WouldBlock)
            };
        }
        if prefix.is_some() {
            return Err(StarryError::NotATty);
        }
        if self.input_ended.load(Ordering::Acquire) {
            // No future input can satisfy a minimum read size.
            return Ok(self.buf_rx.pop_slice(buf));
        }

        let term = self.terminal.termios.lock_irqsave().clone();
        let vmin = if term.canonical() {
            1
        } else {
            let vtime = term.special_char(VTIME);
            if vtime > 0 {
                todo!();
            }
            term.special_char(VMIN) as usize
        };

        if buf.len() < vmin {
            return Err(StarryError::WouldBlock);
        }

        let available = self.buf_rx.occupied_len();
        if available == 0 {
            if term.canonical() && self.eof_ready.swap(false, Ordering::AcqRel) {
                return Ok(0);
            }
            if vmin == 0 {
                return Ok(0);
            }
            return Err(StarryError::WouldBlock);
        }
        if vmin > 0 && available < vmin {
            return Err(StarryError::WouldBlock);
        }

        Ok(self.buf_rx.pop_slice(buf))
    }

    pub fn worker_source(&self) -> Arc<Source> {
        self.worker_source.clone()
    }
}

/// Host-test driver exercising the real `InputReader`, `EchoQueue`, and
/// `LineDiscipline::drive_input_locked` path without requiring the bare-metal
/// `ax-task` scheduler.
#[cfg(all(test, not(axtest), feature = "usb"))]
pub(crate) struct TestInterruptLdisc<R: TtyRead, W: TtyWrite> {
    reader: InputReader<R, W>,
    buf_rx: CachingCons<ReadBuf>,
    input_ready: Arc<Source>,
    worker_source: Arc<Source>,
}

#[cfg(all(test, not(axtest), feature = "usb"))]
impl<R: TtyRead, W: TtyWrite> TestInterruptLdisc<R, W> {
    pub(crate) fn drain_echo_only(&mut self) -> bool {
        self.reader.echo.drain_available()
    }

    pub(crate) fn enqueue_echo(&mut self, session: TxWriteSession, bytes: &[u8]) {
        self.reader.echo.enqueue(session, bytes);
    }

    pub(crate) fn discard_pending_echo(&mut self) {
        self.reader.echo.discard_pending();
    }

    pub(crate) fn set_before_echo_submit_hook(&mut self, hook: Option<EchoSubmitHook>) {
        self.reader.echo.set_before_submit_hook(hook);
    }

    pub(crate) fn new(terminal: Arc<Terminal>, reader: R, writer: W) -> Self {
        let (buf_tx, buf_rx) = ReadBuf::default().split();
        let input_ready = Arc::new(Source::new());
        let worker_source = Arc::new(Source::new());
        let echo = EchoQueue::new(writer);
        let reader = InputReader {
            terminal,
            reader,
            echo,
            buf_tx,
            read_buf: [0; BUF_SIZE],
            read_range: 0..0,
            read_session: TxWriteSession::ANY,
            line_buf: Vec::new(),
            line_read: None,
            eof_ready: Arc::new(AtomicBool::new(false)),
        };
        Self {
            reader,
            buf_rx,
            input_ready,
            worker_source,
        }
    }

    pub(crate) fn drive_once(&mut self) -> bool {
        let mut echo_progressed = self.reader.echo.drain_available();
        let input_progressed = LineDiscipline::drive_input_locked(&mut self.reader);
        echo_progressed |= self.reader.echo.drain_available();
        if input_progressed {
            self.input_ready.notify(IoEvents::IN);
        }
        input_progressed || echo_progressed
    }

    pub(crate) fn drain_input_only(&mut self) -> bool {
        self.reader.drain_source_into_line_buffer()
    }

    pub(crate) fn echo_queue_len(&self) -> usize {
        self.reader.echo.len()
    }

    pub(crate) fn staged_rx_len(&self) -> usize {
        self.reader.read_range.len()
    }

    pub(crate) fn fill_rx_ring_leaving(&mut self, leave_free: usize) {
        let to_fill = self.reader.buf_tx.vacant_len().saturating_sub(leave_free);
        if to_fill > 0 {
            let filler = alloc::vec![b'Z'; to_fill];
            assert_eq!(self.reader.buf_tx.push_slice(&filler), to_fill);
        }
    }

    pub(crate) fn drain_rx_ring(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut tmp = [0u8; 256];
        loop {
            let n = self.buf_rx.pop_slice(&mut tmp);
            if n == 0 {
                break;
            }
            out.extend_from_slice(&tmp[..n]);
        }
        self.worker_source.notify(IoEvents::OUT);
        out
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use alloc::{sync::Arc, vec, vec::Vec};
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use axpoll::Source;
    use ringbuf::traits::{Observer, Split};

    use super::{
        BUF_SIZE, EchoQueue, InputReader, LineDiscipline, ProcessMode, ReadBuf, Termios2,
        TtyConfig, TtyRead, TtyWrite, TxWindow, TxWriteSession,
    };
    use crate::{StarryResult, pseudofs::dev::tty::terminal::Terminal};

    struct MockReader {
        data: Vec<u8>,
        pos: usize,
        closed: bool,
    }
    impl MockReader {
        fn new(data: Vec<u8>) -> Self {
            Self {
                data,
                pos: 0,
                closed: false,
            }
        }

        fn closed(data: Vec<u8>) -> Self {
            Self {
                data,
                pos: 0,
                closed: true,
            }
        }
    }
    impl TtyRead for MockReader {
        fn read(&mut self, buf: &mut [u8]) -> usize {
            let remaining = &self.data[self.pos..];
            let n = remaining.len().min(buf.len());
            buf[..n].copy_from_slice(&remaining[..n]);
            self.pos += n;
            n
        }

        fn discard_input(&mut self) -> StarryResult<()> {
            self.pos = self.data.len();
            Ok(())
        }

        fn closed(&self) -> bool {
            self.closed
        }
    }

    struct UnlimitedTxWindow {
        written: usize,
    }

    impl TxWindow for UnlimitedTxWindow {
        fn room(&self) -> usize {
            usize::MAX - self.written
        }

        fn append_exact(&mut self, bytes: &[u8]) {
            assert!(bytes.len() <= self.room());
            self.written += bytes.len();
        }
    }

    struct BudgetTxWindow<'a> {
        remaining: usize,
        written: usize,
        out: &'a mut Vec<u8>,
    }

    impl TxWindow for BudgetTxWindow<'_> {
        fn room(&self) -> usize {
            self.remaining
        }

        fn append_exact(&mut self, bytes: &[u8]) {
            assert!(bytes.len() <= self.remaining);
            self.remaining -= bytes.len();
            self.written += bytes.len();
            self.out.extend_from_slice(bytes);
        }
    }

    #[derive(Clone)]
    struct MockWriter;
    impl TtyWrite for MockWriter {
        fn with_tx<R>(
            &self,
            _session: TxWriteSession,
            f: impl FnOnce(&mut dyn TxWindow) -> R,
        ) -> StarryResult<R> {
            let mut win = UnlimitedTxWindow { written: 0 };
            Ok(f(&mut win))
        }
    }

    struct CountingWriter {
        calls: Arc<AtomicUsize>,
        bytes: Arc<AtomicUsize>,
    }

    impl TtyWrite for CountingWriter {
        fn with_tx<R>(
            &self,
            _session: TxWriteSession,
            f: impl FnOnce(&mut dyn TxWindow) -> R,
        ) -> StarryResult<R> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let mut win = UnlimitedTxWindow { written: 0 };
            let out = f(&mut win);
            self.bytes.fetch_add(win.written, Ordering::Relaxed);
            Ok(out)
        }
    }

    struct OrderedEchoWriter {
        calls: Arc<AtomicUsize>,
        bytes: Arc<AtomicUsize>,
    }

    impl TtyWrite for OrderedEchoWriter {
        fn with_tx<R>(
            &self,
            _session: TxWriteSession,
            f: impl FnOnce(&mut dyn TxWindow) -> R,
        ) -> StarryResult<R> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let mut win = UnlimitedTxWindow { written: 0 };
            let out = f(&mut win);
            self.bytes.fetch_add(win.written, Ordering::Relaxed);
            Ok(out)
        }

        fn flush_echo_before_input(&self) -> bool {
            true
        }
    }

    struct LimitedEchoWriter {
        calls: Arc<AtomicUsize>,
        bytes: Arc<AtomicUsize>,
        limit: usize,
    }

    impl TtyWrite for LimitedEchoWriter {
        fn with_tx<R>(
            &self,
            _session: TxWriteSession,
            f: impl FnOnce(&mut dyn TxWindow) -> R,
        ) -> StarryResult<R> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let mut win = UnlimitedTxWindow { written: 0 };
            let out = f(&mut win);
            self.bytes.fetch_add(win.written, Ordering::Relaxed);
            Ok(out)
        }

        fn max_sync_echo_bytes(&self) -> usize {
            self.limit
        }
    }

    struct BackpressuredWriter {
        calls: Arc<AtomicUsize>,
        output: Arc<std::sync::Mutex<Vec<u8>>>,
        budget: Arc<AtomicUsize>,
        would_block: Arc<AtomicBool>,
    }

    impl TtyWrite for BackpressuredWriter {
        fn with_tx<R>(
            &self,
            _session: TxWriteSession,
            f: impl FnOnce(&mut dyn TxWindow) -> R,
        ) -> StarryResult<R> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.would_block.load(Ordering::Acquire) {
                return Err(crate::StarryError::WouldBlock);
            }
            let avail = self.budget.load(Ordering::Acquire);
            let mut output = self.output.lock().unwrap();
            let mut win = BudgetTxWindow {
                remaining: avail,
                written: 0,
                out: &mut output,
            };
            let out = f(&mut win);
            self.budget.fetch_sub(win.written, Ordering::AcqRel);
            Ok(out)
        }

        fn flush_echo_before_input(&self) -> bool {
            true
        }

        fn max_sync_echo_bytes(&self) -> usize {
            64
        }
    }

    struct PanicWriter;
    impl TtyWrite for PanicWriter {
        fn with_tx<R>(
            &self,
            _session: TxWriteSession,
            _f: impl FnOnce(&mut dyn TxWindow) -> R,
        ) -> StarryResult<R> {
            panic!("canonical input drain must not synchronously write echo bytes");
        }
    }

    fn make_reader(
        data: Vec<u8>,
    ) -> (
        InputReader<MockReader, MockWriter>,
        ringbuf::CachingCons<ReadBuf>,
    ) {
        let (buf_tx, buf_rx) = ReadBuf::default().split();
        let reader = InputReader {
            terminal: Arc::new(Terminal::default()),
            reader: MockReader::new(data),
            echo: EchoQueue::new(MockWriter),
            buf_tx,
            read_buf: [0; BUF_SIZE],
            read_range: 0..0,
            read_session: TxWriteSession::ANY,
            line_buf: Vec::new(),
            line_read: None,
            eof_ready: Arc::new(AtomicBool::new(false)),
        };
        (reader, buf_rx)
    }

    /// Regression test: a canonical-mode input longer than BUF_SIZE characters
    /// (with no newline in the first chunk) must not stall drain_source_into_line_buffer.
    ///
    /// Before the fix, the function returned `sent > 0` which was false after the
    /// first BUF_SIZE bytes were consumed into line_buf (no newline yet), causing
    /// drive_input() to stop looping and the remaining input (including the newline)
    /// to be silently dropped.  The board CI symptom was shell commands being
    /// truncated to the first BUF_SIZE characters (e.g. "sleep 5; ..." → "leep 5; ...").
    #[test]
    fn canonical_long_line_drain_continues_past_buf_size() {
        // BUF_SIZE ordinary chars followed by '\n' — total BUF_SIZE+1 bytes.
        let mut data: Vec<u8> = (0..BUF_SIZE).map(|_| b'a').collect();
        data.push(b'\n');

        let (mut reader, rx) = make_reader(data);

        // First drain: reads the BUF_SIZE 'a' bytes into line_buf; no newline yet,
        // so nothing reaches buf_rx.  Must still return true (progress was made).
        assert!(
            reader.drain_source_into_line_buffer(),
            "first drain must return true even though buf_rx is still empty"
        );
        assert_eq!(
            rx.occupied_len(),
            0,
            "buf_rx must remain empty before the newline is processed"
        );

        // Second drain: reads the '\n', completes the line, flushes to buf_rx.
        reader.drain_source_into_line_buffer();
        assert!(
            rx.occupied_len() > 0,
            "buf_rx must contain data after the newline is processed"
        );
    }

    #[test]
    fn canonical_echo_is_batched_after_input_progress() {
        let (buf_tx, rx) = ReadBuf::default().split();
        let calls = Arc::new(AtomicUsize::new(0));
        let bytes = Arc::new(AtomicUsize::new(0));
        let mut reader = InputReader {
            terminal: Arc::new(Terminal::default()),
            reader: MockReader::new(b"hello\n".to_vec()),
            echo: EchoQueue::new(CountingWriter {
                calls: calls.clone(),
                bytes: bytes.clone(),
            }),
            buf_tx,
            read_buf: [0; BUF_SIZE],
            read_range: 0..0,
            read_session: TxWriteSession::ANY,
            line_buf: Vec::new(),
            line_read: None,
            eof_ready: Arc::new(AtomicBool::new(false)),
        };

        assert!(reader.drain_source_into_line_buffer());
        assert_eq!(rx.occupied_len(), b"hello\n".len());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert_eq!(bytes.load(Ordering::Relaxed), 0);

        reader.echo.drain_available();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(bytes.load(Ordering::Relaxed), b"hello\r\n".len());
    }

    #[test]
    fn canonical_echo_can_be_flushed_before_input_is_returned() {
        let (buf_tx, rx) = ReadBuf::default().split();
        let calls = Arc::new(AtomicUsize::new(0));
        let bytes = Arc::new(AtomicUsize::new(0));
        let mut reader = InputReader {
            terminal: Arc::new(Terminal::default()),
            reader: MockReader::new(b"echo marker\n".to_vec()),
            echo: EchoQueue::new(OrderedEchoWriter {
                calls: calls.clone(),
                bytes: bytes.clone(),
            }),
            buf_tx,
            read_buf: [0; BUF_SIZE],
            read_range: 0..0,
            read_session: TxWriteSession::ANY,
            line_buf: Vec::new(),
            line_read: None,
            eof_ready: Arc::new(AtomicBool::new(false)),
        };

        assert!(reader.drain_source_into_line_buffer());
        assert_eq!(rx.occupied_len(), b"echo marker\n".len());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(bytes.load(Ordering::Relaxed), b"echo marker\r\n".len());
    }

    #[test]
    fn canonical_small_echo_respects_sync_limit() {
        let (buf_tx, rx) = ReadBuf::default().split();
        let calls = Arc::new(AtomicUsize::new(0));
        let bytes = Arc::new(AtomicUsize::new(0));
        let mut reader = InputReader {
            terminal: Arc::new(Terminal::default()),
            reader: MockReader::new(b"echo marker\n".to_vec()),
            echo: EchoQueue::new(LimitedEchoWriter {
                calls: calls.clone(),
                bytes: bytes.clone(),
                limit: 64,
            }),
            buf_tx,
            read_buf: [0; BUF_SIZE],
            read_range: 0..0,
            read_session: TxWriteSession::ANY,
            line_buf: Vec::new(),
            line_read: None,
            eof_ready: Arc::new(AtomicBool::new(false)),
        };

        assert!(reader.drain_source_into_line_buffer());
        assert_eq!(rx.occupied_len(), b"echo marker\n".len());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(bytes.load(Ordering::Relaxed), b"echo marker\r\n".len());
    }

    #[test]
    fn canonical_large_echo_exceeding_sync_limit_is_queued() {
        let (buf_tx, rx) = ReadBuf::default().split();
        let calls = Arc::new(AtomicUsize::new(0));
        let bytes = Arc::new(AtomicUsize::new(0));
        let mut input = vec![b'a'; 128];
        input.push(b'\n');
        let mut reader = InputReader {
            terminal: Arc::new(Terminal::default()),
            reader: MockReader::new(input),
            echo: EchoQueue::new(LimitedEchoWriter {
                calls: calls.clone(),
                bytes: bytes.clone(),
                limit: 64,
            }),
            buf_tx,
            read_buf: [0; BUF_SIZE],
            read_range: 0..0,
            read_session: TxWriteSession::ANY,
            line_buf: Vec::new(),
            line_read: None,
            eof_ready: Arc::new(AtomicBool::new(false)),
        };

        assert!(reader.drain_source_into_line_buffer());
        assert_eq!(rx.occupied_len(), 129);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert_eq!(bytes.load(Ordering::Relaxed), 0);

        reader.echo.drain_available();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(bytes.load(Ordering::Relaxed), 130);
    }

    #[test]
    fn canonical_input_progress_does_not_wait_for_echo_writer() {
        let (buf_tx, rx) = ReadBuf::default().split();
        let mut reader = InputReader {
            terminal: Arc::new(Terminal::default()),
            reader: MockReader::new(b"burst\n".to_vec()),
            echo: EchoQueue::new(PanicWriter),
            buf_tx,
            read_buf: [0; BUF_SIZE],
            read_range: 0..0,
            read_session: TxWriteSession::ANY,
            line_buf: Vec::new(),
            line_read: None,
            eof_ready: Arc::new(AtomicBool::new(false)),
        };

        assert!(reader.drain_source_into_line_buffer());
        assert_eq!(rx.occupied_len(), b"burst\n".len());
    }

    #[test]
    fn synchronous_echo_backpressure_queues_unsent_suffix() {
        // 1. Short write leaves "bc" queued; when backend room recovers before
        //    drain, a new small echo "X" must enqueue behind "bc" rather than
        //    overtaking it (final order must be "abcX", not "aXbc").
        let calls = Arc::new(AtomicUsize::new(0));
        let output = Arc::new(std::sync::Mutex::new(Vec::new()));
        let budget = Arc::new(AtomicUsize::new(1));
        let would_block = Arc::new(AtomicBool::new(false));
        let mut echo = EchoQueue::new(BackpressuredWriter {
            calls: calls.clone(),
            output: output.clone(),
            budget: budget.clone(),
            would_block: would_block.clone(),
        });

        echo.write_now(TxWriteSession::ANY, b"abc");
        assert_eq!(*output.lock().unwrap(), b"a");
        assert_eq!(echo.len(), 2);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        budget.store(16, Ordering::Release);
        echo.write_now(TxWriteSession::ANY, b"X");
        assert_eq!(*output.lock().unwrap(), b"a");
        assert_eq!(echo.len(), 3);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        assert!(echo.drain_available());
        assert_eq!(*output.lock().unwrap(), b"abcX");
        assert!(echo.is_empty());
        assert_eq!(calls.load(Ordering::Relaxed), 2);

        // 2. WouldBlock queues all of "abc"; when backend recovers before
        //    drain, a new small echo "X" must enqueue behind "abc".
        output.lock().unwrap().clear();
        calls.store(0, Ordering::Relaxed);
        budget.store(16, Ordering::Release);
        would_block.store(true, Ordering::Release);

        echo.write_now(TxWriteSession::ANY, b"abc");
        assert!(output.lock().unwrap().is_empty());
        assert_eq!(echo.len(), 3);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        would_block.store(false, Ordering::Release);
        echo.write_now(TxWriteSession::ANY, b"X");
        assert!(output.lock().unwrap().is_empty());
        assert_eq!(echo.len(), 4);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        assert!(echo.drain_available());
        assert_eq!(*output.lock().unwrap(), b"abcX");
        assert!(echo.is_empty());
        assert_eq!(calls.load(Ordering::Relaxed), 2);

        // 3. Once the queue is empty again, small echo resumes synchronous fast path.
        echo.write_now(TxWriteSession::ANY, b"Y");
        assert_eq!(*output.lock().unwrap(), b"abcXY");
        assert!(echo.is_empty());
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn passive_read_drains_source_before_reporting_peer_eof() {
        let payload = b"data before eof";
        let mut ldisc = LineDiscipline::new(
            Arc::new(Terminal::default()),
            TtyConfig {
                reader: MockReader::closed(payload.to_vec()),
                writer: MockWriter,
                process_mode: ProcessMode::Passive(Arc::new(Source::new())),
            },
        );

        assert_eq!(
            ldisc.input_events(true),
            axpoll::IoEvents::IN | axpoll::IoEvents::HUP
        );
        let mut buf = [0; 15];
        assert_eq!(ldisc.read(&mut buf).unwrap(), payload.len());
        assert_eq!(&buf, payload);
        assert_eq!(ldisc.input_events(true), axpoll::IoEvents::HUP);
        assert_eq!(ldisc.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn passive_read_preserves_input_across_partially_full_ring_buffer() {
        let payload: Vec<u8> = (0..(BUF_SIZE * 2 + 31))
            .map(|index| (index % 251) as u8)
            .collect();
        let mut ldisc = LineDiscipline::new(
            Arc::new(Terminal::default()),
            TtyConfig {
                reader: MockReader::closed(payload.clone()),
                writer: MockWriter,
                process_mode: ProcessMode::Passive(Arc::new(Source::new())),
            },
        );
        let mut received = Vec::new();
        let mut chunk = [0; 17];

        loop {
            match ldisc.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => received.extend_from_slice(&chunk[..read]),
                Err(error) => panic!("passive reader returned {error:?}"),
            }
        }

        assert_eq!(received, payload);
    }

    fn noncanonical_termios() -> super::Termios2 {
        let term = super::Termios2::default().with_canonical(false);
        assert!(!term.canonical());
        term
    }

    struct ChunkedReader {
        chunks: alloc::collections::VecDeque<Vec<u8>>,
    }

    impl ChunkedReader {
        fn new(chunks: &[&[u8]]) -> Self {
            Self {
                chunks: chunks.iter().map(|c| c.to_vec()).collect(),
            }
        }

        fn push(&mut self, chunk: &[u8]) {
            self.chunks.push_back(chunk.to_vec());
        }
    }

    impl TtyRead for ChunkedReader {
        fn read(&mut self, buf: &mut [u8]) -> usize {
            let Some(mut front) = self.chunks.pop_front() else {
                return 0;
            };
            let n = front.len().min(buf.len());
            buf[..n].copy_from_slice(&front[..n]);
            if n < front.len() {
                self.chunks.push_front(front.split_off(n));
            }
            n
        }

        fn discard_input(&mut self) -> StarryResult<()> {
            self.chunks.clear();
            Ok(())
        }
    }

    #[test]
    fn leaving_canonical_mode_flushes_partial_line_in_fifo_order() {
        let terminal = Arc::new(Terminal::default());
        let (buf_tx, mut rx) = ReadBuf::default().split();
        let mut reader = InputReader {
            terminal: terminal.clone(),
            reader: ChunkedReader::new(&[b"echo \"SQLITE"]),
            echo: EchoQueue::new(MockWriter),
            buf_tx,
            read_buf: [0; BUF_SIZE],
            read_range: 0..0,
            read_session: TxWriteSession::ANY,
            line_buf: Vec::new(),
            line_read: None,
            eof_ready: Arc::new(AtomicBool::new(false)),
        };

        // Arrives in canonical mode with no newline: stays buffered in line_buf.
        assert!(reader.drain_source_into_line_buffer());
        assert_eq!(rx.occupied_len(), 0);

        // Switch to non-canonical mode and supply the rest of the line.
        *terminal.termios.lock_irqsave() = Arc::new(noncanonical_termios());
        reader.reader.push(b"_OK\"\n");
        assert!(reader.drain_source_into_line_buffer());

        let mut out = vec![0u8; 64];
        let n = ringbuf::traits::Consumer::pop_slice(&mut rx, &mut out);
        assert_eq!(&out[..n], b"echo \"SQLITE_OK\"\n");

        // Switch back to canonical mode: line_buf must be empty (no stale prefix).
        *terminal.termios.lock_irqsave() = Arc::new(super::Termios2::default());
        reader.reader.push(b"next\n");
        assert!(reader.drain_source_into_line_buffer());
        let n = ringbuf::traits::Consumer::pop_slice(&mut rx, &mut out);
        assert_eq!(&out[..n], b"next\n");
    }

    #[test]
    fn leaving_canonical_mode_flushes_without_new_input_and_respects_backpressure() {
        let terminal = Arc::new(Terminal::default());
        let (buf_tx, mut rx) = ReadBuf::default().split();
        let mut reader = InputReader {
            terminal: terminal.clone(),
            reader: ChunkedReader::new(&[b"prefix-data"]),
            echo: EchoQueue::new(MockWriter),
            buf_tx,
            read_buf: [0; BUF_SIZE],
            read_range: 0..0,
            read_session: TxWriteSession::ANY,
            line_buf: Vec::new(),
            line_read: None,
            eof_ready: Arc::new(AtomicBool::new(false)),
        };

        // Pre-fill buf_tx so only 4 bytes of room remain.
        let filler = vec![b'x'; BUF_SIZE - 4];
        assert_eq!(
            ringbuf::traits::Producer::push_slice(&mut reader.buf_tx, &filler),
            BUF_SIZE - 4
        );

        // Read prefix into line_buf under canonical mode.
        assert!(reader.drain_source_into_line_buffer());
        assert_eq!(rx.occupied_len(), BUF_SIZE - 4);

        // Switch to non-canonical mode with NO new bytes from the reader.
        *terminal.termios.lock_irqsave() = Arc::new(noncanonical_termios());
        assert!(reader.drain_source_into_line_buffer());
        assert_eq!(rx.occupied_len(), BUF_SIZE);

        // Drain the filler and first 4 bytes of the prefix.
        let mut scratch = vec![0u8; BUF_SIZE];
        assert_eq!(
            ringbuf::traits::Consumer::pop_slice(&mut rx, &mut scratch),
            BUF_SIZE
        );
        assert_eq!(&scratch[BUF_SIZE - 4..], b"pref");

        // Even if canonical mode is re-enabled before the remainder drains,
        // the already-committed line_read offset finishes in FIFO order.
        *terminal.termios.lock_irqsave() = Arc::new(super::Termios2::default());
        assert!(reader.drain_source_into_line_buffer());
        let n = ringbuf::traits::Consumer::pop_slice(&mut rx, &mut scratch);
        assert_eq!(&scratch[..n], b"ix-data");
    }


    #[test]
    fn termios_changes_request_input_notification_for_partial_lines_and_zero_vmin() {
        let terminal = Arc::new(Terminal::default());
        let (buf_tx, buf_rx) = ReadBuf::default().split();
        let eof_ready = Arc::new(AtomicBool::new(false));
        let input_ready = Arc::new(Source::new());
        let worker_source = Arc::new(Source::new());
        let mut reader = InputReader {
            terminal: terminal.clone(),
            reader: ChunkedReader::new(&[b"pending-prefix"]),
            echo: EchoQueue::new(MockWriter),
            buf_tx,
            read_buf: [0; BUF_SIZE],
            read_range: 0..0,
            read_session: TxWriteSession::ANY,
            line_buf: Vec::new(),
            line_read: None,
            eof_ready: eof_ready.clone(),
        };
        // Construct a dummy placeholder for the InterruptDriven variant so
        // host unit tests (which have no ax-task runtime) can exercise
        // `sync_termios_update_locked` directly without locking `ax_sync::Mutex`.
        let (dummy_tx, _) = ReadBuf::default().split();
        let placeholder = Arc::new(crate::sync::Mutex::new(InputReader {
            terminal: terminal.clone(),
            reader: ChunkedReader::new(&[]),
            echo: EchoQueue::new(MockWriter),
            buf_tx: dummy_tx,
            read_buf: [0; BUF_SIZE],
            read_range: 0..0,
            read_session: TxWriteSession::ANY,
            line_buf: Vec::new(),
            line_read: None,
            eof_ready: eof_ready.clone(),
        }));
        let mut ldisc = LineDiscipline {
            terminal: terminal.clone(),
            buf_rx,
            input_ready,
            worker_source,
            input_ended: Arc::new(AtomicBool::new(false)),
            eof_ready,
            processor: super::Processor::InterruptDriven(placeholder),
        };

        // Ingest unterminated prefix while canonical: nothing readable yet.
        assert!(reader.drain_source_into_line_buffer());
        assert!(!ldisc.poll_read());

        // The caller publishes the returned source after dropping the locks.
        *terminal.termios.lock_irqsave() = Arc::new(noncanonical_termios().with_vmin_vtime(1, 0));
        let ready = ldisc.sync_termios_update_locked(&mut reader).unwrap();
        assert!(Arc::ptr_eq(&ready, &ldisc.rx_poll_source()));
        let mut out = [0u8; 32];
        let n = ldisc.read(&mut out).unwrap();
        assert_eq!(&out[..n], b"pending-prefix");

        // With no data, only a zero VMIN/VTIME makes the read complete.
        assert!(ldisc.sync_termios_update_locked(&mut reader).is_none());
        *terminal.termios.lock_irqsave() = Arc::new(noncanonical_termios().with_vmin_vtime(0, 0));
        let ready = ldisc.sync_termios_update_locked(&mut reader).unwrap();
        assert!(Arc::ptr_eq(&ready, &ldisc.rx_poll_source()));
        assert_eq!(ldisc.read(&mut out).unwrap(), 0);

        let mut passive_ldisc = LineDiscipline::new(
            Arc::new(Terminal::default()),
            TtyConfig {
                reader: MockReader::new(b"abc".to_vec()),
                writer: MockWriter,
                process_mode: ProcessMode::Passive(Arc::new(Source::new())),
            },
        );
        assert!(passive_ldisc.on_termios_updated().is_none());
    }

    #[test]
    fn translate_output_prefix_preserves_crlf_atomicity_and_counts_input() {
        let onlcr = Termios2::default();
        assert_eq!(super::output_newline_bytes(&onlcr), 2);

        // 1 byte free: ordinary char fits, newline does not split.
        let mut out = Vec::new();
        assert_eq!(
            super::translate_output_prefix(Some(&onlcr), b"\n", 1, |c| out.extend_from_slice(c)),
            0
        );
        assert!(out.is_empty());

        assert_eq!(
            super::translate_output_prefix(Some(&onlcr), b"a\n", 2, |c| out.extend_from_slice(c)),
            1
        );
        assert_eq!(out, b"a");

        out.clear();
        assert_eq!(
            super::translate_output_prefix(Some(&onlcr), b"a\nb", 3, |c| out.extend_from_slice(c)),
            2
        );
        assert_eq!(out, b"a\r\n");

        // Disabled ONLCR passes through 1:1.
        let raw: Termios2 = bytemuck::Zeroable::zeroed();
        assert_eq!(super::output_newline_bytes(&raw), 1);
        out.clear();
        assert_eq!(
            super::translate_output_prefix(Some(&raw), b"a\nb", 2, |c| out.extend_from_slice(c)),
            2
        );
        assert_eq!(out, b"a\n");
    }

    struct TrackingReader {
        data: Vec<u8>,
        pos: Arc<AtomicUsize>,
        calls: Arc<AtomicUsize>,
    }

    impl TrackingReader {
        fn new(data: Vec<u8>, pos: Arc<AtomicUsize>, calls: Arc<AtomicUsize>) -> Self {
            Self { data, pos, calls }
        }
    }

    impl TtyRead for TrackingReader {
        fn read(&mut self, buf: &mut [u8]) -> usize {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let cur = self.pos.load(Ordering::Acquire);
            let remaining = &self.data[cur..];
            let n = remaining.len().min(buf.len());
            buf[..n].copy_from_slice(&remaining[..n]);
            self.pos.store(cur + n, Ordering::Release);
            n
        }

        fn discard_input(&mut self) -> StarryResult<()> {
            self.pos.store(self.data.len(), Ordering::Release);
            Ok(())
        }
    }

    #[test]
    fn passive_read_refills_underlying_reader_after_consuming_from_full_buffer() {
        let payload: Vec<u8> = (0..(BUF_SIZE + 64)).map(|i| (i % 251) as u8).collect();
        let pos = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut ldisc = LineDiscipline::new(
            Arc::new(Terminal::default()),
            TtyConfig {
                reader: TrackingReader::new(payload.clone(), pos.clone(), calls.clone()),
                writer: MockWriter,
                process_mode: ProcessMode::Passive(Arc::new(Source::new())),
            },
        );

        // Pre-fill upper buf_rx completely; 64 bytes remain in lower reader.
        assert!(ldisc.input_events(true).contains(axpoll::IoEvents::IN));
        assert_eq!(pos.load(Ordering::Acquire), BUF_SIZE);

        // A single 16-byte read must return 16 bytes and immediately refill 16
        // bytes from the underlying reader without waiting for another read/poll.
        let mut first = [0u8; 16];
        assert_eq!(ldisc.read(&mut first).unwrap(), 16);
        assert_eq!(&first, &payload[..16]);
        assert_eq!(pos.load(Ordering::Acquire), BUF_SIZE + 16);

        let mut received = first.to_vec();
        let mut chunk = [0u8; 64];
        while received.len() < payload.len() {
            let n = ldisc.read(&mut chunk).unwrap();
            assert!(n > 0);
            received.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(received, payload);
        assert_eq!(pos.load(Ordering::Acquire), payload.len());
    }

    #[test]
    fn passive_read_packet_header_only_skips_refill_and_data_read_has_single_header() {
        let payload: Vec<u8> = (0..(BUF_SIZE + 64))
            .map(|i| ((i + 7) % 251) as u8)
            .collect();
        let pos = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut ldisc = LineDiscipline::new(
            Arc::new(Terminal::default()),
            TtyConfig {
                reader: TrackingReader::new(payload.clone(), pos.clone(), calls.clone()),
                writer: MockWriter,
                process_mode: ProcessMode::Passive(Arc::new(Source::new())),
            },
        );

        assert!(ldisc.input_events(true).contains(axpoll::IoEvents::IN));
        assert_eq!(pos.load(Ordering::Acquire), BUF_SIZE);
        let calls_before_hdr = calls.load(Ordering::Relaxed);

        // 1-byte TIOCPKT read returns only the header with 0 payload consumed
        // and must NOT trigger a post-pop refill against the lower reader.
        let mut hdr_only = [0xffu8; 1];
        assert_eq!(ldisc.read_packet(&mut hdr_only).unwrap(), 1);
        assert_eq!(hdr_only[0], linux_raw_sys::general::TIOCPKT_DATA as u8);
        assert_eq!(pos.load(Ordering::Acquire), BUF_SIZE);
        assert_eq!(calls.load(Ordering::Relaxed), calls_before_hdr);

        // Data-frame read returns one TIOCPKT_DATA header + 16 payload bytes
        // and immediately refills 16 bytes from the lower reader.
        let mut frame = [0xffu8; 17];
        assert_eq!(ldisc.read_packet(&mut frame).unwrap(), 17);
        assert_eq!(frame[0], linux_raw_sys::general::TIOCPKT_DATA as u8);
        assert_eq!(&frame[1..], &payload[..16]);
        assert_eq!(pos.load(Ordering::Acquire), BUF_SIZE + 16);

        let mut received = frame[1..].to_vec();
        let mut big_frame = [0u8; 65];
        while received.len() < payload.len() {
            let n = ldisc.read_packet(&mut big_frame).unwrap();
            assert!(n >= 2);
            assert_eq!(big_frame[0], linux_raw_sys::general::TIOCPKT_DATA as u8);
            received.extend_from_slice(&big_frame[1..n]);
        }
        assert_eq!(received, payload);
    }
}
