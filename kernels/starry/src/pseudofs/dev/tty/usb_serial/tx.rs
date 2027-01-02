//! Transmit queue, session-validated window commits, TX worker, and drain/flush
//! operations for USB serial TTYs.

use alloc::{boxed::Box, collections::VecDeque, sync::Arc};
#[cfg(all(test, not(axtest)))]
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use axpoll::IoEvents;

use super::{
    USB_SERIAL_TX_CHUNK, UsbSerialBackendState,
    session::{SessionSlot, TxFault, UsbSerialSession},
};
use crate::{
    StarryError, StarryResult,
    pseudofs::dev::tty::terminal::{
        ldisc::{TxWindow, TxWriteSession},
        termios::Termios2,
    },
};

/// Unified TX availability and fault state for the current session generation.
#[derive(Clone, Copy)]
pub(super) enum TxState {
    Detached,
    Ready,
    Faulted(TxFault),
}

/// Producer-domain TX queue and session-scoped status protected by `tx_queue`.
pub(super) struct TxQueueState {
    pub(super) queue: VecDeque<u8>,
    pub(super) queue_cap: usize,
    pub(super) session_gen: u64,
    pub(super) state: TxState,
    pub(super) pause_count: usize,
}

impl TxQueueState {
    pub(super) fn new(queue_cap: usize) -> Self {
        Self {
            // Pre-allocate the bounded ring once so `append_exact` never
            // invokes the allocator inside the IRQ-save spinlock.
            queue: VecDeque::with_capacity(queue_cap),
            queue_cap,
            session_gen: 0,
            state: TxState::Detached,
            pause_count: 0,
        }
    }

    pub(super) fn is_faulted(&self) -> bool {
        matches!(self.state, TxState::Faulted(_))
    }

    pub(super) fn fault_error(&self) -> Option<StarryError> {
        match self.state {
            TxState::Faulted(fault) => Some(fault.into_starry()),
            TxState::Detached | TxState::Ready => None,
        }
    }

    pub(super) fn check_submit_state(&self) -> StarryResult<()> {
        match self.state {
            TxState::Ready => Ok(()),
            TxState::Detached => Err(StarryError::NoSuchDevice),
            TxState::Faulted(fault) => Err(fault.into_starry()),
        }
    }

    pub(super) fn free_room(&self) -> usize {
        if !matches!(self.state, TxState::Ready) || self.pause_count > 0 {
            return 0;
        }
        self.queue_cap.saturating_sub(self.queue.len())
    }

    pub(super) fn has_worker_work(&self) -> bool {
        matches!(self.state, TxState::Ready) && !self.queue.is_empty()
    }
}

struct UsbTxWindow<'a> {
    queue: &'a mut VecDeque<u8>,
    room: usize,
    written: usize,
}

impl TxWindow for UsbTxWindow<'_> {
    fn room(&self) -> usize {
        self.room
    }

    fn append_exact(&mut self, bytes: &[u8]) {
        assert!(
            bytes.len() <= self.room,
            "UsbTxWindow::append_exact exceeded reserved room"
        );
        if bytes.is_empty() {
            return;
        }
        debug_assert!(self.queue.capacity() >= self.queue.len() + bytes.len());
        self.queue.extend(bytes.iter().copied());
        self.room -= bytes.len();
        self.written += bytes.len();
    }
}

/// Pauses new TX producer admissions in the `tx_queue` domain (never touching
/// `Tty::write_lock`) and notifies TX waiters on resume.
struct TxPauseGuard<'a> {
    backend: &'a UsbSerialBackendState,
}

impl<'a> TxPauseGuard<'a> {
    fn new(backend: &'a UsbSerialBackendState) -> Self {
        backend.tx_queue.lock_irqsave().pause_count += 1;
        Self { backend }
    }
}

