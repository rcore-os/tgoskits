use alloc::sync::{Arc, Weak};
use core::sync::atomic::{AtomicBool, Ordering};

use axpoll::{IoEvents, Source};
use linux_raw_sys::general::{
    EXTPROC, IXON, TIOCPKT_DOSTOP, TIOCPKT_FLUSHREAD, TIOCPKT_FLUSHWRITE, TIOCPKT_IOCTL,
    TIOCPKT_NOSTOP, VSTART, VSTOP,
};
use ringbuf::{
    Cons, HeapRb, Prod,
    traits::{Consumer, Observer, Producer},
};

use super::{
    PtsInstance, Tty,
    terminal::{
        Terminal,
        ldisc::{ProcessMode, TtyConfig, TtyRead, TtyWrite, TxWindow, TxWriteSession},
        packet::PacketModeControl,
        termios::Termios2,
    },
};
use crate::sync::RawSpinLock;

const PTY_BUF_SIZE: usize = 4096;

pub type PtyDriver = Tty<PtyReader, PtyWriter>;

type Buffer = Arc<HeapRb<u8>>;

type SharedConsumer = Arc<RawSpinLock<Cons<Buffer>>>;

/// What the devpts instance must do once one end of a pty has closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotAction {
    Keep,
    /// The master is gone: Linux devpts_pty_kill() drops the node while a slave
    /// that is still open keeps the index.
    Hide,
    /// Neither end can be reached any more, so the index goes back.
    Release,
}

/// How many descriptors each end of one pty has open, and the index they hold.
#[derive(Default)]
struct PtyLinkState {
    master_opens: usize,
    slave_opens: usize,
    master_closed: bool,
    /// The ptmx open that creates this pty has not reached `open()` yet. Linux
    /// installs the master in tty_init_dev() before devpts_pty_new() publishes
    /// the node, so a slave open in that window must not see "master gone".
    master_creating: bool,
    /// Linux `ptmx_open()` sets `TTY_PTY_LOCK` on creation so slave opens fail
    /// with `EIO` until the master clears it via `TIOCSPTLCK`.
    slave_locked: bool,
    slot: Option<(Weak<PtsInstance>, u32)>,
    packet_enabled: bool,
    packet_status: u8,
}

impl PtyLinkState {
    fn creating() -> Self {
        Self {
            master_creating: true,
            slave_locked: true,
            ..Self::default()
        }
    }

    fn set_slave_locked(&mut self, locked: bool) {
        self.slave_locked = locked;
    }

    fn slave_locked(&self) -> bool {
        self.slave_locked
    }

    /// The ptmx open failed on its way to installing the master, so the index
    /// its creation reserved goes back exactly as a close would return it.
    fn abandon_creation(&mut self) -> SlotAction {
        if !self.master_creating {
            return SlotAction::Keep;
        }
        self.master_creating = false;
        self.master_closed = true;
        if self.slave_opens > 0 {
            SlotAction::Hide
        } else {
            SlotAction::Release
        }
    }

    fn opens(&self, master: bool) -> usize {
        if master {
            self.master_opens
        } else {
            self.slave_opens
        }
    }

    fn close(&mut self, master: bool) -> SlotAction {
        if master {
            self.master_opens = self.master_opens.saturating_sub(1);
            if self.master_opens > 0 {
                return SlotAction::Keep;
            }
            self.master_closed = true;
        } else {
            self.slave_opens = self.slave_opens.saturating_sub(1);
        }
        if !self.master_closed {
            return SlotAction::Keep;
        }
        if self.slave_opens > 0 {
            SlotAction::Hide
        } else {
            SlotAction::Release
        }
    }
}

/// Both ends of one pty account for their opens and closes here, so the index
/// cannot be released while an open of either end is in flight.
pub(crate) struct PtyLink {
    state: RawSpinLock<PtyLinkState>,
    /// Set while an end has no descriptor open; its peer reads that as
    /// EOF/POLLHUP. Only ever written under `state`, together with the count.
    master_closed: Arc<AtomicBool>,
    slave_closed: Arc<AtomicBool>,
    master_readable: Arc<Source>,
    packet_pending: AtomicBool,
    echo_pending: AtomicBool,
}

impl PtyLink {
    fn new(
        master_closed: Arc<AtomicBool>,
        slave_closed: Arc<AtomicBool>,
        master_readable: Arc<Source>,
    ) -> Self {
        Self {
            state: RawSpinLock::new(PtyLinkState::creating()),
            master_closed,
            slave_closed,
            master_readable,
            packet_pending: AtomicBool::new(false),
            echo_pending: AtomicBool::new(false),
        }
    }

