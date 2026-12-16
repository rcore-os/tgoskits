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
        ldisc::{
            ProcessMode, TtyConfig, TtyRead, TtyWrite, output_min_write_room,
            translate_output_prefix,
        },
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

pub struct PtyWriterConfig {
    pub buffer: Buffer,
    pub consumer: SharedConsumer,
    pub poll_rx_peer: Arc<PollSet>,
    pub poll_tx_self: Arc<PollSet>,
    pub poll_tx_peer: Arc<PollSet>,
    pub peer_closed: Arc<AtomicBool>,
    pub link: Arc<PtyLink>,
    pub master: bool,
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
        let n = read_pty_buffer(&mut self.consumer.lock(), buf);
        if n > 0 {
            // Buffer space is released before waking any blocked peer writer.
            unsafe { self.poll_tx_peer.wake(IoEvents::OUT) };
        }
        n
    }

    fn discard_input(&mut self) -> crate::StarryResult<()> {
        self.consumer.lock().clear();
        unsafe { self.poll_tx_peer.wake(IoEvents::OUT) };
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
    poll_tx_self: Arc<PollSet>,
    poll_tx_peer: Arc<PollSet>,
    peer_closed: Arc<AtomicBool>,
    link: Arc<PtyLink>,
    master: bool,
}

impl PtyWriter {
    pub fn new(cfg: PtyWriterConfig) -> Self {
        Self {
            producer: Arc::new(RawSpinLock::new(Prod::new(cfg.buffer))),
            consumer: cfg.consumer,
            poll_rx_peer: cfg.poll_rx_peer,
            poll_tx_self: cfg.poll_tx_self,
            poll_tx_peer: cfg.poll_tx_peer,
            peer_closed: cfg.peer_closed,
            link: cfg.link,
            master: cfg.master,
        }
    }

    fn slave_peer_gone(&self) -> bool {
        !self.master && self.peer_closed.load(Ordering::Acquire)
    }
}

impl TtyWrite for PtyWriter {
    fn opened(&self) -> crate::StarryResult<()> {
        self.link.opening(self.master)
    }

    fn closing(&self) {
        self.link.closing(self.master);
    }

    fn try_write(&self, buf: &[u8]) -> usize {
        let written = write_pty_buffer(&mut self.producer.lock(), buf);
        if written > 0 {
            // PTY bytes are committed before waking the peer reader.
            unsafe { self.poll_rx_peer.wake(IoEvents::IN) };
        }
        written
    }

    fn write_user(&self, term: Option<&Termios2>, buf: &[u8]) -> crate::StarryResult<usize> {
        if self.slave_peer_gone() {
            return Err(crate::StarryError::Io);
        }
        if buf.is_empty() {
            return Ok(0);
        }

        let (consumed, remaining) = {
            let mut producer = self.producer.lock();
            let room = producer.vacant_len();
            let consumed = translate_output_prefix(term, buf, room, |chunk| {
                let _ = write_pty_buffer(&mut producer, chunk);
            });
            (consumed, producer.vacant_len())
        };

        if consumed == 0 {
            return Err(crate::StarryError::WouldBlock);
        }
        unsafe { self.poll_rx_peer.wake(IoEvents::IN) };
        let min_ready = term.map_or(1, output_min_write_room);
        if remaining >= min_ready {
            // Relay remaining TX capacity to the next exclusive waiter so a
            // short write cannot strand another blocked writer while space
            // remains available.
            unsafe { self.poll_tx_self.wake(IoEvents::OUT) };
        }
        Ok(consumed)
    }

    fn poll_write(&self, min_bytes: usize) -> bool {
        if self.slave_peer_gone() {
            return true;
        }
        self.producer.lock().vacant_len() >= min_bytes.max(1)
    }

    fn tx_poll_source(&self) -> Option<Arc<PollSet>> {
        Some(Arc::clone(&self.poll_tx_self))
    }

    fn peer_closed(&self) -> bool {
        self.peer_closed.load(Ordering::Acquire)
    }

    fn discard_output(&self) -> crate::StarryResult<()> {
        {
            let _producer = self.producer.lock();
            self.consumer.lock().clear();
        }
        // `Tty::ioctl` wakes `tx_poll_source` after dropping both this lock
        // scope and its enclosing `ldisc` lock.
        Ok(())
    }

    fn close(&self) {
        // `Tty::close` invokes this only on the final close (`open_count` 1 -> 0),
        // after `closing()` published hangup under `PtyLink`.
        // Wake every peer reader so all blocked readers observe EOF/POLLHUP.
        // Only the master final close is a permanent terminal transition for
        // slave writers (EIO); slave final close keeps master writable for
        // future slave reopen.
        unsafe {
            self.poll_rx_peer.wake_all(IoEvents::IN | IoEvents::HUP);
            if self.master {
                self.poll_tx_peer.wake_all(IoEvents::OUT | IoEvents::HUP);
            }
        }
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
        if output_min_write_room(new) < output_min_write_room(old) {
            // Disabling OPOST/ONLCR lowers the slave TX readiness threshold
            // from 2 bytes to 1 byte; notify shared pollers and blocked
            // writers on the slave TX queue regardless of which end ran
            // tcsetattr.
            let slave_tx = if self.master {
                &self.poll_tx_peer
            } else {
                &self.poll_tx_self
            };
            unsafe { slave_tx.wake(IoEvents::OUT) };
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
            writer: PtyWriter::new(PtyWriterConfig {
                buffer: master_to_slave.clone(),
                consumer: master_to_slave_consumer.clone(),
                poll_rx_peer: poll_rx_slave.clone(),
                poll_tx_self: poll_tx_master.clone(),
                poll_tx_peer: poll_tx_slave.clone(),
                peer_closed: slave_closed,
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
            writer: PtyWriter::new(PtyWriterConfig {
                buffer: slave_to_master,
                consumer: slave_to_master_consumer,
                poll_rx_peer: poll_rx_master,
                poll_tx_self: poll_tx_slave,
                poll_tx_peer: poll_tx_master,
                peer_closed: master_closed,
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
}
