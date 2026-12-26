use alloc::{
    boxed::Box,
    collections::VecDeque,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    ops::Range,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::Poll,
};

use axpoll::{IoEvents, Source};
use linux_raw_sys::general::{
    ECHOCTL, ECHOE, ECHOK, ECHOKE, ICRNL, IGNCR, INLCR, ISIG, IXON, ONLCR, OPOST, VEOF, VERASE,
    VKILL, VLNEXT, VMIN, VREPRINT, VSTART, VSTOP, VTIME, VWERASE,
};
use ringbuf::{
    CachingCons, CachingProd,
    traits::{Consumer, Observer, Producer, Split},
};

use super::{Terminal, packet::PacketModeControl, termios::Termios2};
use crate::{
    StarryError, StarryResult,
    signal::SignalInfo,
    sync::{Mutex, RawSpinLock},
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

    fn write(&self, buf: &[u8]);

    fn try_write(&self, buf: &[u8]) -> usize {
        self.write(buf);
        buf.len()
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

pub fn write_output_bytes<W: TtyWrite + ?Sized>(writer: &W, term: &Termios2, buf: &[u8]) {
    if !term.has_oflag(OPOST) || !term.has_oflag(ONLCR) {
        writer.write(buf);
        return;
    }

    // Collect output with \n -> \r\n translation into a single buffer so the
    // underlying writer sees exactly one call per write_output_bytes() instead
    // of one call per newline.  A TUI frame typically contains many cursor-
    // movement newlines; the per-newline approach forced the UART driver to
    // acquire/release its lock dozens of times for a single frame and made
    // terminal emulators render the frame line-by-line (visible flicker).
    let extra = buf.iter().filter(|&&b| b == b'\n').count();
    if extra == 0 {
        writer.write(buf);
        return;
    }
    let mut out = alloc::vec::Vec::with_capacity(buf.len() + extra);
    for &byte in buf {
        if byte == b'\n' {
            out.push(b'\r');
        }
        out.push(byte);
    }
    writer.write(&out);
}

struct InputReader<R, W> {
    terminal: Arc<Terminal>,

    reader: R,
    echo: Arc<EchoQueue<W>>,

    buf_tx: CachingProd<ReadBuf>,
    read_buf: [u8; BUF_SIZE],
    read_range: Range<usize>,

    line_buf: Vec<u8>,
    line_read: Option<usize>,
    eof_ready: Arc<AtomicBool>,
}
impl<R: TtyRead, W: TtyWrite> InputReader<R, W> {
    fn discard_input(&mut self) -> StarryResult<()> {
        self.reader.discard_input()?;
        self.read_range = 0..0;
        self.line_buf.clear();
        self.line_read = None;
        Ok(())
    }

    pub fn drain_source_into_line_buffer(&mut self) -> bool {
        let mut progressed = false;
        if self.read_range.is_empty() {
            let read = self.reader.read(&mut self.read_buf);
            self.read_range = 0..read;
            progressed |= read > 0;
        }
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
            } else if ch == b'\n' && term.has_iflag(INLCR) {
                ch = b'\r';
            }

            // Linux n_tty_receive_char_special() consumes IXON flow-control
            // characters (VSTART/VSTOP) before echo or buffering in both
            // canonical and non-canonical modes.
            if term.has_iflag(IXON)
                && (term.matches_special(VSTART, ch) || term.matches_special(VSTOP, ch))
            {
                continue;
            }

            let signaled = self.check_send_signal(&term, ch);
            let canonical = term.canonical();
            let eof = !signaled && canonical && term.matches_special(VEOF, ch);
            let kill = !signaled && canonical && term.matches_special(VKILL, ch);
            let erase = !signaled && canonical && term.matches_special(VERASE, ch);
            // Linux n_tty_set_termios() marks WERASE/LNEXT (and REPRINT when
            // ECHO is set) as special canonical characters under IEXTEN.
            // Consume them instead of delivering them as ordinary payload bytes.
            let unhandled_iexten = !signaled
                && canonical
                && term.contains_iexten()
                && (term.matches_special(VWERASE, ch)
                    || term.matches_special(VLNEXT, ch)
                    || (term.echo() && term.matches_special(VREPRINT, ch)));
            // Match Linux n_tty.c::eraser(): KILL and ERASE produce no echo
            // when the current canonical line is already empty.
            let suppress_echo =
                eof || unhandled_iexten || ((kill || erase) && self.line_buf.is_empty());
            if term.echo() && !suppress_echo {
                if kill && term.has_lflag(ECHOK) && term.has_lflag(ECHOKE) && term.has_lflag(ECHOE)
                {
                    Self::append_visual_erase_line(&term, &self.line_buf, &mut echo);
                } else {
                    Self::append_echo_char(&term, ch, &mut echo);
                    if kill && term.has_lflag(ECHOK) {
                        Self::append_echo_char(&term, b'\n', &mut echo);
                    }
                }
            }
            if signaled {
                self.line_buf.clear();
                self.line_read = None;
                continue;
            }
            if !canonical {
                self.buf_tx.try_push(ch).unwrap();
                sent += 1;
                continue;
            }

            // Canonical mode
            if kill {
                self.line_buf.clear();
                continue;
            }
            if erase {
                self.line_buf.pop();
                continue;
            }
            if unhandled_iexten {
                continue;
            }

            if eof {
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

            self.line_buf.push(ch);
        }

        if !echo.is_empty() {
            if echo.len() <= self.echo.max_sync_bytes() {
                self.echo.write_now(&echo);
            } else {
                self.echo.enqueue(&echo);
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

    fn append_visual_erase_line(term: &Termios2, line_buf: &[u8], out: &mut Vec<u8>) {
        for &byte in line_buf.iter().rev() {
            let cols = if byte.is_ascii_control() && byte != b'\t' && byte != b'\n' {
                if term.has_lflag(ECHOCTL) { 2 } else { 0 }
            } else if byte == b' ' || byte.is_ascii_graphic() || !byte.is_ascii() {
                1
            } else {
                0
            };
            for _ in 0..cols {
                out.extend_from_slice(b"\x08 \x08");
            }
        }
    }

    fn append_echo_char(term: &Termios2, ch: u8, out: &mut Vec<u8>) {
        match ch {
            b'\n' if term.has_oflag(OPOST) && term.has_oflag(ONLCR) => {
                out.extend_from_slice(b"\r\n");
            }
            b'\n' => out.push(b'\n'),
            b'\t' => out.push(b'\t'),
            ch if term.canonical() && term.matches_special(VERASE, ch) => {
                out.extend_from_slice(b"\x08 \x08");
            }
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

struct EchoQueue<W> {
    writer: W,
    queue: RawSpinLock<VecDeque<u8>>,
    dropped: AtomicUsize,
}

impl<W: TtyWrite> EchoQueue<W> {
    fn new(writer: W) -> Arc<Self> {
        Arc::new(Self {
            writer,
            queue: RawSpinLock::new(VecDeque::new()),
            dropped: AtomicUsize::new(0),
        })
    }

    fn enqueue(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }

        let queued = {
            let mut queue = self.queue.lock_irqsave();
            let space = ECHO_QUEUE_CAP.saturating_sub(queue.len());
            let queued = bytes.len().min(space);
            queue.extend(bytes[..queued].iter().copied());
            queued
        };

        if queued < bytes.len() {
            self.dropped
                .fetch_add(bytes.len() - queued, Ordering::AcqRel);
        }
    }

    fn max_sync_bytes(&self) -> usize {
        self.writer.max_sync_echo_bytes()
    }

    fn write_now(&self, bytes: &[u8]) {
        let written = self.writer.try_write(bytes);
        if written < bytes.len() {
            self.enqueue(&bytes[written..]);
        }
    }

    fn discard_pending(&self) {
        self.queue.lock_irqsave().clear();
        self.dropped.store(0, Ordering::Release);
    }

    fn drain_available(&self) -> bool {
        let mut progressed = false;
        loop {
            let chunk = {
                let queue = self.queue.lock_irqsave();
                if queue.is_empty() {
                    break;
                }
                let len = queue.len().min(ECHO_WRITE_CHUNK);
                let mut chunk = Vec::with_capacity(len);
                for byte in queue.iter().take(len) {
                    chunk.push(*byte);
                }
                chunk
            };
            let written = self.writer.try_write(&chunk);
            if written == 0 {
                break;
            }
            {
                let mut queue = self.queue.lock_irqsave();
                for _ in 0..written {
                    if queue.pop_front().is_none() {
                        break;
                    }
                }
            }
            progressed = true;
        }

        let dropped = self.dropped.swap(0, Ordering::AcqRel);
        if dropped > 0 {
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

impl<R: TtyRead, W: TtyWrite> LineDiscipline<R, W> {
    pub fn new(terminal: Arc<Terminal>, config: TtyConfig<R, W>) -> Self {
        let (buf_tx, buf_rx) = ReadBuf::default().split();

        let eof_ready = Arc::new(AtomicBool::new(false));
        let input_ready = Arc::new(Source::new());
        let worker_source = Arc::new(Source::new());
        let input_ended = Arc::new(AtomicBool::new(false));
        let echo = EchoQueue::new(config.writer);
        let reader = InputReader {
            terminal: terminal.clone(),

            reader: config.reader,
            echo: echo.clone(),

            buf_tx,
            read_buf: [0; BUF_SIZE],
            read_range: 0..0,

            line_buf: Vec::new(),
            line_read: None,
            eof_ready: eof_ready.clone(),
        };

        let processor = match config.process_mode {
            ProcessMode::InterruptDriven { input, output } => {
                let reader = Arc::new(Mutex::new(reader));
                Self::spawn_interrupt_driven_reader(
                    Arc::downgrade(&reader),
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
                        || Self::pump_input(&reader, &input_ready, &input_ended),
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
        input_ready: &Source,
        input_ended: &AtomicBool,
    ) -> Poll<()> {
        if input_ended.load(Ordering::Acquire) {
            return Poll::Ready(());
        }
        let Some(reader) = reader.upgrade() else {
            return Poll::Ready(());
        };
        let (echo, progressed, closed) = {
            let mut reader = reader.lock();
            // Only the slave has a PTY worker. Its master cannot reopen.
            // Sample closure before draining so a racing final write is seen.
            let closed = reader.reader.closed();
            let progressed = Self::drive_input_locked(&mut reader);
            (reader.echo.clone(), progressed, closed)
        };
        if input_ended.load(Ordering::Acquire) {
            return Poll::Ready(());
        }
        echo.writer.publish_pending();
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

    pub fn discard_output(&self, writer: &W) -> StarryResult<()> {
        if let Processor::InterruptDriven(reader) = &self.processor {
            // Synchronize with the input worker so echo generated before this
            // flush is either pending here or already queued in the backend.
            reader.lock().echo.discard_pending();
        }
        writer.discard_output()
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
                return Ok(prefix_len + self.buf_rx.pop_slice(&mut buf[prefix_len..]));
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

#[cfg(all(test, not(axtest)))]
mod tests {
    use alloc::{sync::Arc, vec, vec::Vec};
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use axpoll::Source;
    use ringbuf::traits::{Observer, Split};

    use super::{
        BUF_SIZE, EchoQueue, InputReader, LineDiscipline, ProcessMode, ReadBuf, TtyConfig, TtyRead,
        TtyWrite,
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

    struct MockWriter;
    impl TtyWrite for MockWriter {
        fn write(&self, _buf: &[u8]) {}
    }

    struct CountingWriter {
        calls: Arc<AtomicUsize>,
        bytes: Arc<AtomicUsize>,
    }

    impl TtyWrite for CountingWriter {
        fn write(&self, buf: &[u8]) {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.bytes.fetch_add(buf.len(), Ordering::Relaxed);
        }

        fn try_write(&self, buf: &[u8]) -> usize {
            self.write(buf);
            buf.len()
        }
    }

    struct OrderedEchoWriter {
        calls: Arc<AtomicUsize>,
        bytes: Arc<AtomicUsize>,
    }

    impl TtyWrite for OrderedEchoWriter {
        fn write(&self, buf: &[u8]) {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.bytes.fetch_add(buf.len(), Ordering::Relaxed);
        }

        fn try_write(&self, buf: &[u8]) -> usize {
            self.write(buf);
            buf.len()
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
        fn write(&self, buf: &[u8]) {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.bytes.fetch_add(buf.len(), Ordering::Relaxed);
        }

        fn try_write(&self, buf: &[u8]) -> usize {
            self.write(buf);
            buf.len()
        }

        fn max_sync_echo_bytes(&self) -> usize {
            self.limit
        }
    }

    struct BackpressuredWriter {
        calls: Arc<AtomicUsize>,
        bytes: Arc<AtomicUsize>,
        budget: Arc<AtomicUsize>,
    }

    impl TtyWrite for BackpressuredWriter {
        fn write(&self, _buf: &[u8]) {
            panic!("echo flushing must use non-blocking try_write");
        }

        fn try_write(&self, buf: &[u8]) -> usize {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let budget = self.budget.load(Ordering::Acquire);
            let written = buf.len().min(budget);
            self.budget.fetch_sub(written, Ordering::AcqRel);
            self.bytes.fetch_add(written, Ordering::Relaxed);
            written
        }

        fn flush_echo_before_input(&self) -> bool {
            true
        }
    }

    struct PanicWriter;
    impl TtyWrite for PanicWriter {
        fn write(&self, _buf: &[u8]) {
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
            line_buf: Vec::new(),
            line_read: None,
            eof_ready: Arc::new(AtomicBool::new(false)),
        };

        assert!(reader.drain_source_into_line_buffer());
        assert_eq!(rx.occupied_len(), b"burst\n".len());
    }

    #[test]
    fn synchronous_echo_backpressure_queues_unsent_suffix() {
        let calls = Arc::new(AtomicUsize::new(0));
        let bytes = Arc::new(AtomicUsize::new(0));
        let budget = Arc::new(AtomicUsize::new(2));
        let echo = EchoQueue::new(BackpressuredWriter {
            calls: calls.clone(),
            bytes: bytes.clone(),
            budget: budget.clone(),
        });

        echo.write_now(b"abcdef");

        assert_eq!(bytes.load(Ordering::Relaxed), 2);
        assert_eq!(echo.queue.lock_irqsave().len(), 4);

        budget.store(4, Ordering::Release);
        assert!(echo.drain_available());
        assert_eq!(bytes.load(Ordering::Relaxed), 6);
        assert!(echo.queue.lock_irqsave().is_empty());
        assert!(calls.load(Ordering::Relaxed) >= 2);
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

    struct RecordingWriter {
        written: Arc<crate::sync::RawSpinLock<Vec<u8>>>,
    }

    impl TtyWrite for RecordingWriter {
        fn write(&self, buf: &[u8]) {
            self.written.lock_irqsave().extend_from_slice(buf);
        }

        fn try_write(&self, buf: &[u8]) -> usize {
            self.write(buf);
            buf.len()
        }
    }

    fn drain_with_termios(term: super::Termios2, input: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let terminal = Arc::new(Terminal::default());
        *terminal.termios.lock_irqsave() = Arc::new(term);
        let written = Arc::new(crate::sync::RawSpinLock::new(Vec::new()));
        let (buf_tx, mut rx) = ReadBuf::default().split();
        let mut reader = InputReader {
            terminal,
            reader: MockReader::new(input.to_vec()),
            echo: EchoQueue::new(RecordingWriter {
                written: written.clone(),
            }),
            buf_tx,
            read_buf: [0; BUF_SIZE],
            read_range: 0..0,
            line_buf: Vec::new(),
            line_read: None,
            eof_ready: Arc::new(AtomicBool::new(false)),
        };

        while reader.drain_source_into_line_buffer() {}
        reader.echo.drain_available();

        let mut out = vec![0u8; rx.occupied_len()];
        let n = ringbuf::traits::Consumer::pop_slice(&mut rx, &mut out);
        out.truncate(n);
        let echoed = written.lock_irqsave().clone();
        (out, echoed)
    }

    #[test]
    fn inlcr_icrnl_and_igncr_input_translation() {
        use linux_raw_sys::general::{ICANON, ICRNL, IGNCR, INLCR};

        let noncanon_inlcr = super::Termios2::default().with_iflag(INLCR).with_lflag(0);
        let (out, _) = drain_with_termios(noncanon_inlcr, b"a\nb\rc");
        assert_eq!(out, b"a\rb\rc");

        let noncanon_both = super::Termios2::default()
            .with_iflag(INLCR | ICRNL)
            .with_lflag(0);
        let (out, _) = drain_with_termios(noncanon_both, b"\r\n");
        assert_eq!(out, b"\n\r");

        let noncanon_igncr = super::Termios2::default()
            .with_iflag(INLCR | IGNCR)
            .with_lflag(0);
        let (out, _) = drain_with_termios(noncanon_igncr, b"\r\n");
        assert_eq!(out, b"\r");

        // In canonical mode with INLCR|ICRNL, '\n' becomes '\r' and stays in the
        // line buffer until '\r' is translated to '\n' and terminates the line.
        let canon_both = super::Termios2::default()
            .with_iflag(INLCR | ICRNL)
            .with_lflag(ICANON);
        let (out, _) = drain_with_termios(canon_both, b"a\nb\r");
        assert_eq!(out, b"a\rb\n");
    }

    #[test]
    fn canonical_vkill_clears_line_without_echok_and_echoes_newline_with_echok() {
        use linux_raw_sys::general::{ECHO, ECHOCTL, ECHOE, ECHOK, ECHOKE, ICANON};

        // VKILL must clear the canonical line even when ECHO and ECHOK are cleared.
        let silent_kill = super::Termios2::default().with_lflag(ICANON);
        let (out, echoed) = drain_with_termios(silent_kill, b"abc\x15xyz\n");
        assert_eq!(out, b"xyz\n");
        assert!(echoed.is_empty());

        // With ECHO|ECHOCTL and without ECHOK, VKILL echoes ^U with no newline.
        let echo_no_echok = super::Termios2::default().with_lflag(ICANON | ECHO | ECHOCTL);
        let (out, echoed) = drain_with_termios(echo_no_echok, b"ab\x15z\n");
        assert_eq!(out, b"z\n");
        assert_eq!(echoed, b"ab^Uz\r\n");

        // ECHOE|ECHOKE without ECHOK also echoes ^U with no newline.
        let echo_no_echok_ke =
            super::Termios2::default().with_lflag(ICANON | ECHO | ECHOE | ECHOKE | ECHOCTL);
        let (out, echoed) = drain_with_termios(echo_no_echok_ke, b"ab\x15z\n");
        assert_eq!(out, b"z\n");
        assert_eq!(echoed, b"ab^Uz\r\n");

        // With ECHOK set and without ECHOE|ECHOKE, VKILL appends CRLF after ^U.
        let echo_with_echok =
            super::Termios2::default().with_lflag(ICANON | ECHO | ECHOCTL | ECHOK);
        let (out, echoed) = drain_with_termios(echo_with_echok, b"ab\x15z\n");
        assert_eq!(out, b"z\n");
        assert_eq!(echoed, b"ab^U\r\nz\r\n");

        // Default Termios2 has ECHO|ECHOE|ECHOK|ECHOKE|ECHOCTL: Linux erases the
        // line visually without echoing ^U or a trailing newline.
        let default_term = super::Termios2::default();
        let (out, echoed) = drain_with_termios(default_term, b"ab\x15z\n");
        assert_eq!(out, b"z\n");
        assert_eq!(echoed, b"ab\x08 \x08\x08 \x08z\r\n");

        let (out, echoed) = drain_with_termios(default_term, b"a\x01\x15z\n");
        assert_eq!(out, b"z\n");
        assert_eq!(echoed, b"a^A\x08 \x08\x08 \x08\x08 \x08z\r\n");

        let (out, echoed) = drain_with_termios(default_term, b"\x15z\n");
        assert_eq!(out, b"z\n");
        assert_eq!(echoed, b"z\r\n");

        // On an empty canonical line, neither VKILL nor VERASE produces any echo.
        let (out, echoed) = drain_with_termios(echo_with_echok, b"\x15\x7fz\n");
        assert_eq!(out, b"z\n");
        assert_eq!(echoed, b"z\r\n");

        // A second VKILL or VERASE after the line becomes empty also stays silent.
        let (out, echoed) = drain_with_termios(echo_with_echok, b"ab\x15\x15z\n");
        assert_eq!(out, b"z\n");
        assert_eq!(echoed, b"ab^U\r\nz\r\n");

        let (out, echoed) = drain_with_termios(echo_with_echok, b"a\x7f\x7fz\n");
        assert_eq!(out, b"z\n");
        assert_eq!(echoed, b"a\x08 \x08z\r\n");
    }

    #[test]
    fn ixon_and_iexten_special_chars_are_not_delivered_as_data() {
        use linux_raw_sys::general::{ICANON, IXON, VSTART, VSTOP, VWERASE};

        // Default termios enables IXON and IEXTEN: VSTOP/VSTART/VWERASE/VLNEXT/VREPRINT
        // must be consumed rather than leaked into the canonical read buffer.
        let default_term = super::Termios2::default();
        let (out, echoed) = drain_with_termios(default_term, b"\x13\x11\x17\x12a\x13\x11\x16b\n");
        assert_eq!(out, b"ab\n");
        assert_eq!(echoed, b"ab\r\n");

        // Non-canonical mode with IXON also consumes VSTOP/VSTART.
        let noncanon_ixon = super::Termios2::default().with_iflag(IXON).with_lflag(0);
        let (out, _) = drain_with_termios(noncanon_ixon, b"a\x13\x11b");
        assert_eq!(out, b"ab");

        // Disabling IXON and IEXTEN delivers those control bytes as ordinary data.
        let raw_ctrl = super::Termios2::default().with_iflag(0).with_lflag(ICANON);
        let (out, _) = drain_with_termios(raw_ctrl, b"a\x13\x11\x17\x16\x12b\n");
        assert_eq!(out, b"a\x13\x11\x17\x16\x12b\n");

        // Disabling VSTOP/VSTART/VWERASE with _POSIX_VDISABLE (0) preserves NUL.
        let disabled_ixon_iexten = super::Termios2::default()
            .with_cc(VSTOP, 0)
            .with_cc(VSTART, 0)
            .with_cc(VWERASE, 0);
        let (out, _) = drain_with_termios(disabled_ixon_iexten, b"a\0b\n");
        assert_eq!(out, b"a\0b\n");
    }

    #[test]
    fn posix_vdisable_zero_never_matches_nul_bytes() {
        use linux_raw_sys::general::{
            ECHO, ECHOCTL, ICANON, IEXTEN, ISIG, VEOF, VEOL, VEOL2, VERASE, VINTR, VKILL, VQUIT,
            VSUSP,
        };

        let term = super::Termios2::default()
            .with_lflag(ICANON | IEXTEN | ISIG)
            .with_cc(VEOL, 0)
            .with_cc(VEOL2, 0)
            .with_cc(VEOF, 0)
            .with_cc(VKILL, 0)
            .with_cc(VERASE, 0)
            .with_cc(VINTR, 0)
            .with_cc(VQUIT, 0)
            .with_cc(VSUSP, 0);

        assert!(!term.is_eol(0));
        assert_eq!(term.signo_for(0), None);
        assert!(!term.matches_special(VKILL, 0));
        assert!(!term.matches_special(VERASE, 0));
        assert!(!term.matches_special(VEOF, 0));

        // Partial line containing NUL must not complete before '\n'.
        let (out, _) = drain_with_termios(term, b"a\0b");
        assert!(out.is_empty());

        // Once '\n' arrives, the NUL byte is preserved verbatim in the line.
        let (out, _) = drain_with_termios(term, b"a\0b\n");
        assert_eq!(out, b"a\0b\n");

        // Disabled VERASE must not echo backspace-space-backspace on NUL.
        let echo_term = term.with_lflag(ICANON | ECHO | ECHOCTL);
        let (out, echoed) = drain_with_termios(echo_term, b"a\0b\n");
        assert_eq!(out, b"a\0b\n");
        assert!(!echoed.windows(3).any(|w| w == b"\x08 \x08"));
    }
}