    fn end_closed(&self, master: bool) -> &AtomicBool {
        if master {
            &self.master_closed
        } else {
            &self.slave_closed
        }
    }

    pub(crate) fn bind(&self, instance: &Arc<PtsInstance>, index: u32) {
        self.state.lock_irqsave().slot = Some((Arc::downgrade(instance), index));
    }

    fn set_slave_locked(&self, locked: bool) {
        self.state.lock_irqsave().set_slave_locked(locked);
    }

    fn slave_locked(&self) -> bool {
        self.state.lock_irqsave().slave_locked()
    }
}

impl PacketModeControl for PtyLink {
    fn enabled(&self) -> bool {
        self.state.lock_irqsave().packet_enabled
    }

    fn set_enabled(&self, enabled: bool) {
        let mut state = self.state.lock_irqsave();
        if enabled && !state.packet_enabled {
            state.packet_status = 0;
        }
        state.packet_enabled = enabled;
    }

    fn read_status(&self) -> Option<u8> {
        let mut state = self.state.lock_irqsave();
        if !state.packet_enabled {
            return None;
        }
        Some(core::mem::take(&mut state.packet_status))
    }

    fn status_ready(&self) -> bool {
        let state = self.state.lock_irqsave();
        state.packet_enabled && state.packet_status != 0
    }
}

impl PtyLink {
    /// Queue control after the originating operation has committed. Never
    /// wake while holding the link or buffer locks: poll re-enters both.
    fn notify_packet(&self, flags: u32) {
        if flags == 0 {
            return;
        }
        let mut state = self.state.lock_irqsave();
        if !state.packet_enabled {
            return;
        }
        if flags & (TIOCPKT_DOSTOP | TIOCPKT_NOSTOP) != 0 {
            state.packet_status &= !((TIOCPKT_DOSTOP | TIOCPKT_NOSTOP) as u8);
        }
        state.packet_status |= flags as u8;
        self.packet_pending.store(true, Ordering::Release);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PtySide {
    Master,
    Slave,
}

#[derive(Clone)]
struct PtyEndpoint {
    link: Arc<PtyLink>,
    side: PtySide,
    peer_readable: Arc<Source>,
    self_writable: Arc<Source>,
    peer_writable: Arc<Source>,
    peer_closed: Arc<AtomicBool>,
}

impl PtyEndpoint {
    fn master(&self) -> bool {
        self.side == PtySide::Master
    }

    /// Matches Linux UNIX98 PTY write semantics (`drivers/tty/pty.c:415-416`
    /// `pty_common_install`, `pty.c:54-78` `pty_close`, and
    /// `drivers/tty/n_tty.c:2360` `n_tty_write`):
    /// - Closing the last master fd drops `master->count` to 0 and runs
    ///   `tty_vhangup(slave)`, so slave writes fail permanently with `EIO`.
    /// - Closing the last slave fd drops `slave->count` from 2 to 1 (the
    ///   master retains the initial link count) and does NOT `vhangup` the
    ///   master: master reports `POLLHUP` via `TTY_OTHER_CLOSED` while
    ///   continuing to buffer writes up to capacity so a later slave reopen
    ///   (`PtyLink::opening`) can drain them without spurious `EIO`.
    fn slave_peer_gone(&self) -> bool {
        !self.master() && self.peer_closed.load(Ordering::Acquire)
    }

    fn notify_packet(&self, flags: u32) {
        if self.side == PtySide::Slave {
            self.link.notify_packet(flags);
        }
    }
}

pub struct PtyReader {
    consumer: SharedConsumer,
    writer_closed: Arc<AtomicBool>,
    endpoint: PtyEndpoint,
}

impl PtyReader {
    fn new(
        consumer: SharedConsumer,
        writer_closed: Arc<AtomicBool>,
        endpoint: PtyEndpoint,
    ) -> Self {
        Self {
            consumer,
            writer_closed,
            endpoint,
        }
    }
}

impl Drop for PtyReader {
    fn drop(&mut self) {
        // The passive master owns a single reader. Waiting for the link's
        // last reference would leave an unpublished master pinned by devpts.
        if self.endpoint.master() && self.endpoint.link.abandon_master() {
            self.endpoint.peer_readable.notify_all(IoEvents::HUP);
        }
    }
}

impl TtyRead for PtyReader {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        let n = read_pty_buffer(&mut self.consumer.lock(), buf);
        if n > 0 {
            // Buffer space is released before waking any blocked peer writer.
            self.endpoint.peer_writable.notify(IoEvents::OUT);
        }
        n
    }

    fn discard_input(&mut self) -> crate::StarryResult<()> {
        self.consumer.lock().clear();
        self.endpoint.notify_packet(TIOCPKT_FLUSHREAD);
        self.endpoint.peer_writable.notify(IoEvents::OUT);
        Ok(())
    }

    fn closed(&self) -> bool {
        self.writer_closed.load(Ordering::Acquire)
    }
}

#[derive(Clone)]
pub struct PtyWriter {
    producer: Arc<RawSpinLock<Prod<Buffer>>>,
    consumer: SharedConsumer,
    endpoint: PtyEndpoint,
}

impl PtyWriter {
    fn new(buffer: Buffer, consumer: SharedConsumer, endpoint: PtyEndpoint) -> Self {
        Self {
            producer: Arc::new(RawSpinLock::new(Prod::new(buffer))),
            consumer,
            endpoint,
        }
    }
}

struct PtyTxWindow<'a> {
    producer: &'a mut Prod<Buffer>,
    room: usize,
    written: usize,
}