impl Drop for TxPauseGuard<'_> {
    fn drop(&mut self) {
        let should_wake = {
            let mut st = self.backend.tx_queue.lock_irqsave();
            st.pause_count = st.pause_count.saturating_sub(1);
            st.free_room() > 0
        };
        if should_wake {
            // SAFETY: `tx_queue` spinlock and `output_lock` have been released,
            // unpaused state is published, and neither `Tty::ldisc` nor any
            // lock re-entered by `Tty::poll()` or a TX waker is held
            // (`Terminal::termios_update` is only used to serialize `TCSETS*`).
            self.backend.output_source.notify(IoEvents::OUT);
        }
    }
}

enum PopTxOutcome {
    Chunk {
        session: Arc<UsbSerialSession>,
        len: usize,
    },
    Empty,
    Faulted(StarryError),
}

impl UsbSerialBackendState {
    pub(super) fn check_not_faulted(&self) -> StarryResult<()> {
        if let Some(err) = self.tx_queue.lock_irqsave().fault_error() {
            return Err(err);
        }
        Ok(())
    }

    pub(super) fn capture_write_session(&self) -> TxWriteSession {
        TxWriteSession::pinned(self.tx_queue.lock_irqsave().session_gen)
    }

    /// Commits bytes into the TX FIFO strictly inside `session`'s generation.
    ///
    /// Unpinned (`TxWriteSession::ANY`) and mismatched generations are both
    /// rejected under the `tx_queue` lock so neither user writes nor line-
    /// discipline echo can bypass session isolation.
    pub(super) fn with_tx<R>(
        self: &Arc<Self>,
        session: TxWriteSession,
        f: impl FnOnce(&mut dyn TxWindow) -> R,
    ) -> StarryResult<R> {
        let Some(expected_gen) = session.generation() else {
            return Err(StarryError::Io);
        };
        let (result, enqueued) = {
            let mut st = self.tx_queue.lock_irqsave();
            if st.session_gen != expected_gen {
                return Err(StarryError::Io);
            }
            st.check_submit_state()?;
            let room = st.free_room().min(USB_SERIAL_TX_CHUNK);
            let mut window = UsbTxWindow {
                queue: &mut st.queue,
                room,
                written: 0,
            };
            let result = f(&mut window);
            (result, window.written > 0)
        };
        if enqueued {
            self.start_tx_worker();
        }
        Ok(result)
    }

    pub(super) fn poll_write(&self) -> bool {
        self.tx_queue.lock_irqsave().free_room() > 0
    }

    pub(super) fn tx_faulted(&self) -> bool {
        self.tx_queue.lock_irqsave().is_faulted()
    }

    pub(super) fn fault_tx_queue_for_gen(&self, target_gen: u64, fault: TxFault) {
        let mut st = self.tx_queue.lock_irqsave();
        if st.session_gen == target_gen {
            if !matches!(st.state, TxState::Faulted(_)) {
                st.state = TxState::Faulted(fault);
            }
            st.queue.clear();
        }
    }

    fn pop_tx_chunk_for_active_session(
        &self,
        expected_session: Option<&Arc<UsbSerialSession>>,
        buf: &mut [u8; USB_SERIAL_TX_CHUNK],
    ) -> PopTxOutcome {
        let state = self.session.lock();
        let current_session = match &state.slot {
            SessionSlot::Active(s) => Some(Arc::clone(s)),
            SessionSlot::Detached | SessionSlot::Closing { .. } => None,
        };
        let mut st = self.tx_queue.lock_irqsave();
        if let Some(expected) = expected_session {
            if !Self::slot_is_active_session(&state.slot, expected) {
                if st.session_gen == expected.generation
                    && let Some(err) = st.fault_error()
                {
                    return PopTxOutcome::Faulted(err);
                }
                return PopTxOutcome::Faulted(StarryError::Io);
            }
            if let Some(err) = st.fault_error() {
                return PopTxOutcome::Faulted(err);
            }
            if st.session_gen != expected.generation || !matches!(st.state, TxState::Ready) {
                return PopTxOutcome::Faulted(StarryError::Io);
            }
        } else if let Some(err) = st.fault_error() {
            return PopTxOutcome::Faulted(err);
        }
        let Some(session) = current_session else {
            return PopTxOutcome::Empty;
        };
        if st.session_gen != session.generation || !matches!(st.state, TxState::Ready) {
            return PopTxOutcome::Empty;
        }
        let len = st.queue.len().min(USB_SERIAL_TX_CHUNK);
        if len == 0 {
            return PopTxOutcome::Empty;
        }
        for slot in buf.iter_mut().take(len) {
            *slot = st
                .queue
                .pop_front()
                .expect("usb serial tx queue length changed while locked");
        }
        PopTxOutcome::Chunk { session, len }
    }

