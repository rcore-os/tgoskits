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

/// Producer-domain TX queue and session-scoped status protected by `tx_queue`.
pub(super) struct TxQueueState {
    pub(super) queue: VecDeque<u8>,
    pub(super) queue_cap: usize,
    pub(super) session_gen: u64,
    pub(super) accepting: bool,
    pub(super) faulted: bool,
    pub(super) fault_err: Option<TxFault>,
    pub(super) pause_count: usize,
    pub(super) in_flight: bool,
}

impl TxQueueState {
    pub(super) fn new(queue_cap: usize) -> Self {
        Self {
            // Pre-allocate the bounded ring once so `append_exact` never
            // invokes the allocator inside the IRQ-save spinlock.
            queue: VecDeque::with_capacity(queue_cap),
            queue_cap,
            session_gen: 0,
            accepting: false,
            faulted: false,
            fault_err: None,
            pause_count: 0,
            in_flight: false,
        }
    }

    pub(super) fn fault_error(&self) -> StarryError {
        self.fault_err
            .map_or(StarryError::Io, TxFault::into_starry)
    }

    pub(super) fn free_room(&self) -> usize {
        if !self.accepting || self.faulted || self.pause_count > 0 {
            return 0;
        }
        self.queue_cap.saturating_sub(self.queue.len())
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
            unsafe { self.backend.output_source.wake(IoEvents::OUT) };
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
        let st = self.tx_queue.lock_irqsave();
        if st.faulted {
            return Err(st.fault_error());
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
            if st.faulted {
                return Err(st.fault_error());
            }
            if !st.accepting {
                return Err(StarryError::NoSuchDevice);
            }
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
        self.tx_queue.lock_irqsave().faulted
    }

    pub(super) fn clear_in_flight_if_generation(&self, generation: u64) {
        let mut st = self.tx_queue.lock_irqsave();
        if st.session_gen == generation {
            st.in_flight = false;
        }
    }

    pub(super) fn fault_tx_queue_for_gen(
        &self,
        target_gen: u64,
        fault: TxFault,
        clear_in_flight: bool,
    ) {
        let mut st = self.tx_queue.lock_irqsave();
        if st.session_gen == target_gen {
            if clear_in_flight {
                st.in_flight = false;
            }
            st.accepting = false;
            st.faulted = true;
            st.fault_err.get_or_insert(fault);
            st.queue.clear();
        }
    }

    fn pop_tx_chunk_for_active_session(
        &self,
        buf: &mut [u8; USB_SERIAL_TX_CHUNK],
    ) -> PopTxOutcome {
        let state = self.session.lock();
        let current_session = match &state.slot {
            SessionSlot::Active(s) => Some(Arc::clone(s)),
            SessionSlot::Detached | SessionSlot::Closing { .. } => None,
        };
        let mut st = self.tx_queue.lock_irqsave();
        if st.faulted {
            st.in_flight = false;
            return PopTxOutcome::Faulted(st.fault_error());
        }
        let Some(session) = current_session else {
            st.in_flight = false;
            return PopTxOutcome::Empty;
        };
        if st.session_gen != session.generation || !st.accepting {
            st.in_flight = false;
            return PopTxOutcome::Empty;
        }
        let len = st.queue.len().min(USB_SERIAL_TX_CHUNK);
        if len == 0 {
            st.in_flight = false;
            return PopTxOutcome::Empty;
        }
        for slot in buf.iter_mut().take(len) {
            *slot = st
                .queue
                .pop_front()
                .expect("usb serial tx queue length changed while locked");
        }
        st.in_flight = true;
        PopTxOutcome::Chunk { session, len }
    }

    /// Drains all queued and in-flight chunks while holding `output_lock`.
    ///
    /// Queue space is published immediately after popping each chunk (before
    /// `bulk_out` blocks), and short transfers resume from the exact remaining
    /// `offset` without rolling back already-accepted user writes.
    pub(super) fn drain_tx_queue_locked(self: &Arc<Self>) -> StarryResult<()> {
        let mut chunk = [0u8; USB_SERIAL_TX_CHUNK];
        loop {
            let (session, len) = match self.pop_tx_chunk_for_active_session(&mut chunk) {
                PopTxOutcome::Chunk { session, len } => (session, len),
                PopTxOutcome::Empty => return Ok(()),
                PopTxOutcome::Faulted(err) => return Err(err),
            };

            // Popping freed FIFO space; notify waiting writers immediately
            // before entering synchronous `bulk_out`.
            // SAFETY: `tx_queue` lock has been dropped; `output_lock` is never
            // acquired by `with_tx` or `Tty::poll`.
            unsafe { self.output_source.wake(IoEvents::OUT) };

            let mut offset = 0usize;
            while offset < len {
                if offset > 0 && !self.is_session_active(&session) {
                    return Ok(());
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
            self.clear_in_flight_if_generation(session.generation);
        }
    }

    pub(super) fn drain_tx(self: &Arc<Self>) -> StarryResult<()> {
        self.check_not_faulted()?;
        self.ensure_started()?;
        let _guard = self.output_lock.lock();
        self.drain_tx_queue_locked()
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
        apply_termios: impl FnOnce() -> StarryResult<()>,
    ) -> StarryResult<()> {
        let _ = (old, new);
        self.check_not_faulted()?;
        self.ensure_started()?;
        let pause_guard = TxPauseGuard::new(self);
        let output_guard = self.output_lock.lock();
        let result = (|| -> StarryResult<()> {
            if drain {
                self.drain_tx_queue_locked()?;
            }
            apply_termios()?;
            publish();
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
                    backend.drain_tx_queue_locked()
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
                let has_work = {
                    let st = backend.tx_queue.lock_irqsave();
                    st.accepting && !st.faulted && !st.queue.is_empty()
                };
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
    pub(super) fn has_in_flight_for_test(&self) -> bool {
        self.tx_queue.lock_irqsave().in_flight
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
            unsafe { self.output_source.wake(IoEvents::OUT) };
        }
        out
    }
}