impl TxWindow for PtyTxWindow<'_> {
    fn room(&self) -> usize {
        self.room
    }

    fn append_exact(&mut self, bytes: &[u8]) {
        assert!(
            bytes.len() <= self.room,
            "PtyTxWindow::append_exact exceeded reserved room"
        );
        if bytes.is_empty() {
            return;
        }
        let pushed = write_pty_buffer(self.producer, bytes);
        assert_eq!(
            pushed,
            bytes.len(),
            "PTY producer failed to accept reserved bytes"
        );
        self.room -= pushed;
        self.written += pushed;
    }
}

impl TtyWrite for PtyWriter {
    fn opened(&self) -> crate::StarryResult<()> {
        self.endpoint.link.opening(self.endpoint.master())
    }

    fn closing(&self) {
        // Use the same count that publishes the peer's closed flag.
        // Match Linux `pty_close()` (`drivers/tty/pty.c:66-67`): wake both
        // `read_wait` and `write_wait` on the peer in BOTH directions.
        // - Master final close is permanent (`EIO` for slave writers; wake with
        //   `OUT|HUP` so all blocked slave writers exit with `EIO`).
        // - Slave final close publishes `TTY_OTHER_CLOSED` (`POLLHUP`) on the
        //   master while keeping master writable for a future slave reopen
        //   (`slave->count` stays 1 in Linux UNIX98 PTYs); waking `peer_writable`
        //   with `HUP` notifies TX-only poll/epoll observers immediately.
        if self.endpoint.link.closing(self.endpoint.master()) {
            self.endpoint
                .peer_readable
                .notify_all(IoEvents::IN | IoEvents::HUP);
            let tx_events = if self.endpoint.master() {
                IoEvents::OUT | IoEvents::HUP
            } else {
                IoEvents::HUP
            };
            self.endpoint.peer_writable.notify_all(tx_events);
        }
    }

    fn with_tx<R>(
        &self,
        _session: TxWriteSession,
        f: impl FnOnce(&mut dyn TxWindow) -> R,
    ) -> crate::StarryResult<R> {
        if self.endpoint.slave_peer_gone() {
            return Err(crate::StarryError::Io);
        }
        let (result, written) = {
            let mut producer = self.producer.lock();
            let room = producer.vacant_len().min(PTY_BUF_SIZE);
            let mut window = PtyTxWindow {
                producer: &mut producer,
                room,
                written: 0,
            };
            let result = f(&mut window);
            (result, window.written)
        };
        if written > 0 {
            // PTY bytes are committed before waking the peer reader.
            self.endpoint.peer_readable.notify(IoEvents::IN);
        }
        Ok(result)
    }

    fn poll_write(&self) -> bool {
        if self.endpoint.slave_peer_gone() {
            return true;
        }
        self.producer.lock().vacant_len() > 0
    }

    fn tx_poll_source(&self) -> Option<Arc<Source>> {
        Some(Arc::clone(&self.endpoint.self_writable))
    }

    fn peer_closed(&self) -> bool {
        self.endpoint.peer_closed.load(Ordering::Acquire)
    }

    fn notify_output_threshold_relaxed(&self) {
        // Disabling OPOST/ONLCR lowers the atomic newline requirement from
        // 2 bytes to 1 byte; notify any slave writer waiting for `\r\n`
        // room regardless of which end ran tcsetattr.
        let slave_tx = if self.endpoint.master() {
            &self.endpoint.peer_writable
        } else {
            &self.endpoint.self_writable
        };
        slave_tx.notify(IoEvents::OUT);
    }