    /// Drains all queued and in-flight chunks while holding `output_lock`.
    ///
    /// Queue space is published immediately after popping each chunk (before
    /// `bulk_out` blocks), and short transfers resume from the exact remaining
    /// `offset` without rolling back already-accepted user writes.
    ///
    /// Control callers pass `Some(session)` so draining fails with `Io` if the
    /// captured session generation is replaced or detached; the background TX
    /// worker passes `None` to keep normal handoff across reconnects.
    pub(super) fn drain_tx_queue_locked(
        self: &Arc<Self>,
        expected_session: Option<&Arc<UsbSerialSession>>,
    ) -> StarryResult<()> {
        let mut chunk = [0u8; USB_SERIAL_TX_CHUNK];
        loop {
            let (session, len) =
                match self.pop_tx_chunk_for_active_session(expected_session, &mut chunk) {
                    PopTxOutcome::Chunk { session, len } => (session, len),
                    PopTxOutcome::Empty => return Ok(()),
                    PopTxOutcome::Faulted(err) => return Err(err),
                };

            // Popping freed FIFO space; notify waiting writers immediately
            // before entering synchronous `bulk_out`.
            self.output_source.notify(IoEvents::OUT);

            let mut offset = 0usize;
            while offset < len {
                if offset > 0 && !self.is_session_active(&session) {
                    return if expected_session.is_some() {
                        Err(StarryError::Io)
                    } else {
                        Ok(())
                    };
                }
                let actual = match session.ops.bulk_out(&chunk[offset..len]) {
                    Ok(actual) => actual,
                    Err(err) => {
                        let fault = TxFault::from_starry(&err);
                        self.fail_session_tx(&session, fault);
                        return Err(fault.into_starry());
                    }
                };

                if actual == 0 {
                    self.fail_session_tx(&session, TxFault::WriteZero);
                    return Err(StarryError::WriteZero);
                }

                if actual > len - offset {
                    self.fail_session_tx(&session, TxFault::Io);
                    return Err(StarryError::Io);
                }

                offset += actual;
            }
        }
    }

    pub(super) fn drain_tx(self: &Arc<Self>) -> StarryResult<()> {
        self.check_not_faulted()?;
        let session = self.ensure_started_session()?;
        let _guard = self.output_lock.lock();
        if !self.is_session_active(&session) {
            return Err(StarryError::Io);
        }
        self.drain_tx_queue_locked(Some(&session))
    }

    pub(super) fn discard_tx_output(&self) -> StarryResult<()> {
        // Pause new admissions and drop all still-queued bytes immediately
        // before waiting on `output_lock`, so queued tails are discarded even
        // while an earlier in-flight `bulk_out` chunk finishes on hardware.
        let pause = TxPauseGuard::new(self);
        self.tx_queue.lock_irqsave().queue.clear();
        let output_guard = self.output_lock.lock();
        self.tx_queue.lock_irqsave().queue.clear();
        drop(output_guard);
        drop(pause);
        Ok(())
    }

