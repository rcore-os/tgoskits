use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec::Vec};
use core::{
    future::poll_fn,
    ops::Range,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::Poll,
};

use axpoll::{ExclusiveConsumer, IoEvents, PollRegistrar};
use axpoll_set::PollSet;
use linux_raw_sys::general::{
    ECHOCTL, ECHOK, ICRNL, IGNCR, ISIG, ONLCR, OPOST, VEOF, VERASE, VKILL, VMIN, VTIME,
};
use ringbuf::{
    CachingCons, CachingProd,
    traits::{Consumer, Observer, Producer, Split},
};
use starry_signal::SignalInfo;

use super::{Terminal, packet::PacketModeControl, termios::Termios2};
use crate::{
    StarryError, StarryResult,
    sync::{Mutex, RawSpinLock},
    task::{future::block_on, send_signal_to_process_group},
};

const BUF_SIZE: usize = 4096;
const ECHO_QUEUE_CAP: usize = 4096;
const ECHO_WRITE_CHUNK: usize = 256;

type ReadBuf = Arc<ringbuf::StaticRb<u8, BUF_SIZE>>;

/// Terminal read policy sampled from termios: canonical mode plus the
/// `VMIN`/`VTIME` completion conditions of one read. Per-open reads pin one
/// sample as their snapshot so a concurrent `TCSETS` cannot split a read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TtyReadPolicy {
    /// Whether the terminal is in canonical mode.
    pub canonical: bool,
    /// Minimum bytes for a non-canonical read (`VMIN`).
    pub vmin: usize,
    /// Inter-byte timeout in deciseconds (`VTIME`).
    pub vtime: u64,
}

/// How should we process inputs?
pub enum ProcessMode {
    /// Spawns task for processing inputs, relying on an external event source
    /// to wake it up.
    InterruptDriven {
        input: Arc<PollSet>,
        output: Option<Arc<PollSet>>,
    },
    /// Do not process inputs.
    ///
    /// This is only used by the master side of pseudo tty. The argument is the
    /// [`PollSet`] for incoming data.
    Passive(Arc<PollSet>),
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
    /// Default: never closed. Lets a Passive reader report hangup
    /// (POLLHUP / read EOF) once the writer side is gone.
    fn closed(&self) -> bool {
        false
    }
}
pub trait TtyWrite: Send + Sync + 'static {
    fn open(&self) -> StarryResult<()> {
        Ok(())
    }

    /// Called for every open of this side before the descriptor exists, so the
    /// side can account for it and refuse an open it cannot serve.
    fn opened(&self) -> StarryResult<()> {
        Ok(())
    }

    /// Called for every close of this side, before the last-close [`Self::close`].
    fn closing(&self) {}

    /// Called when the last fd referencing this writer side is closed, so the
    /// peer reader can be woken for POLLHUP/EOF. Default: no-op.
    fn close(&self) {}

    fn write(&self, buf: &[u8]);

    fn try_write(&self, buf: &[u8]) -> usize {
        self.write(buf);
        buf.len()
    }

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

    /// Configure the output hardware for a termios change.
    ///
    /// This may sleep (USB control transfers, serial reconfigure) and is
    /// therefore called WITHOUT the tty shared state locks
    /// (`termios_serial`/`ldisc`) held: readers, input flushes and the USB RX
    /// path contend for those, so a sleep under them can deadlock against a
    /// completion that needs `ldisc`. Backend-local output locks are fine.
    /// A failure here must leave the published termios untouched.
    fn configure_termios(&self, old: &Termios2, new: &Termios2) -> StarryResult<()> {
        self.termios_changed(old, new)
    }

    /// Called after the new termios has been published. Must not sleep.
    /// Receives the old and new termios so backends can derive change
    /// notifications (e.g. pty packet-mode flow-control flags).
    fn termios_published(&self, _old: &Termios2, _new: &Termios2) {}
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

struct EchoQueue<W> {
    writer: W,
    queue: RawSpinLock<VecDeque<u8>>,
    wake_source: Arc<PollSet>,
    dropped: AtomicUsize,
}