    fn publish_pending(&self) {
        let link = &self.endpoint.link;
        let echo = link.echo_pending.swap(false, Ordering::AcqRel);
        if link.packet_pending.swap(false, Ordering::AcqRel) {
            link.master_readable.notify(IoEvents::IN | IoEvents::PRI);
        } else if echo {
            link.master_readable.notify(IoEvents::IN);
        }
    }

    fn discard_output(&self) -> crate::StarryResult<()> {
        {
            let _producer = self.producer.lock();
            self.consumer.lock().clear();
        }
        self.endpoint.notify_packet(TIOCPKT_FLUSHWRITE);
        // `Tty::ioctl` runs `discard_output` without holding `ldisc` and wakes
        // `tx_poll_source` once this lock scope has been released.
        Ok(())
    }

    fn packet_mode(&self) -> Option<&dyn PacketModeControl> {
        self.endpoint
            .master()
            .then_some(self.endpoint.link.as_ref())
    }

    fn set_pty_lock(&self, locked: bool) -> crate::StarryResult<()> {
        if !self.endpoint.master() {
            return Err(crate::StarryError::NotATty);
        }
        self.endpoint.link.set_slave_locked(locked);
        Ok(())
    }

    fn pty_lock(&self) -> crate::StarryResult<bool> {
        if !self.endpoint.master() {
            return Err(crate::StarryError::NotATty);
        }
        Ok(self.endpoint.link.slave_locked())
    }

    fn update_termios(
        &self,
        old: &Termios2,
        new: &Termios2,
        drain: bool,
        publish: &mut dyn FnMut(),
    ) -> crate::StarryResult<()> {
        if drain {
            self.drain()?;
        }
        self.termios_changed(old, new)?;
        publish();
        if self.endpoint.master() {
            // The peer input pump shares the published termios. This is task
            // context, after publication released its guard and without a
            // link, buffer or line-discipline lock that the waker can re-enter.
            // Leaving canonical mode must release an already-buffered line.
            self.endpoint.peer_readable.notify(IoEvents::IN);
        }
        let standard_flow = |term: &Termios2| {
            term.has_iflag(IXON)
                && term.special_char(VSTOP) == 0x13
                && term.special_char(VSTART) == 0x11
        };
        let mut flags = 0;
        if standard_flow(old) != standard_flow(new) {
            flags |= if standard_flow(new) {
                TIOCPKT_DOSTOP
            } else {
                TIOCPKT_NOSTOP
            };
        }
        if old.has_lflag(EXTPROC) || new.has_lflag(EXTPROC) {
            flags |= TIOCPKT_IOCTL;
        }
        self.endpoint.notify_packet(flags);
        Ok(())
    }
}

impl PtyLink {
    fn abandon_master(&self) -> bool {
        let mut state = self.state.lock_irqsave();
        let action = state.abandon_creation();
        if action == SlotAction::Keep {
            return false;
        }
        self.master_closed.store(true, Ordering::Release);
        drop(state);
        self.settle(action);
        true
    }

    /// Linux pty_open() clears TTY_OTHER_CLOSED on the peer, so an end that
    /// opens again stops reading as hung up from the other side.
    fn opening(&self, master: bool) -> crate::StarryResult<()> {
        let mut state = self.state.lock_irqsave();
        state.open(master)?;
        self.end_closed(master).store(false, Ordering::Release);
        Ok(())
    }

    fn closing(&self, master: bool) -> bool {
        let mut state = self.state.lock_irqsave();
        let action = state.close(master);
        let last = state.opens(master) == 0;
        if last {
            self.end_closed(master).store(true, Ordering::Release);
        }
        drop(state);
        self.settle(action);
        last
    }

    fn settle(&self, action: SlotAction) {
        if matches!(action, SlotAction::Keep) {
            return;
        }
        let mut state = self.state.lock_irqsave();
        let Some((instance, index)) = state.slot.clone() else {
            return;
        };
        let Some(instance) = instance.upgrade() else {
            state.slot = None;
            return;
        };
        match action {
            SlotAction::Keep => {}
            SlotAction::Hide => {
                instance.hide_slave(index);
                drop(state);
            }
            SlotAction::Release => {
                state.slot = None;
                drop(state);
                instance.release_slave(index);
            }
        }
    }
}

