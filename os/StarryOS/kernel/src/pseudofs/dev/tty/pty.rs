use alloc::sync::{Arc, Weak};
use core::sync::atomic::{AtomicBool, Ordering};

use axpoll::IoEvents;
use axpoll_set::PollSet;
use ringbuf::{
    Cons, HeapRb, Prod,
    traits::{Consumer, Observer, Producer},
};

use super::{
    PtsInstance, Tty,
    terminal::{
        Terminal,
        ldisc::{ProcessMode, TtyConfig, TtyRead, TtyWrite},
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
    slot: Option<(Weak<PtsInstance>, u32)>,
}

impl PtyLinkState {
    fn creating() -> Self {
        Self {
            master_creating: true,
            ..Self::default()
        }
    }

    /// Linux pty_open() refuses a slave whose master is gone with `EIO`.
    fn open(&mut self, master: bool) -> crate::StarryResult<()> {
        if master {
            self.master_creating = false;
            self.master_opens += 1;
        } else {
            if self.master_closed || (self.master_opens == 0 && !self.master_creating) {
                return Err(crate::StarryError::Io);
            }
            self.slave_opens += 1;
        }
        Ok(())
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
}

impl Drop for PtyLink {
    /// Both writers hold the link, and the line discipline holds a copy of one
    /// of them, so this is the first point at which nothing can open the pty
    /// again: a creation whose master never opened gives its index back here.
    fn drop(&mut self) {
        let mut state = self.state.lock_irqsave();
        let action = state.abandon_creation();
        let Some((instance, index)) = state.slot.clone() else {
            return;
        };
        let Some(instance) = instance.upgrade() else {
            return;
        };
        match action {
            SlotAction::Keep => {}
            SlotAction::Hide => instance.hide_slave(index),
            SlotAction::Release => {
                drop(state);
                instance.release_slave(index);
            }
        }
    }
}

impl PtyLink {
    fn new(master_closed: Arc<AtomicBool>, slave_closed: Arc<AtomicBool>) -> Self {
        Self {
            state: RawSpinLock::new(PtyLinkState::creating()),
            master_closed,
            slave_closed,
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

    /// Linux pty_open() clears TTY_OTHER_CLOSED on the peer, so an end that
    /// opens again stops reading as hung up from the other side.
    fn opening(&self, master: bool) -> crate::StarryResult<()> {
        let mut state = self.state.lock_irqsave();
        state.open(master)?;
        self.end_closed(master).store(false, Ordering::Release);
        Ok(())
    }

    fn closing(&self, master: bool) {
        let mut state = self.state.lock_irqsave();
        let action = state.close(master);
        if state.opens(master) == 0 {
            self.end_closed(master).store(true, Ordering::Release);
        }
        drop(state);
        self.settle(action);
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
            SlotAction::Hide => instance.hide_slave(index),
            SlotAction::Release => {
                state.slot = None;
                drop(state);
                instance.release_slave(index);
            }
        }
    }
}

pub struct PtyReader {
    consumer: SharedConsumer,
    writer_closed: Arc<AtomicBool>,
    poll_tx_peer: Arc<PollSet>,
}

impl PtyReader {
    pub fn new(
        consumer: SharedConsumer,
        writer_closed: Arc<AtomicBool>,
        poll_tx_peer: Arc<PollSet>,
    ) -> Self {
        Self {
            consumer,
            writer_closed,
            poll_tx_peer,
        }
    }
}

impl TtyRead for PtyReader {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        let read = read_pty_buffer(&mut self.consumer.lock(), buf);
        if read > 0 {
            // Buffer space is visible in the ring buffer before waking writers.
            unsafe { self.poll_tx_peer.wake(IoEvents::OUT) };
        }
        read
    }

    fn discard_input(&mut self) -> crate::StarryResult<()> {
        let cleared = self.consumer.lock().clear();
        if cleared > 0 {
            unsafe { self.poll_tx_peer.wake(IoEvents::OUT) };
        }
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
    poll_rx_peer: Arc<PollSet>,
    poll_tx: Arc<PollSet>,
    poll_tx_peer: Arc<PollSet>,
    master_closed: Arc<AtomicBool>,
    link: Arc<PtyLink>,
    master: bool,
}

struct PtyWriterInit {
    buffer: Buffer,
    consumer: SharedConsumer,
    poll_rx_peer: Arc<PollSet>,
    poll_tx: Arc<PollSet>,
    poll_tx_peer: Arc<PollSet>,
    master_closed: Arc<AtomicBool>,
    link: Arc<PtyLink>,
    master: bool,
}

impl PtyWriter {
    fn new(init: PtyWriterInit) -> Self {
        Self {
            producer: Arc::new(RawSpinLock::new(Prod::new(init.buffer))),
            consumer: init.consumer,
            poll_rx_peer: init.poll_rx_peer,
            poll_tx: init.poll_tx,
            poll_tx_peer: init.poll_tx_peer,
            master_closed: init.master_closed,
            link: init.link,
            master: init.master,
        }
    }

    fn slave_hung_up(&self) -> bool {
        !self.master && self.master_closed.load(Ordering::Acquire)
    }
}

/// Pushes as many input bytes from `buf` into `producer` as fit without
/// splitting an `\n` -> `\r\n` expansion across a partial write.
/// Returns `(input_bytes_consumed, raw_bytes_pushed)`.
fn push_pty_user_bytes(producer: &mut Prod<Buffer>, buf: &[u8], translate_nl: bool) -> (usize, usize) {
    if !translate_nl {
        let written = producer.push_slice(buf);
        return (written, written);
    }

    let mut consumed = 0;
    let mut pushed = 0;
    while consumed < buf.len() {
        let rest = &buf[consumed..];
        let next_nl = rest.iter().position(|&b| b == b'\n');
        let plain_len = next_nl.unwrap_or(rest.len());
        if plain_len > 0 {
            let n = producer.push_slice(&rest[..plain_len]);
            consumed += n;
            pushed += n;
            if n < plain_len {
                break;
            }
        }
        if next_nl.is_some() {
            if producer.vacant_len() < 2 {
                break;
            }
            let n = producer.push_slice(b"\r\n");
            debug_assert_eq!(n, 2);
            consumed += 1;
            pushed += n;
        }
    }
    (consumed, pushed)
}

impl TtyWrite for PtyWriter {
    fn opened(&self) -> crate::StarryResult<()> {
        self.link.opening(self.master)
    }

    fn closing(&self) {
        self.link.closing(self.master);
    }

    fn write(&self, buf: &[u8]) {
        let read = self.try_write(buf);
        if read < buf.len() {
            warn!("Discarding {} bytes written to pty", buf.len() - read);
        }
    }

    fn try_write(&self, buf: &[u8]) -> usize {
        let read = write_pty_buffer(&mut self.producer.lock(), buf);
        // PTY bytes are committed before waking the peer reader.
        unsafe { self.poll_rx_peer.wake(IoEvents::IN) };
        read
    }

    fn write_user(&self, buf: &[u8], translate_nl: bool) -> crate::StarryResult<usize> {
        if self.slave_hung_up() {
            return Err(crate::StarryError::Io);
        }
        if buf.is_empty() {
            return Ok(0);
        }
        let (consumed, pushed) = {
            let mut producer = self.producer.lock();
            push_pty_user_bytes(&mut producer, buf, translate_nl)
        };
        if pushed > 0 {
            // PTY bytes are committed before waking the peer reader.
            unsafe { self.poll_rx_peer.wake(IoEvents::IN) };
        }
        if consumed > 0 {
            Ok(consumed)
        } else {
            Err(crate::StarryError::WouldBlock)
        }
    }

    fn can_write(&self) -> bool {
        self.slave_hung_up() || self.producer.lock().vacant_len() >= 1
    }

    fn tx_poll_source(&self) -> Option<&PollSet> {
        Some(&self.poll_tx)
    }

    fn discard_output(&self) -> crate::StarryResult<()> {
        let cleared = {
            let _producer = self.producer.lock();
            self.consumer.lock().clear()
        };
        if cleared > 0 {
            unsafe { self.poll_tx.wake(IoEvents::OUT) };
        }
        Ok(())
    }

    fn close(&self) {
        // `closing()` already published the hangup under the link lock; wake
        // every blocked peer reader/writer so none stay parked after hangup.
        unsafe { self.poll_rx_peer.wake_all(IoEvents::IN) };
        unsafe { self.poll_tx_peer.wake_all(IoEvents::OUT) };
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
        if self.master {
            // The master shares `Terminal::termios` with the slave's
            // interrupt-driven line discipline; wake its input pump so a
            // canonical -> non-canonical update flushes any buffered line.
            unsafe { self.poll_rx_peer.wake(IoEvents::IN) };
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

pub(crate) fn create_pty_pair() -> (Arc<PtyDriver>, Arc<PtyDriver>, Arc<PtyLink>) {
    let master_to_slave = Arc::new(HeapRb::new(PTY_BUF_SIZE));
    let slave_to_master = Arc::new(HeapRb::new(PTY_BUF_SIZE));
    let poll_rx_slave = Arc::new(PollSet::new());
    let poll_rx_master = Arc::new(PollSet::new());
    let poll_tx_slave = Arc::new(PollSet::new());
    let poll_tx_master = Arc::new(PollSet::new());
    // Each end's hangup flag is set by `PtyLink` when that end's last
    // descriptor closes; the peer reader observes it as POLLHUP / EOF.
    let master_closed = Arc::new(AtomicBool::new(false));
    let slave_closed = Arc::new(AtomicBool::new(false));
    let master_to_slave_consumer = Arc::new(RawSpinLock::new(Cons::new(master_to_slave.clone())));
    let slave_to_master_consumer = Arc::new(RawSpinLock::new(Cons::new(slave_to_master.clone())));

    let terminal = Arc::new(Terminal::default());
    let link = Arc::new(PtyLink::new(master_closed.clone(), slave_closed.clone()));

    let master = Tty::new(
        terminal.clone(),
        super::TtyOrigin::Pty,
        TtyConfig {
            reader: PtyReader::new(
                slave_to_master_consumer.clone(),
                slave_closed.clone(),
                poll_tx_slave.clone(),
            ),
            writer: PtyWriter::new(PtyWriterInit {
                buffer: master_to_slave.clone(),
                consumer: master_to_slave_consumer.clone(),
                poll_rx_peer: poll_rx_slave.clone(),
                poll_tx: poll_tx_master.clone(),
                poll_tx_peer: poll_tx_slave.clone(),
                master_closed: master_closed.clone(),
                link: link.clone(),
                master: true,
            }),
            process_mode: ProcessMode::Passive(poll_rx_master.clone()),
        },
    );

    let slave = Tty::new(
        terminal,
        super::TtyOrigin::Pty,
        TtyConfig {
            reader: PtyReader::new(
                master_to_slave_consumer,
                master_closed.clone(),
                poll_tx_master.clone(),
            ),
            writer: PtyWriter::new(PtyWriterInit {
                buffer: slave_to_master,
                consumer: slave_to_master_consumer,
                poll_rx_peer: poll_rx_master,
                poll_tx: poll_tx_slave.clone(),
                poll_tx_peer: poll_tx_master,
                master_closed,
                link: link.clone(),
                master: false,
            }),
            process_mode: ProcessMode::InterruptDriven {
                input: poll_rx_slave,
                output: None,
            },
        },
    );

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

    use super::{PtyLink, PtyLinkState, SlotAction};

    #[test]
    fn pty_preserves_mouse_escape_reports() {
        assert!(super::pty_preserves_mouse_escape_reports_for_test());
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
        state.open(false).unwrap();
        state.open(true).unwrap();
        assert_eq!(state.close(true), SlotAction::Hide);
        assert_eq!(state.close(false), SlotAction::Release);
    }

    #[test]
    fn a_creation_whose_master_never_opens_returns_the_index() {
        let mut state = PtyLinkState::creating();
        assert_eq!(state.abandon_creation(), SlotAction::Release);
        assert!(state.open(false).is_err());
    }

    #[test]
    fn an_abandoned_creation_keeps_the_index_for_a_slave_that_is_open() {
        let mut state = PtyLinkState::creating();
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
        )
    }

    #[test]
    fn a_slave_reopened_while_the_master_stays_open_is_no_longer_hung_up() {
        let link = link();
        link.opening(true).unwrap();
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
        link.opening(false).unwrap();
        link.opening(false).unwrap();
        link.closing(false);
        assert!(!link.slave_closed.load(Ordering::Acquire));
        link.closing(false);
        assert!(link.slave_closed.load(Ordering::Acquire));
    }

    #[test]
    fn a_slave_open_after_the_master_close_is_refused() {
        let mut state = PtyLinkState::default();
        state.open(true).unwrap();
        assert_eq!(state.close(true), SlotAction::Release);
        assert!(state.open(false).is_err());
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
    fn a_pty_whose_slave_never_opened_frees_the_index() {
        let mut state = PtyLinkState::default();
        state.open(true).unwrap();
        assert_eq!(state.close(true), SlotAction::Release);
    }

    #[test]
    fn onlcr_write_never_splits_crlf_when_one_byte_remains() {
        let buffer = Arc::new(ringbuf::HeapRb::new(super::PTY_BUF_SIZE));
        let mut producer = ringbuf::Prod::new(buffer.clone());
        let mut consumer = ringbuf::Cons::new(buffer);
        // Fill all but 1 byte of the ring buffer.
        let prefix = alloc::vec![b'x'; super::PTY_BUF_SIZE - 1];
        assert_eq!(super::push_pty_user_bytes(&mut producer, &prefix, true), (prefix.len(), prefix.len()));

        // A single '\n' requires 2 bytes ("\r\n"), so it must not push an orphan '\r'.
        assert_eq!(super::push_pty_user_bytes(&mut producer, b"\n", true), (0, 0));

        // Drain 1 byte so 2 bytes are free, then '\n' commits atomically as "\r\n".
        let mut one = [0u8; 1];
        assert_eq!(super::read_pty_buffer(&mut consumer, &mut one), 1);
        assert_eq!(super::push_pty_user_bytes(&mut producer, b"\n", true), (1, 2));

        let mut tail = alloc::vec![0u8; super::PTY_BUF_SIZE];
        let n = super::read_pty_buffer(&mut consumer, &mut tail);
        assert_eq!(n, super::PTY_BUF_SIZE);
        assert_eq!(&tail[n - 2..n], b"\r\n");
    }

    #[test]
    fn pty_writer_backpressure_and_hangup_semantics() {
        use axpoll_set::PollSet;

        use super::{
            PTY_BUF_SIZE, PtyLink, PtyReader, PtyWriter, PtyWriterInit, RawSpinLock, TtyRead,
            TtyWrite,
        };
        use crate::StarryError;

        let buffer = Arc::new(ringbuf::HeapRb::new(PTY_BUF_SIZE));
        let consumer = Arc::new(RawSpinLock::new(ringbuf::Cons::new(buffer.clone())));
        let poll_rx = Arc::new(PollSet::new());
        let poll_tx = Arc::new(PollSet::new());
        let poll_tx_peer = Arc::new(PollSet::new());
        let master_closed = Arc::new(AtomicBool::new(false));
        let slave_closed = Arc::new(AtomicBool::new(false));
        let link = Arc::new(PtyLink::new(master_closed.clone(), slave_closed.clone()));

        let mut reader = PtyReader::new(consumer.clone(), slave_closed, poll_tx.clone());
        let slave_writer = PtyWriter::new(PtyWriterInit {
            buffer,
            consumer,
            poll_rx_peer: poll_rx,
            poll_tx,
            poll_tx_peer,
            master_closed: master_closed.clone(),
            link,
            master: false,
        });

        let payload = alloc::vec![b'a'; PTY_BUF_SIZE + 128];
        assert_eq!(
            slave_writer.write_user(&payload, false).unwrap(),
            PTY_BUF_SIZE
        );
        assert!(!slave_writer.can_write());
        assert!(matches!(
            slave_writer.write_user(b"b", false),
            Err(StarryError::WouldBlock)
        ));

        // Matches Linux `n_tty_poll`: POLLOUT is ready as soon as 1 byte is free,
        // even though ONLCR `\n` still waits for 2 bytes in `write_user`.
        let mut one = [0u8; 1];
        assert_eq!(reader.read(&mut one), 1);
        assert!(slave_writer.can_write());
        assert!(matches!(
            slave_writer.write_user(b"\n", true),
            Err(StarryError::WouldBlock)
        ));

        let mut drained = [0u8; 64];
        assert_eq!(reader.read(&mut drained), 64);
        assert!(slave_writer.can_write());
        assert_eq!(slave_writer.write_user(b"bc", false).unwrap(), 2);

        // Master hangup makes slave writes (including empty writes) fail with EIO.
        master_closed.store(true, Ordering::Release);
        assert!(slave_writer.can_write());
        assert!(matches!(
            slave_writer.write_user(b"z", false),
            Err(StarryError::Io)
        ));
        assert!(matches!(
            slave_writer.write_user(b"", false),
            Err(StarryError::Io)
        ));
    }
}