impl<W: TtyWrite> EchoQueue<W> {
    fn new(writer: W, wake_source: Arc<PollSet>) -> Arc<Self> {
        Arc::new(Self {
            writer,
            queue: RawSpinLock::new(VecDeque::new()),
            wake_source,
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
        unsafe { self.wake_source.wake(IoEvents::OUT) };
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
    Passive(Box<SimpleReader<R>>, Arc<PollSet>),
}

/// One in-flight read reservation over the RX ring.
///
/// The ring is the only data source (review ZR233 6434491303): a take peeks
/// the front without popping, so a short user copy just advances the ring by
/// the delivered prefix and the un-delivered suffix stays exactly where it
/// was. `flush_gen` invalidates the reservation if an input flush runs
/// mid-copy — the flush wins, as in Linux where consumption holds
/// `termios_rwsem`. A live reservation is the FIFO barrier: later input is
/// not handed out until it commits.
struct TakeReservation {
    /// Take id: unique per take, used by `commit_take`.
    id: u64,
    /// Bytes peeked at the ring front for this take.
    len: usize,
    /// Flush generation at take time; a mismatch means the flush won.
    flush_gen: u64,
}

pub struct LineDiscipline<R, W> {
    terminal: Arc<Terminal>,
    buf_rx: CachingCons<ReadBuf>,
    /// The one in-flight read reservation, if any. A live reservation owns
    /// the ring front and blocks later takes (FIFO barrier).
    reservation: Option<TakeReservation>,
    /// Bumped by every input flush so a stale commit cannot advance the ring.
    flush_gen: u64,
    /// Last handed-out take id.
    next_take_id: u64,
    input_ready: Arc<PollSet>,
    worker_source: Arc<PollSet>,
    eof_ready: Arc<AtomicBool>,
    processor: Processor<R, W>,
}

impl<R: TtyRead, W: TtyWrite> LineDiscipline<R, W> {
    fn drive_input_locked(reader: &mut InputReader<R, W>, input_ready: &PollSet) -> bool {
        let mut progressed = false;
        progressed |= reader.echo.drain_available();
        while reader.drain_source_into_line_buffer() {
            progressed = true;
            reader.echo.drain_available();
            // New line-discipline input is visible before waking readers.
            unsafe { input_ready.wake(IoEvents::IN) };
        }
        progressed |= reader.echo.drain_available();
        progressed
    }

    fn drive_input(reader: &Mutex<InputReader<R, W>>, input_ready: &PollSet) -> bool {
        let mut reader = reader.lock();
        Self::drive_input_locked(&mut reader, input_ready)
    }

    fn spawn_interrupt_driven_reader(
        reader: Arc<Mutex<InputReader<R, W>>>,
        input_source: Arc<PollSet>,
        output_source: Option<Arc<PollSet>>,
        input_ready: Arc<PollSet>,
        worker_source: Arc<PollSet>,
    ) {
        crate::task::kernel_thread_builder("tty-reader".into())
            .spawn(move || {
                let mut registrar = None::<PollRegistrar<ExclusiveConsumer>>;
                block_on(poll_fn(|cx| {
                    if let Some(registrar) = registrar.as_mut() {
                        registrar.reset(cx.waker());
                    }
                    Self::drive_input(&reader, input_ready.as_ref());
                    let registrar = registrar.get_or_insert_with(|| PollRegistrar::new(cx.waker()));
                    unsafe { registrar.register_exclusive(&input_source, IoEvents::IN) };
                    if let Some(output_source) = output_source.as_ref() {
                        unsafe { registrar.register_exclusive(output_source, IoEvents::OUT) };
                    }
                    unsafe { registrar.register_exclusive(&worker_source, IoEvents::OUT) };

                    // Close the check/register race. block_on's stable AxWaker
                    // remembers a concurrent source wake before it parks.
                    Self::drive_input(&reader, input_ready.as_ref());
                    Poll::<()>::Pending
                }))
            })
            .expect("failed to spawn kernel thread");
    }

    pub fn new(terminal: Arc<Terminal>, config: TtyConfig<R, W>) -> Self {
        let (buf_tx, buf_rx) = ReadBuf::default().split();

        let eof_ready = Arc::new(AtomicBool::new(false));
        let input_ready = Arc::new(PollSet::new());
        let worker_source = Arc::new(PollSet::new());
        let echo = EchoQueue::new(config.writer, worker_source.clone());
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
                    reader.clone(),
                    input,
                    output,
                    input_ready.clone(),
                    worker_source.clone(),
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
            reservation: None,
            flush_gen: 0,
            next_take_id: 0,
            input_ready,
            worker_source,
            eof_ready,
            processor,
        }
    }

    /// Bytes currently readable: committed leftovers of taken chunks come
    /// first (they precede fresh input in the stream), then `buf_rx`. Bytes
    /// behind an uncommitted take are not readable — the FIFO barrier — so
    /// the count is zero while a take is in flight.
    fn rx_available(&self) -> usize {
        if self.take_blocked() {
            return 0;
        }
        self.buf_rx.occupied_len()
    }

    /// Whether the stream front is owned by an uncommitted take. While this
    /// holds, no later byte may be delivered: the take's short user copy could
    /// still restore an un-delivered suffix that belongs before them.
    fn take_blocked(&self) -> bool {
        self.reservation.is_some()
    }

    /// Takes one chunk of queued input for a user copy and returns it with
    /// its take id. Readable leftovers of earlier takes are served before
    /// fresh input so the stream order holds; the chunk is owned by the
    /// caller until [`Self::commit_take`].
    ///
    /// Returns `(0, 0)` when the FIFO barrier blocks the take. Public paths
    /// gate on [`Self::take_blocked`] first and answer `WouldBlock`, so this
    /// is defense in depth only.
    fn take_rx(&mut self, buf: &mut [u8]) -> (usize, u64) {
        // FIFO barrier: a live reservation owns the stream front.
        if self.reservation.is_some() {
            return (0, 0);
        }
        self.next_take_id += 1;
        let id = self.next_take_id;
        // Peek, do not pop: the bytes stay in the ring for the whole take so
        // a short copy just advances by the delivered prefix.
        let n = self.buf_rx.peek_slice(buf);
        if n == 0 {
            return (0, 0);
        }
        self.reservation = Some(TakeReservation {
            id,
            len: n,
            flush_gen: self.flush_gen,
        });
        (n, id)
    }

    /// Commits a take after its user copy: the first `delivered` bytes of the
    /// chunk reached user memory and are consumed, and the un-delivered
    /// suffix becomes readable again at the chunk's original stream position.
    ///
    /// A missing entry means an input flush (`TCIFLUSH`/`TCSETSF`) already
    /// discarded the chunk — the flush wins, exactly as in Linux where
    /// consumption runs under `termios_rwsem` and cannot be rolled back.
    /// Returns whether the take was still present. Every in-flight take is
    /// the FIFO barrier, so every commit lifts it and publishes
    /// `IoEvents::IN` unconditionally: a waiter that registered while the take
    /// blocked the stream must wake and re-check even when the queue ends up
    /// empty (a `VMIN=0` read then completes with 0 bytes instead of sleeping
    /// until unrelated future input), and later input in `buf_rx` exposed by
    /// the lift wakes with it. The queue state is committed before the
    /// notification.
    pub fn commit_take(&mut self, id: u64, delivered: usize) -> bool {
        // A mismatched token completes nothing (review ZR233 6442720811):
        // validate before removing so a stale commit cannot lift another
        // take's FIFO barrier or consume its bytes. The live reservation (if
        // any) stays in place and its owner can still commit normally.
        let valid = match &self.reservation {
            Some(res) => res.id == id && res.flush_gen == self.flush_gen,
            // Input flush already dropped the reservation (flush wins).
            None => false,
        };
        if !valid {
            return false;
        }
        let res = self.reservation.take().expect("validated above");
        let delivered = delivered.min(res.len);
        if delivered > 0 {
            // SAFETY: `delivered <= res.len <= occupied` and no other consumer
            // runs while this reservation owns the front.
            unsafe { self.buf_rx.advance_read_index(delivered) };
        }
        // Every commit lifts the FIFO barrier and publishes IN.
        let source = self.rx_poll_source();
        unsafe { source.wake(IoEvents::IN) };
        true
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
        // In-flight and leftover chunks hold input that was popped for a user
        // copy; the flush discards them with the rest of the queue. A later
        // commit_take finds no entry and restores nothing.
        // Flush wins over any in-flight take: bump the generation so a stale
        // commit cannot advance the ring, and drop the reservation.
        self.reservation = None;
        self.flush_gen = self.flush_gen.wrapping_add(1);
        self.eof_ready.store(false, Ordering::Release);
        // The flush lifts any FIFO barrier and changes readiness: parked
        // readers must wake and re-check (Linux's `n_tty_flush_buffer` wakes
        // `read_wait`).
        let source = self.rx_poll_source();
        unsafe { source.wake(IoEvents::IN) };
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

    fn sync_termios_update_locked(&mut self, reader: &mut InputReader<R, W>) {
        Self::drive_input_locked(reader, self.input_ready.as_ref());
        // Linux's `n_tty_set_termios` wakes `read_wait` unconditionally after
        // every termios update, so a blocked read re-acquires `termios_rwsem`
        // and re-checks input availability under the new configuration.
        unsafe { self.input_ready.wake(IoEvents::IN) };
    }

    /// Synchronizes line-discipline input state after a termios update
    /// (`TCSETS*` and `TCSETS*2`).
    ///
    /// Leaving `ICANON` must release any partial line buffered in `line_buf`
    /// before returning to userspace, and every update wakes blocked readers so
    /// they can re-check availability, as Linux does.
    pub fn on_termios_updated(&mut self) {
        let Processor::InterruptDriven(reader) = &self.processor else {
            return;
        };
        let reader = Arc::clone(reader);
        let mut reader = reader.lock();
        self.sync_termios_update_locked(&mut reader);
    }

    pub fn poll_read(&mut self) -> bool {
        // Peer writer fully closed (Passive mode) → report readable so poll()
        // wakes and the caller's read() observes EOF / POLLHUP instead of
        // blocking forever after the last fd to the writer side is dropped.
        let writer_closed = match &self.processor {
            Processor::Passive(reader, _) => reader.closed(),
            _ => false,
        };
        if let Processor::Passive(reader, _) = &mut self.processor {
            reader.poll();
        }
        if writer_closed {
            return true;
        }
        let term = self.terminal.termios.lock_irqsave().clone();
        if term.canonical() {
            return self.eof_ready.load(Ordering::Acquire) || self.rx_available() > 0;
        }
        // Linux `input_available_p` (n_tty.c:1910) computes the poll
        // threshold as `poll && !TIME_CHAR && MIN_CHAR ? MIN_CHAR : 1`: with
        // VTIME>0 (or VMIN=0) a single queued byte already reports POLLIN,
        // and only a plain VMIN target holds out for the full count
        // (n_tty_poll 2438-2445).
        let vmin = term.special_char(VMIN) as usize;
        let vtime = term.special_char(VTIME) as usize;
        let threshold = if vtime == 0 && vmin > 0 { vmin } else { 1 };
        self.rx_available() >= threshold
    }

    pub fn rx_poll_source(&self) -> Arc<PollSet> {
        match &self.processor {
            Processor::InterruptDriven(_) => Arc::clone(&self.input_ready),
            Processor::Passive(_, set) => Arc::clone(set),
        }
    }

    /// Samples the current terminal read policy.
    ///
    /// Callers must hold the line-discipline lock, which serializes this
    /// snapshot with the input copy it governs and with termios updates. That
    /// is the reader side of Linux's `termios_rwsem`, but the guard is never
    /// held across a blocking wait.
    pub fn read_policy(&self) -> TtyReadPolicy {
        // The pty master path has no termios; its policy is unused.
        if matches!(self.processor, Processor::Passive(..)) {
            TtyReadPolicy {
                canonical: false,
                vmin: 0,
                vtime: 0,
            }
        } else {
            let term = self.terminal.termios.lock_irqsave().clone();
            if term.canonical() {
                TtyReadPolicy {
                    canonical: true,
                    vmin: 1,
                    vtime: 0,
                }
            } else {
                TtyReadPolicy {
                    canonical: false,
                    vmin: term.special_char(VMIN) as usize,
                    vtime: term.special_char(VTIME) as u64,
                }
            }
        }
    }

    pub fn read(&mut self, buf: &mut [u8]) -> StarryResult<usize> {
        let policy = self.read_policy();
        // This path hands the bytes straight to a kernel buffer, so the take
        // is committed in full here; only user copies commit incrementally.
        let (read, take_id) = self.read_with_policy(buf, policy)?;
        self.commit_take(take_id, read);
        Ok(read)
    }

    /// Pulls pending source bytes into the queue now, so a peer write that
    /// returned before this read is visible without waiting for the
    /// interrupt-driven pump (Linux runs the pty input path in the writer's
    /// context). The passive reader already pulls on demand; this only
    /// drives the pumped variant. Called from the Tty entry paths — host
    /// unit tests cannot lock the interrupt-driven reader.
    pub fn drain_source(&mut self) {
        if let Processor::InterruptDriven(reader) = &self.processor {
            Self::drive_input(reader, &self.input_ready);
        }
    }

    /// Reads with the VMIN/VTIME values captured when this read started.
    ///
    /// Linux's `n_tty_read` snapshots `minimum` and `time` once before its wait
    /// loop and releases `termios_rwsem` while sleeping, so a concurrent
    /// `TCSETS` completes without changing this read's decisions. The caller
    /// supplies that snapshot; the canonical flag may track the current mode as
    /// long as the snapshot's VMIN/VTIME values are preserved.
    pub fn read_with_policy(
        &mut self,
        buf: &mut [u8],
        policy: TtyReadPolicy,
    ) -> StarryResult<(usize, u64)> {
        self.read_with_prefix(buf, None, policy)
    }

    /// Frames a single master read, rather than each backend buffer refill.
    pub fn read_packet(&mut self, buf: &mut [u8]) -> StarryResult<usize> {
        let policy = self.read_policy();
        // The prefix is framing, not queue content: commit only payload bytes.
        let (total, take_id) =
            self.read_with_prefix(buf, Some(linux_raw_sys::general::TIOCPKT_DATA as u8), policy)?;
        self.commit_take(take_id, total.saturating_sub(1));
        Ok(total)
    }

    pub(crate) fn read_with_prefix(
        &mut self,
        buf: &mut [u8],
        prefix: Option<u8>,
        policy: TtyReadPolicy,
    ) -> StarryResult<(usize, u64)> {
        if buf.is_empty() {
            return Ok((0, 0));
        }
        // FIFO barrier: an uncommitted take owns the stream front. Waiting is
        // always correct — the commit that lifts the barrier publishes
        // `IoEvents::IN` — and it keeps the VMIN=0/VTIME=0 fast path from
        // reporting "no data" while bytes are merely in flight behind it.
        if self.take_blocked() {
            return Err(StarryError::WouldBlock);
        }
        if let Processor::Passive(_, _) = &self.processor {
            if let Processor::Passive(reader, _) = &mut self.processor {
                reader.poll();
            }
            let prefix_len = if let Some(prefix) = prefix {
                buf[0] = prefix;
                1
            } else {
                0
            };
            let (read, take_id) = self.take_rx(&mut buf[prefix_len..]);
            return if read == 0 {
                // A framing-only read (the payload slice is empty) delivers
                // the header alone when payload is queued, and nothing when
                // the stream is empty — no header without data.
                if prefix_len == 1 && buf.len() == 1 && self.rx_available() > 0 {
                    return Ok((1, 0));
                }
                // An empty stream has no data header, including at EOF.
                let closed = match &self.processor {
                    Processor::Passive(reader, _) => reader.closed(),
                    _ => false,
                };
                if closed {
                    Ok((0, 0))
                } else {
                    Err(StarryError::WouldBlock)
                }
            } else {
                Ok((prefix_len + read, take_id))
            };
        }
        if prefix.is_some() {
            return Err(StarryError::NotATty);
        }

        let (vmin, vtime) = if policy.canonical {
            (1, 0)
        } else {
            (policy.vmin, policy.vtime)
        };
        // Linux completes a non-canonical read once the user buffer is full,
        // even when VMIN is larger. The file layer owns the VTIME timer; this
        // layer only reports whether bytes are available.
        let target = if policy.canonical {
            1
        } else {
            vmin.min(buf.len())
        };

        // Linux n_tty_read gates on input_available_p(tty, 0) — any readable
        // byte — and then copies. VMIN is the *blocking completion* condition
        // owned by the caller (file layer / AIO), not a return threshold:
        // a non-blocking read must deliver a partial buffer immediately, and
        // a blocking read accumulates through its wait loop until VMIN. The
        // poll path is the only place VMIN gates readiness.
        let available = self.rx_available();
        if available == 0 {
            if policy.canonical && self.eof_ready.swap(false, Ordering::AcqRel) {
                return Ok((0, 0));
            }
            if vmin == 0 && vtime == 0 {
                return Ok((0, 0));
            }
            return Err(StarryError::WouldBlock);
        }
        // Drop the old  WouldBlock gate (review ZR233
        // 6434491303 / 4996683816): it made O_NONBLOCK + partial data + VMIN>0
        // report EAGAIN while Linux returns the bytes already queued.
        let _ = target; // VMIN is enforced by the caller wait loop, not here.
        if !policy.canonical && vtime > 0 {
            // The file layer races this read against the VTIME deadline; return
            // whatever has arrived so it can accumulate or time out.
            let (read, take_id) = self.take_rx(buf);
            unsafe { self.worker_source.wake(IoEvents::OUT) };
            return Ok((read, take_id));
        }

        let (read, take_id) = self.take_rx(buf);
        // Buffer space was freed before waking the input pump.
        unsafe { self.worker_source.wake(IoEvents::OUT) };
        Ok((read, take_id))
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use alloc::{sync::Arc, vec, vec::Vec};
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use axpoll_set::PollSet;
    use ringbuf::{
        CachingProd,
        traits::{Observer, Producer, Split},
    };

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
            echo: EchoQueue::new(MockWriter, Arc::new(PollSet::new())),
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
            echo: EchoQueue::new(
                CountingWriter {
                    calls: calls.clone(),
                    bytes: bytes.clone(),
                },
                Arc::new(PollSet::new()),
            ),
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
            echo: EchoQueue::new(
                OrderedEchoWriter {
                    calls: calls.clone(),
                    bytes: bytes.clone(),
                },
                Arc::new(PollSet::new()),
            ),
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
            echo: EchoQueue::new(
                LimitedEchoWriter {
                    calls: calls.clone(),
                    bytes: bytes.clone(),
                    limit: 64,
                },
                Arc::new(PollSet::new()),
            ),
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
            echo: EchoQueue::new(
                LimitedEchoWriter {
                    calls: calls.clone(),
                    bytes: bytes.clone(),
                    limit: 64,
                },
                Arc::new(PollSet::new()),
            ),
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
            echo: EchoQueue::new(PanicWriter, Arc::new(PollSet::new())),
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
        let echo = EchoQueue::new(
            BackpressuredWriter {
                calls: calls.clone(),
                bytes: bytes.clone(),
                budget: budget.clone(),
            },
            Arc::new(PollSet::new()),
        );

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
                process_mode: ProcessMode::Passive(Arc::new(PollSet::new())),
            },
        );

        let mut buf = [0; 15];
        assert_eq!(ldisc.read(&mut buf).unwrap(), payload.len());
        assert_eq!(&buf, payload);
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
                process_mode: ProcessMode::Passive(Arc::new(PollSet::new())),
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
            echo: EchoQueue::new(MockWriter, Arc::new(PollSet::new())),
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
            echo: EchoQueue::new(MockWriter, Arc::new(PollSet::new())),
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

    struct FlagWaker(AtomicBool);

    impl alloc::task::Wake for FlagWaker {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[test]
    fn on_termios_updated_flushes_line_buf_and_wakes_vmin_zero() {
        let terminal = Arc::new(Terminal::default());
        let (buf_tx, buf_rx) = ReadBuf::default().split();
        let eof_ready = Arc::new(AtomicBool::new(false));
        let input_ready = Arc::new(PollSet::new());
        let worker_source = Arc::new(PollSet::new());
        let mut reader = InputReader {
            terminal: terminal.clone(),
            reader: ChunkedReader::new(&[b"pending-prefix"]),
            echo: EchoQueue::new(MockWriter, worker_source.clone()),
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
            echo: EchoQueue::new(MockWriter, worker_source.clone()),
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
            reservation: None,
            flush_gen: 0,
            next_take_id: 0,
            input_ready: input_ready.clone(),
            worker_source,
            eof_ready,
            processor: super::Processor::InterruptDriven(placeholder),
        };

        // Ingest unterminated prefix while canonical: nothing readable yet.
        assert!(reader.drain_source_into_line_buffer());
        assert!(!ldisc.poll_read());

        let flag = Arc::new(FlagWaker(AtomicBool::new(false)));
        let waker = core::task::Waker::from(flag.clone());
        let mut registrar = axpoll::PollRegistrar::<axpoll::SharedObserver>::new(&waker);
        unsafe { registrar.register(input_ready.as_ref(), axpoll::IoEvents::IN) };

        // Leave ICANON and synchronize: prefix is flushed and waiter wakes.
        *terminal.termios.lock_irqsave() = Arc::new(noncanonical_termios().with_vmin_vtime(1, 0));
        ldisc.sync_termios_update_locked(&mut reader);
        assert!(flag.0.swap(false, Ordering::AcqRel));
        let mut out = [0u8; 32];
        let n = ldisc.read(&mut out).unwrap();
        assert_eq!(&out[..n], b"pending-prefix");

        // Re-register on empty buffer, lower VMIN to 0: blocked reader wakes.
        registrar.reset(&waker);
        unsafe { registrar.register(input_ready.as_ref(), axpoll::IoEvents::IN) };
        *terminal.termios.lock_irqsave() = Arc::new(noncanonical_termios().with_vmin_vtime(0, 0));
        ldisc.sync_termios_update_locked(&mut reader);
        assert!(flag.0.load(Ordering::Acquire));
        assert_eq!(ldisc.read(&mut out).unwrap(), 0);

        // Passive line disciplines must ignore on_termios_updated without waking input_ready.
        let passive_flag = Arc::new(FlagWaker(AtomicBool::new(false)));
        let passive_waker = core::task::Waker::from(passive_flag.clone());
        let mut passive_ldisc = LineDiscipline::new(
            Arc::new(Terminal::default()),
            TtyConfig {
                reader: MockReader::new(b"abc".to_vec()),
                writer: MockWriter,
                process_mode: ProcessMode::Passive(Arc::new(PollSet::new())),
            },
        );
        let mut passive_reg = axpoll::PollRegistrar::<axpoll::SharedObserver>::new(&passive_waker);
        unsafe { passive_reg.register(passive_ldisc.input_ready.as_ref(), axpoll::IoEvents::IN) };
        passive_ldisc.on_termios_updated();
        assert!(!passive_flag.0.load(Ordering::Acquire));
    }

    /// Builds an `InterruptDriven` placeholder discipline like the test above:
    /// host unit tests have no ax-task runtime, so the reader side is a stub.
    /// The returned producer half is how tests plant input.
    fn placeholder_ldisc(
        terminal: &Arc<Terminal>,
    ) -> (
        LineDiscipline<ChunkedReader, MockWriter>,
        CachingProd<ReadBuf>,
    ) {
        let (buf_tx, buf_rx) = ReadBuf::default().split();
        let eof_ready = Arc::new(AtomicBool::new(false));
        let input_ready = Arc::new(PollSet::new());
        let worker_source = Arc::new(PollSet::new());
        let (dummy_tx, _) = ReadBuf::default().split();
        let placeholder = Arc::new(crate::sync::Mutex::new(InputReader {
            terminal: terminal.clone(),
            reader: ChunkedReader::new(&[]),
            echo: EchoQueue::new(MockWriter, worker_source.clone()),
            buf_tx: dummy_tx,
            read_buf: [0; BUF_SIZE],
            read_range: 0..0,
            line_buf: Vec::new(),
            line_read: None,
            eof_ready: eof_ready.clone(),
        }));
        let ldisc = LineDiscipline {
            terminal: terminal.clone(),
            buf_rx,
            reservation: None,
            flush_gen: 0,
            next_take_id: 0,
            input_ready,
            worker_source,
            eof_ready,
            processor: super::Processor::InterruptDriven(placeholder),
        };
        (ldisc, buf_tx)
    }

    #[test]
    fn poll_read_vtime_polls_on_first_byte() {
        // Linux `input_available_p` (n_tty.c:1910): `amt = poll && !TIME_CHAR
        // && MIN_CHAR ? MIN_CHAR : 1` — when VTIME>0 a poll reports POLLIN at
        // the first queued byte even below VMIN (n_tty_poll 2438-2445).
        let terminal = Arc::new(Terminal::default());
        let (mut ldisc, mut buf_tx) = placeholder_ldisc(&terminal);

        *terminal.termios.lock_irqsave() =
            Arc::new(noncanonical_termios().with_vmin_vtime(5, 1));
        assert_eq!(buf_tx.push_slice(b"Q"), 1);
        assert!(
            ldisc.poll_read(),
            "VTIME>0 must poll ready on 1 byte below VMIN"
        );

        let mut out = [0u8; 8];
        assert_eq!(ldisc.read(&mut out).unwrap(), 1);

        // VTIME=0 keeps the VMIN threshold (test-tty-canon-switch subtest4).
        *terminal.termios.lock_irqsave() =
            Arc::new(noncanonical_termios().with_vmin_vtime(5, 0));
        assert_eq!(buf_tx.push_slice(b"Q"), 1);
        assert!(
            !ldisc.poll_read(),
            "VTIME=0 must still hold out for VMIN"
        );
        assert_eq!(buf_tx.push_slice(b"WERTY"), 5);
        assert!(ldisc.poll_read(), "VMIN satisfied must poll ready");
    }

    #[test]
    fn commit_take_wakes_registered_waiters() {
        // The un-delivered suffix of a short user copy becomes readable again
        // at its stream position, so the input event source must be notified:
        // a waiter that registered while the chunk was in flight (the queue
        // looked empty) would otherwise sleep through the revival.
        let terminal = Arc::new(Terminal::default());
        let (mut ldisc, mut buf_tx) = placeholder_ldisc(&terminal);
        *terminal.termios.lock_irqsave() =
            Arc::new(noncanonical_termios().with_vmin_vtime(1, 0));
        assert_eq!(buf_tx.push_slice(b"back"), 4);

        let mut staging = [0u8; 8];
        let (taken, take_id) = ldisc.take_rx(&mut staging);
        assert_eq!(&staging[..taken], b"back");

        let input_ready = ldisc.rx_poll_source();
        let flag = Arc::new(FlagWaker(AtomicBool::new(false)));
        let waker = core::task::Waker::from(flag.clone());
        let mut registrar = axpoll::PollRegistrar::<axpoll::SharedObserver>::new(&waker);
        unsafe { registrar.register(input_ready.as_ref(), axpoll::IoEvents::IN) };

        // Zero bytes delivered: the whole chunk goes back and wakes waiters.
        assert!(ldisc.commit_take(take_id, 0));
        assert!(
            flag.0.load(Ordering::Acquire),
            "commit of un-delivered bytes must wake registered waiters"
        );
        let mut out = [0u8; 8];
        let n = ldisc.read(&mut out).unwrap();
        assert_eq!(&out[..n], b"back");
    }

    #[test]
    fn commit_take_after_flush_is_dropped() {
        // The un-delivered suffix of a chunk taken before TCIFLUSH/TCSETSF
        // must not reappear after the flush returned: the flush discards this
        // input and a later short-copy fault may not undo it (Linux consumes
        // under termios_rwsem, so the flush always wins).
        //
        // The Passive variant is used because `drain_input` locks the
        // InterruptDriven reader, and host unit tests have no ax-task runtime.
        let terminal = Arc::new(Terminal::default());
        let mut ldisc = LineDiscipline::new(
            terminal.clone(),
            TtyConfig {
                reader: MockReader::new(b"staged".to_vec()),
                writer: MockWriter,
                process_mode: ProcessMode::Passive(Arc::new(PollSet::new())),
            },
        );

        let mut staging = [0u8; 8];
        let policy = ldisc.read_policy();
        let (taken, take_id) = ldisc.read_with_policy(&mut staging, policy).unwrap();
        assert_eq!(&staging[..taken], b"staged");

        ldisc.drain_input().unwrap();
        assert!(
            !ldisc.commit_take(take_id, 0),
            "a chunk taken before the flush must stay dropped"
        );
        assert_eq!(ldisc.rx_available(), 0);
    }

    #[test]
    fn take_rx_barrier_keeps_fifo_order() {
        // Round-6 review F-001: a second reader must not reach later input
        // while an earlier take is still in flight, or the un-delivered
        // suffix of a short user copy reappears after later bytes were
        // already delivered — the stream would be reordered.
        let terminal = Arc::new(Terminal::default());
        let (mut ldisc, mut buf_tx) = placeholder_ldisc(&terminal);
        *terminal.termios.lock_irqsave() =
            Arc::new(noncanonical_termios().with_vmin_vtime(1, 0));
        assert_eq!(buf_tx.push_slice(b"abcdef"), 6);
        let policy = ldisc.read_policy();

        let mut staging_a = [0u8; 3];
        let (taken_a, id_a) = ldisc.read_with_policy(&mut staging_a, policy).unwrap();
        assert_eq!(&staging_a[..taken_a], b"abc");

        // Reader B must wait behind A's uncommitted take.
        let mut staging_b = [0u8; 3];
        let blocked = ldisc.read_with_policy(&mut staging_b, policy);
        assert!(
            matches!(blocked, Err(ref err) if err.is_would_block()),
            "later input must stay behind the in-flight take, got {blocked:?}"
        );

        // A's user copy delivered only `a`; the un-delivered suffix `bc` must
        // stay at the stream front ahead of `def` (single-ring semantics:
        // the next read sees the stream order, not the old chunk boundaries).
        assert!(ldisc.commit_take(id_a, 1));
        let (taken_b, id_b) = ldisc.read_with_policy(&mut staging_b, policy).unwrap();
        assert_eq!(&staging_b[..taken_b], b"bcd");
        assert!(ldisc.commit_take(id_b, taken_b));
        let (taken_c, id_c) = ldisc.read_with_policy(&mut staging_b, policy).unwrap();
        assert_eq!(&staging_b[..taken_c], b"ef");
        assert!(ldisc.commit_take(id_c, taken_c));
    }

    #[test]
    fn vmin_zero_read_still_blocks_behind_in_flight_take() {
        // The VMIN=0/VTIME=0 fast path must not report "no data" behind the
        // FIFO barrier: the bytes exist, and Linux's serialized reader
        // delivers them once the in-flight copy completes.
        let terminal = Arc::new(Terminal::default());
        let (mut ldisc, mut buf_tx) = placeholder_ldisc(&terminal);
        *terminal.termios.lock_irqsave() =
            Arc::new(noncanonical_termios().with_vmin_vtime(0, 0));
        assert_eq!(buf_tx.push_slice(b"abcdef"), 6);
        let policy = ldisc.read_policy();

        let mut staging_a = [0u8; 3];
        let (taken_a, id_a) = ldisc.read_with_policy(&mut staging_a, policy).unwrap();
        assert_eq!(&staging_a[..taken_a], b"abc");

        let mut staging_b = [0u8; 3];
        let blocked = ldisc.read_with_policy(&mut staging_b, policy);
        assert!(
            matches!(blocked, Err(ref err) if err.is_would_block()),
            "VMIN=0 must still wait behind the in-flight take, got {blocked:?}"
        );

        assert!(ldisc.commit_take(id_a, taken_a));
        let (taken_b, id_b) = ldisc.read_with_policy(&mut staging_b, policy).unwrap();
        assert_eq!(&staging_b[..taken_b], b"def");
        assert!(ldisc.commit_take(id_b, taken_b));
    }

    #[test]
    fn commit_take_wakes_on_barrier_lift() {
        // A take that commits in full restores no suffix, but the FIFO
        // barrier it held is gone: later input in `buf_rx` becomes takeable
        // and waiters registered behind the barrier must wake.
        let terminal = Arc::new(Terminal::default());
        let (mut ldisc, mut buf_tx) = placeholder_ldisc(&terminal);
        *terminal.termios.lock_irqsave() =
            Arc::new(noncanonical_termios().with_vmin_vtime(1, 0));
        assert_eq!(buf_tx.push_slice(b"back"), 4);
        let policy = ldisc.read_policy();

        let mut staging = [0u8; 8];
        let (taken, take_id) = ldisc.read_with_policy(&mut staging, policy).unwrap();
        assert_eq!(&staging[..taken], b"back");

        // Later input arrives while the take is still in flight.
        assert_eq!(buf_tx.push_slice(b"xy"), 2);

        let input_ready = ldisc.rx_poll_source();
        let flag = Arc::new(FlagWaker(AtomicBool::new(false)));
        let waker = core::task::Waker::from(flag.clone());
        let mut registrar = axpoll::PollRegistrar::<axpoll::SharedObserver>::new(&waker);
        unsafe { registrar.register(input_ready.as_ref(), axpoll::IoEvents::IN) };

        // Full delivery consumes the chunk; the barrier lift must still wake.
        assert!(ldisc.commit_take(take_id, taken));
        assert!(
            flag.0.load(Ordering::Acquire),
            "barrier lift exposing later input must wake registered waiters"
        );
    }

    #[test]
    fn commit_take_wakes_on_empty_barrier_lift() {
        // Final review of round 6: a full-consume commit lifts the FIFO
        // barrier with an EMPTY queue. A reader parked behind the barrier must
        // still wake and re-check: a VMIN=0 read then completes with 0 bytes
        // instead of sleeping until unrelated future input arrives (Linux
        // wakes the reader when the serialized reader unlocks).
        let terminal = Arc::new(Terminal::default());
        let (mut ldisc, mut buf_tx) = placeholder_ldisc(&terminal);
        *terminal.termios.lock_irqsave() =
            Arc::new(noncanonical_termios().with_vmin_vtime(1, 0));
        assert_eq!(buf_tx.push_slice(b"back"), 4);
        let policy = ldisc.read_policy();

        let mut staging = [0u8; 8];
        let (taken, take_id) = ldisc.read_with_policy(&mut staging, policy).unwrap();
        assert_eq!(&staging[..taken], b"back");

        let input_ready = ldisc.rx_poll_source();
        let flag = Arc::new(FlagWaker(AtomicBool::new(false)));
        let waker = core::task::Waker::from(flag.clone());
        let mut registrar = axpoll::PollRegistrar::<axpoll::SharedObserver>::new(&waker);
        unsafe { registrar.register(input_ready.as_ref(), axpoll::IoEvents::IN) };

        // Full delivery with nothing behind it: the lift must wake anyway.
        assert!(ldisc.commit_take(take_id, taken));
        assert_eq!(ldisc.rx_available(), 0);
        assert!(
            flag.0.load(Ordering::Acquire),
            "barrier lift with an empty queue must still wake registered waiters"
        );
    }

    #[test]
    fn drain_input_wakes_waiters_behind_in_flight_take() {
        // Final review of round 6: TCIFLUSH during an in-flight copy discards
        // the taken chunk and lifts the barrier; a reader parked behind it
        // must wake and re-check instead of sleeping forever.
        //
        // The Passive variant is used because `drain_input` locks the
        // InterruptDriven reader, and host unit tests have no ax-task runtime.
        let terminal = Arc::new(Terminal::default());
        let mut ldisc = LineDiscipline::new(
            terminal.clone(),
            TtyConfig {
                reader: MockReader::new(b"back".to_vec()),
                writer: MockWriter,
                process_mode: ProcessMode::Passive(Arc::new(PollSet::new())),
            },
        );
        *terminal.termios.lock_irqsave() =
            Arc::new(noncanonical_termios().with_vmin_vtime(1, 0));
        let policy = ldisc.read_policy();

        let mut staging = [0u8; 8];
        let (taken, take_id) = ldisc.read_with_policy(&mut staging, policy).unwrap();
        assert_eq!(&staging[..taken], b"back");

        let input_ready = ldisc.rx_poll_source();
        let flag = Arc::new(FlagWaker(AtomicBool::new(false)));
        let waker = core::task::Waker::from(flag.clone());
        let mut registrar = axpoll::PollRegistrar::<axpoll::SharedObserver>::new(&waker);
        unsafe { registrar.register(input_ready.as_ref(), axpoll::IoEvents::IN) };

        ldisc.drain_input().unwrap();
        assert!(
            flag.0.load(Ordering::Acquire),
            "flush lifting the barrier must wake registered waiters"
        );
        assert!(!ldisc.commit_take(take_id, 0), "the flush wins");
    }

    #[test]
    fn take_rx_serializes_behind_in_flight_take() {
        // Round-6 review F-001: concurrent readers are serialized by the FIFO
        // barrier, like Linux's `atomic_read_lock`. The second take starts
        // only after the first commits.
        //
        // Single-ring capacity contract (review ZR233 6442720811): a
        // reservation keeps its bytes in the ring until commit, so capacity
        // is freed only by delivered bytes — the free half still accepts
        // input while a take is in flight, and the taken half is not
        // double-freed. The old "second batch fills a drained ring"
        // expectation depended on the removed second content queue.
        let terminal = Arc::new(Terminal::default());
        let (mut ldisc, mut buf_tx) = placeholder_ldisc(&terminal);

        let half = BUF_SIZE / 2;
        let first = [b'A'; BUF_SIZE / 2];
        let second = [b'B'; BUF_SIZE / 2];
        assert_eq!(buf_tx.push_slice(&first), half);
        let mut staging_a = vec![0u8; half];
        let (taken_a, id_a) = ldisc.take_rx(&mut staging_a);
        assert_eq!(taken_a, half);
        assert_eq!(buf_tx.push_slice(&second), half);
        // Ring capacity is BUF_SIZE: with both halves queued nothing more
        // fits, reservation or not.
        assert_eq!(buf_tx.push_slice(&[b'C'; 1]), 0);

        // The second take is blocked behind A's uncommitted take.
        let mut staging_b = vec![0u8; half];
        assert_eq!(ldisc.take_rx(&mut staging_b), (0, 0));

        // A's copy faulted completely: the reservation lifts without
        // consuming, and A's bytes stay ahead of B's.
        assert!(ldisc.commit_take(id_a, 0));
        assert_eq!(ldisc.rx_available(), BUF_SIZE);

        // Reading it all back keeps the stream order: A's bytes come first.
        let mut out = vec![0u8; BUF_SIZE];
        let mut got = 0;
        while got < out.len() {
            let (n, id) = ldisc.take_rx(&mut out[got..]);
            if n == 0 {
                break;
            }
            ldisc.commit_take(id, n);
            got += n;
        }
        assert_eq!(got, BUF_SIZE);
        assert!(out[..half].iter().all(|b| *b == b'A'));
        assert!(out[half..].iter().all(|b| *b == b'B'));
    }

    #[test]
    fn commit_take_with_wrong_id_keeps_the_live_reservation() {
        // Review ZR233 6442720811: a mismatched token completes nothing.
        // The live reservation belongs to a different take; a stale commit
        // must not lift its FIFO barrier or consume its bytes.
        let terminal = Arc::new(Terminal::default());
        let (mut ldisc, mut buf_tx) = placeholder_ldisc(&terminal);
        *terminal.termios.lock_irqsave() =
            Arc::new(noncanonical_termios().with_vmin_vtime(1, 0));
        assert_eq!(buf_tx.push_slice(b"abc"), 3);
        let policy = ldisc.read_policy();

        let mut staging = [0u8; 3];
        let (taken_a, id_a) = ldisc.read_with_policy(&mut staging, policy).unwrap();
        assert_eq!(&staging[..taken_a], b"abc");
        assert!(ldisc.commit_take(id_a, taken_a));

        assert_eq!(buf_tx.push_slice(b"de"), 2);
        let (taken_b, id_b) = ldisc.read_with_policy(&mut staging, policy).unwrap();
        assert_eq!(&staging[..taken_b], b"de");

        // The stale and unknown ids complete nothing: B's reservation
        // survives with its bytes still in the ring.
        assert!(!ldisc.commit_take(id_a, 0));
        assert!(!ldisc.commit_take(id_b.wrapping_add(1), 0));
        assert_eq!(ldisc.rx_available(), 0, "B's barrier must still hold");

        // B still commits normally afterwards.
        assert!(ldisc.commit_take(id_b, taken_b));
        assert_eq!(ldisc.rx_available(), 0);
    }
}