impl PtyLinkState {
    /// Linux pty_open() refuses a locked slave or one whose master is gone with `EIO`.
    fn open(&mut self, master: bool) -> crate::StarryResult<()> {
        if master {
            if self.master_closed {
                return Err(crate::StarryError::Io);
            }
            self.master_creating = false;
            self.master_opens += 1;
        } else {
            if self.slave_locked
                || self.master_closed
                || (self.master_opens == 0 && !self.master_creating)
            {
                return Err(crate::StarryError::Io);
            }
            self.slave_opens += 1;
        }
        Ok(())
    }
}

fn read_pty_buffer(consumer: &mut Cons<Buffer>, buf: &mut [u8]) -> usize {
    consumer.pop_slice(buf)
}

fn write_pty_buffer(producer: &mut Prod<Buffer>, buf: &[u8]) -> usize {
    producer.push_slice(buf)
}

fn build_pty_pair_configs() -> (
    TtyConfig<PtyReader, PtyWriter>,
    TtyConfig<PtyReader, PtyWriter>,
    Arc<PtyLink>,
) {
    let master_to_slave = Arc::new(HeapRb::new(PTY_BUF_SIZE));
    let slave_to_master = Arc::new(HeapRb::new(PTY_BUF_SIZE));
    let poll_rx_slave = Arc::new(Source::new());
    let poll_rx_master = Arc::new(Source::new());
    let poll_tx_slave = Arc::new(Source::new());
    let poll_tx_master = Arc::new(Source::new());
    // Each end's hangup flag is set by `PtyLink` when that end's last
    // descriptor closes; the peer reader observes it as POLLHUP / EOF.
    let master_closed = Arc::new(AtomicBool::new(false));
    let slave_closed = Arc::new(AtomicBool::new(false));
    let master_to_slave_consumer = Arc::new(RawSpinLock::new(Cons::new(master_to_slave.clone())));
    let slave_to_master_consumer = Arc::new(RawSpinLock::new(Cons::new(slave_to_master.clone())));

    let link = Arc::new(PtyLink::new(
        master_closed.clone(),
        slave_closed.clone(),
        poll_rx_master.clone(),
    ));
    let master_endpoint = PtyEndpoint {
        link: link.clone(),
        side: PtySide::Master,
        peer_readable: poll_rx_slave.clone(),
        self_writable: poll_tx_master.clone(),
        peer_writable: poll_tx_slave.clone(),
        peer_closed: slave_closed.clone(),
    };
    let slave_endpoint = PtyEndpoint {
        link: link.clone(),
        side: PtySide::Slave,
        peer_readable: poll_rx_master.clone(),
        self_writable: poll_tx_slave.clone(),
        peer_writable: poll_tx_master,
        peer_closed: master_closed.clone(),
    };

    let master_cfg = TtyConfig {
        reader: PtyReader::new(
            slave_to_master_consumer.clone(),
            slave_closed,
            master_endpoint.clone(),
        ),
        writer: PtyWriter::new(
            master_to_slave.clone(),
            master_to_slave_consumer.clone(),
            master_endpoint,
        ),
        process_mode: ProcessMode::Passive(poll_rx_master),
    };

    let slave_cfg = TtyConfig {
        reader: PtyReader::new(
            master_to_slave_consumer,
            master_closed,
            slave_endpoint.clone(),
        ),
        writer: PtyWriter::new(slave_to_master, slave_to_master_consumer, slave_endpoint),
        process_mode: ProcessMode::InterruptDriven {
            input: poll_rx_slave,
            // Share the slave TX Source with the line-discipline worker so
            // queued echo bytes resume draining as soon as master reads space.
            output: Some(poll_tx_slave),
        },
    };

    (master_cfg, slave_cfg, link)
}

#[cfg(all(test, not(axtest)))]
pub(super) fn build_pty_pair_configs_for_test() -> (
    TtyConfig<PtyReader, PtyWriter>,
    TtyConfig<PtyReader, PtyWriter>,
    Arc<PtyLink>,
) {
    build_pty_pair_configs()
}

#[cfg(all(test, not(axtest)))]
impl PtyLink {
    pub(super) fn set_slave_locked_for_test(&self, locked: bool) {
        self.set_slave_locked(locked);
    }
}

pub(crate) fn create_pty_pair() -> (Arc<PtyDriver>, Arc<PtyDriver>, Arc<PtyLink>) {
    let (master_cfg, slave_cfg, link) = build_pty_pair_configs();
    let terminal = Arc::new(Terminal::default());
    let master = Tty::new(terminal.clone(), super::TtyOrigin::Pty, master_cfg);
    let slave = Tty::new(terminal, super::TtyOrigin::Pty, slave_cfg);
    (master, slave, link)
}