    pub(super) fn update_termios_tx(
        self: &Arc<Self>,
        old: &Termios2,
        new: &Termios2,
        drain: bool,
        publish: &mut dyn FnMut(),
    ) -> StarryResult<()> {
        self.check_not_faulted()?;
        // Capture the active session generation before pausing TX or waiting on
        // `output_lock` so a concurrent disconnect/reopen cannot apply stale
        // control settings to a replacement session or trigger a fresh attach.
        let session = self.ensure_started_session()?;
        let target_baud = new
            .baudrate()
            .filter(|&baud| baud != 0 && old.baudrate() != Some(baud));

        let pause_guard = TxPauseGuard::new(self);
        let output_guard = self.output_lock.lock();
        let result = (|| -> StarryResult<()> {
            if !self.is_session_active(&session) {
                return Err(StarryError::Io);
            }
            if drain {
                self.drain_tx_queue_locked(Some(&session))?;
            }

            let hw_baud = {
                let state = self.session.lock();
                if !Self::slot_is_active_session(&state.slot, &session) {
                    return Err(StarryError::Io);
                }
                match target_baud {
                    Some(new_baud) if self.baudrate.load(Ordering::Acquire) != new_baud => {
                        Some(new_baud)
                    }
                    _ => {
                        publish();
                        return Ok(());
                    }
                }
            };

            if let Some(new_baud) = hw_baud {
                // Execute synchronous hardware `set_baud` strictly on the
                // captured session without holding `session` or queue locks.
                if let Err(err) = session.ops.set_baud(new_baud) {
                    let fault = TxFault::from_starry(&err);
                    self.fail_session_tx(&session, fault);
                    return Err(fault.into_starry());
                }

                // Re-verify session identity in a short critical section
                // mutually exclusive with generation transitions before
                // committing cached baudrate and publishing termios.
                let state = self.session.lock();
                if !Self::slot_is_active_session(&state.slot, &session) {
                    return Err(StarryError::Io);
                }
                self.baudrate.store(new_baud, Ordering::Release);
                publish();
            }
            Ok(())
        })();
        drop(output_guard);
        drop(pause_guard);
        result
    }

    fn start_tx_worker(self: &Arc<Self>) {
        if self
            .tx_worker_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let backend = self.clone();
        self.spawner.spawn_tx(Box::new(move || {
            loop {
                let result = {
                    let _guard = backend.output_lock.lock();
                    backend.drain_tx_queue_locked(None)
                };
                if let Err(err) = result {
                    warn!(
                        "usb-serial: ttyUSB{} TX worker stopped: {err:?}",
                        backend.index
                    );
                }

                backend.tx_worker_started.store(false, Ordering::SeqCst);
                // Avoid a lost wakeup on BOTH normal and error exits: if a
                // producer (or a newly attached session after an old session
                // failed) queued bytes before we cleared `tx_worker_started`,
                // reclaim the worker flag and keep draining.
                let has_work = backend.tx_queue.lock_irqsave().has_worker_work();
                if !has_work
                    || backend
                        .tx_worker_started
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::Acquire)
                        .is_err()
                {
                    break;
                }
            }
        }));
    }

    #[cfg(all(test, not(axtest)))]
    pub(super) fn current_session_gen_for_test(&self) -> u64 {
        self.tx_queue.lock_irqsave().session_gen
    }

    #[cfg(all(test, not(axtest)))]
    pub(super) fn tx_queue_len_for_test(&self) -> usize {
        self.tx_queue.lock_irqsave().queue.len()
    }

    #[cfg(all(test, not(axtest)))]
    pub(in super::super) fn pop_bytes_and_wake_for_test(&self, max: usize) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut st = self.tx_queue.lock_irqsave();
            let count = st.queue.len().min(max);
            for _ in 0..count {
                if let Some(byte) = st.queue.pop_front() {
                    out.push(byte);
                }
            }
        }
        if !out.is_empty() {
            self.output_source.notify(IoEvents::OUT);
        }
        out
    }
}