#[cfg(all(test, not(axtest)))]
fn pty_preserves_mouse_escape_reports_for_test() -> bool {
    let buffer = Arc::new(HeapRb::new(PTY_BUF_SIZE));
    let mut producer = Prod::new(buffer.clone());
    let mut consumer = Cons::new(buffer);
    let report = b"\x1b[<0;1;1M";

    if write_pty_buffer(&mut producer, report) != report.len() {
        return false;
    }

    let mut buf = [0; 16];
    let read = read_pty_buffer(&mut consumer, &mut buf);
    &buf[..read] == report
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicBool, Ordering};

    use super::{PtyLink, PtyLinkState, SlotAction, TxWriteSession};

    use crate::task::future::FlagWaker;

    #[test]
    fn pty_preserves_mouse_escape_reports() {
        assert!(super::pty_preserves_mouse_escape_reports_for_test());
    }

    #[test]
    fn slave_interrupt_mode_shares_tx_poll_source_and_wakes_on_master_drain() {
        use axpoll::{IoEvents, Role};
        use crate::pseudofs::dev::tty::{ProcessMode, TtyRead, TtyWrite};

        let (mut master_cfg, slave_cfg, _link) = super::build_pty_pair_configs();
        let slave_tx = slave_cfg
            .writer
            .tx_poll_source()
            .expect("slave PTY must expose a TX Source");
        let output_source = match &slave_cfg.process_mode {
            ProcessMode::InterruptDriven { output, .. } => output
                .as_ref()
                .expect("slave PTY line discipline must wire the TX output Source"),
            ProcessMode::Passive(_) => panic!("slave PTY must be InterruptDriven"),
        };
        assert!(
            Arc::ptr_eq(&slave_tx, output_source),
            "slave line discipline must share the exact same TX Source as PtyWriter"
        );

        // Fill slave->master completely so subsequent echo writes experience backpressure.
        let filler = alloc::vec![b'F'; super::PTY_BUF_SIZE];
        assert_eq!(
            slave_cfg
                .writer
                .try_write_echo(TxWriteSession::ANY, &filler)
                .unwrap(),
            super::PTY_BUF_SIZE
        );
        assert_eq!(
            slave_cfg
                .writer
                .try_write_echo(TxWriteSession::ANY, b"ECHO")
                .unwrap(),
            0
        );

        // Register both an exclusive consumer (like the ldisc worker) and a shared
        // observer (like poll/epoll or a blocked user writer) on the shared TX source.
        let worker_flag = Arc::new(FlagWaker(AtomicBool::new(false)));
        let worker_waker = Arc::new(core::task::Waker::from(worker_flag.clone()));
        let _worker_sub = output_source
            .subscribe(IoEvents::OUT, Role::Consumer, worker_waker)
            .unwrap();

        let user_flag = Arc::new(FlagWaker(AtomicBool::new(false)));
        let user_waker = Arc::new(core::task::Waker::from(user_flag.clone()));
        let _user_sub = slave_tx
            .subscribe(IoEvents::OUT, Role::Shared, user_waker)
            .unwrap();

        assert!(!worker_flag.0.load(Ordering::Acquire));
        assert!(!user_flag.0.load(Ordering::Acquire));

        // Master draining output must wake both the ldisc echo worker and user observers.
        let mut sink = [0u8; 64];
        assert_eq!(master_cfg.reader.read(&mut sink), sink.len());
        assert!(worker_flag.0.load(Ordering::Acquire));
        assert!(user_flag.0.load(Ordering::Acquire));
        assert_eq!(
            slave_cfg
                .writer
                .try_write_echo(TxWriteSession::ANY, b"ECHO")
                .unwrap(),
            4
        );
    }

    /// The orders that matter are the ones an open and the master's close can
    /// take against each other; the index may only go back when neither end
    /// can still reach the pty.
    #[test]
    fn a_slave_open_before_the_master_close_keeps_the_index() {
        let mut state = PtyLinkState::default();
        state.open(true).unwrap();
        state.open(false).unwrap();
        assert_eq!(state.close(true), SlotAction::Hide);
        assert_eq!(state.close(false), SlotAction::Release);
    }

    #[test]
    fn a_slave_opened_while_the_master_is_being_created_is_allowed() {
        let mut state = PtyLinkState::creating();
        state.set_slave_locked(false);
        state.open(false).unwrap();
        state.open(true).unwrap();
        assert_eq!(state.close(true), SlotAction::Hide);
        assert_eq!(state.close(false), SlotAction::Release);
    }

    #[test]
    fn a_creation_whose_master_never_opens_returns_the_index() {
        let mut state = PtyLinkState::creating();
        state.set_slave_locked(false);
        assert_eq!(state.abandon_creation(), SlotAction::Release);
        assert!(state.open(false).is_err());
    }

    #[test]
    fn an_abandoned_creation_keeps_the_index_for_a_slave_that_is_open() {
        let mut state = PtyLinkState::creating();
        state.set_slave_locked(false);
        state.open(false).unwrap();
        assert_eq!(state.abandon_creation(), SlotAction::Hide);
        assert_eq!(state.close(false), SlotAction::Release);
    }

    #[test]
    fn abandoning_after_the_master_opened_changes_nothing() {
        let mut state = PtyLinkState::creating();
        state.open(true).unwrap();
        assert_eq!(state.abandon_creation(), SlotAction::Keep);
        assert_eq!(state.close(true), SlotAction::Release);
    }

    fn link() -> PtyLink {
        PtyLink::new(
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(axpoll::Source::new()),
        )
    }

    #[test]
    fn a_slave_reopened_while_the_master_stays_open_is_no_longer_hung_up() {
        let link = link();
        link.opening(true).unwrap();
        link.set_slave_locked(false);
        link.opening(false).unwrap();
        link.closing(false);
        assert!(link.slave_closed.load(Ordering::Acquire));
        link.opening(false).unwrap();
        assert!(!link.slave_closed.load(Ordering::Acquire));
    }

    #[test]
    fn the_hangup_follows_the_last_descriptor_of_an_end() {
        let link = link();
        link.opening(true).unwrap();
        link.set_slave_locked(false);
        link.opening(false).unwrap();
        link.opening(false).unwrap();
        link.closing(false);
        assert!(!link.slave_closed.load(Ordering::Acquire));
        link.closing(false);
        assert!(link.slave_closed.load(Ordering::Acquire));
    }

    #[test]
    fn a_newly_created_pty_locks_its_slave_until_unlocked() {
        let link = link();
        assert!(link.slave_locked());
        link.opening(true).unwrap();
        assert!(matches!(link.opening(false), Err(crate::StarryError::Io)));

        link.set_slave_locked(false);
        assert!(!link.slave_locked());
        link.opening(false).unwrap();

        link.set_slave_locked(true);
        assert!(link.slave_locked());
        assert!(matches!(link.opening(false), Err(crate::StarryError::Io)));

        link.closing(false);
        assert!(link.slave_closed.load(Ordering::Acquire));
    }

    #[test]
    fn a_slave_open_after_the_master_close_is_refused() {
        let mut state = PtyLinkState::default();
        state.open(true).unwrap();
        assert_eq!(state.close(true), SlotAction::Release);
        assert!(state.open(false).is_err());
        assert!(state.open(true).is_err());
    }

    #[test]
    fn the_index_returns_only_after_the_last_open_of_each_end() {
        let mut state = PtyLinkState::default();
        state.open(true).unwrap();
        state.open(false).unwrap();
        state.open(false).unwrap();
        assert_eq!(state.close(false), SlotAction::Keep);
        assert_eq!(state.close(true), SlotAction::Hide);
        assert_eq!(state.close(false), SlotAction::Release);
    }

    #[test]
    fn a_master_that_outlives_its_slave_keeps_the_index() {
        let mut state = PtyLinkState::default();
        state.open(true).unwrap();
        state.open(false).unwrap();
        assert_eq!(state.close(false), SlotAction::Keep);
        assert_eq!(state.close(true), SlotAction::Release);
    }

    #[test]
    fn slave_final_close_wakes_master_tx_observers_and_preserves_reopen() {
        use core::task::Waker;

        use axpoll::{IoEvents, Role};

        use super::{
            PTY_BUF_SIZE, build_pty_pair_configs,
            super::terminal::ldisc::{TtyRead, TtyWrite, write_tty_output},
        };

        let (master_cfg, mut slave_cfg, link) = build_pty_pair_configs();
        master_cfg.writer.opened().unwrap();
        link.set_slave_locked(false);
        slave_cfg.writer.opened().unwrap();

        let master_tx = master_cfg.writer.tx_poll_source().unwrap();
        let flag = Arc::new(FlagWaker(AtomicBool::new(false)));
        let waker = Arc::new(Waker::from(flag.clone()));
        let _sub = master_tx
            .subscribe(IoEvents::OUT | IoEvents::HUP, Role::Shared, waker.clone())
            .unwrap();

        // Final slave close wakes master TX observers with HUP (matching Linux
        // `pty_close()` line 67) while preserving master buffering until reopen.
        slave_cfg.writer.closing();
        assert!(flag.0.load(Ordering::Acquire));
        assert!(master_cfg.writer.peer_closed());
        assert!(master_cfg.writer.poll_write());
        assert_eq!(
            write_tty_output(&master_cfg.writer, None, b"HI").unwrap(),
            2
        );

        // Reopening the slave clears `peer_closed` and delivers buffered input.
        slave_cfg.writer.opened().unwrap();
        assert!(!master_cfg.writer.peer_closed());
        let mut buf = [0u8; 8];
        assert_eq!(slave_cfg.reader.read(&mut buf), 2);
        assert_eq!(&buf[..2], b"HI");

        // Even when master->slave buffer is completely full, slave close wakes
        // master TX observers with HUP and returns WouldBlock (not EIO).
        let filler = alloc::vec![b'x'; PTY_BUF_SIZE];
        assert_eq!(
            write_tty_output(&master_cfg.writer, None, &filler).unwrap(),
            PTY_BUF_SIZE
        );
        assert!(!master_cfg.writer.poll_write());
        flag.0.store(false, Ordering::Release);
        let _sub2 = master_tx
            .subscribe(IoEvents::OUT | IoEvents::HUP, Role::Shared, waker)
            .unwrap();

        slave_cfg.writer.closing();
        assert!(flag.0.load(Ordering::Acquire));
        assert!(master_cfg.writer.peer_closed());
        assert!(!master_cfg.writer.poll_write());
        assert!(matches!(
            write_tty_output(&master_cfg.writer, None, b"y"),
            Err(crate::StarryError::WouldBlock)
        ));
    }

    #[test]
    fn a_pty_whose_slave_never_opened_frees_the_index() {
        let mut state = PtyLinkState::default();
        state.open(true).unwrap();
        assert_eq!(state.close(true), SlotAction::Release);
    }
}

#[cfg(all(test, axtest))]
mod lifecycle_tests {
    use alloc::sync::Arc;
    use core::task::Waker;

    use axpoll::{IoEvents, Query, Readiness, Role};

    use crate::device::{DeviceDriver, DeviceOpen};

    #[axtest::axtest]
    fn slave_hangup_is_reversible_but_master_close_retires_the_pump() {
        let (master, slave, link) = super::create_pty_pair();
        let master_open = DeviceOpen::new(master.clone(), false).unwrap();
        link.set_slave_locked(false);
        let slave_open = DeviceOpen::new(slave.clone(), false).unwrap();
        let mut leases = axpoll::Subscriptions::default();
        for _ in 0..2 {
            let mut q = Query::observe(
                IoEvents::empty(),
                Role::ExclusiveObserver,
                false,
                Arc::new(Waker::noop().clone()),
                &mut leases,
            );
            assert!(!master.poll_ready(&mut q).contains(IoEvents::HUP));
            q.finish().unwrap();
        }
        drop(slave_open);
        assert_eq!(leases.iter().count(), 2);
        assert!(leases.iter().all(|lease| lease.was_notified()));
        let input = IoEvents::HUP | IoEvents::IN;
        assert_eq!(master.readiness() & input, IoEvents::HUP);
        let reopened = DeviceOpen::new(slave.clone(), false).unwrap();
        assert!((master.readiness() & input).is_empty());
        drop(leases);
        assert_eq!(master.write_at(b"x\n", 0).unwrap(), 2);

        // The slave stays open. After the master goes away only the worker
        // owns its input source; final release proves it left the wait.
        let input = Arc::downgrade(&master.writer.endpoint.peer_readable);
        drop(master_open);
        drop(master);
        let deadline = ax_time::monotonic_time_nanos() + 2_000_000_000;
        while input.strong_count() != 0 {
            assert!(
                ax_time::monotonic_time_nanos() < deadline,
                "PTY worker retained its input"
            );
            crate::task::yield_now();
        }
        assert!(slave.readiness().contains(IoEvents::HUP | IoEvents::IN));
        let mut data = [0; 2];
        assert_eq!(slave.read_at(&mut data, 0).unwrap(), 2);
        assert_eq!(&data, b"x\n");
        assert_eq!(slave.read_at(&mut data, 0).unwrap(), 0);
        drop(reopened);
    }
}
