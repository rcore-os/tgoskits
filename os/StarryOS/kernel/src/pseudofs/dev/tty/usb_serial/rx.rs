//! Receive queue, source-generation tagging, and RX worker for USB serial TTYs.

use alloc::{boxed::Box, collections::VecDeque, sync::Arc};
use core::sync::atomic::Ordering;

use axpoll::IoEvents;

use super::{
    USB_SERIAL_RX_CHUNK, USB_SERIAL_RX_QUEUE_CAP, UsbSerialBackendState,
    session::{SessionSlot, TxFault, UsbSerialSession},
};
use crate::pseudofs::dev::tty::terminal::ldisc::TxWriteSession;

/// Receive FIFO paired with the exact session generation owning all queued bytes.
///
/// Generation transitions (`ensure_session`) and teardown clear `queue` while
/// holding `session -> rx_queue`, so every non-empty read batch popped under
/// `rx_queue` belongs exclusively to `session_gen`.
pub(super) struct RxQueueState {
    pub(super) queue: VecDeque<u8>,
    pub(super) session_gen: u64,
}

impl RxQueueState {
    pub(super) fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            session_gen: 0,
        }
    }
}

impl UsbSerialBackendState {
    /// Pops up to `buf.len()` queued RX bytes together with their owning
    /// session generation under the `rx_queue` lock (mutually exclusive with
    /// generation switches and teardown clears).
    pub(super) fn drain_rx_with_session(&self, buf: &mut [u8]) -> (usize, TxWriteSession) {
        if !self.started.load(Ordering::Acquire) || buf.is_empty() {
            return (0, TxWriteSession::ANY);
        }
        let mut rx = self.rx_queue.lock_irqsave();
        let count = buf.len().min(rx.queue.len());
        if count == 0 {
            return (0, TxWriteSession::ANY);
        }
        let session = TxWriteSession::pinned(rx.session_gen);
        for slot in buf.iter_mut().take(count) {
            *slot = rx
                .queue
                .pop_front()
                .expect("usb serial rx queue length changed while locked");
        }
        (count, session)
    }

    pub(super) fn discard_rx(&self) {
        self.rx_queue.lock_irqsave().queue.clear();
    }

    /// Enqueues RX bytes ONLY if `session` is still the active generation,
    /// returning `false` once teardown (`Closing` / `Detached`) has begun so
    /// stale RX bytes cannot leak across a generation boundary.
    fn push_rx_for_session(&self, session: &Arc<UsbSerialSession>, bytes: &[u8]) -> bool {
        let mut dropped = 0usize;
        {
            let state = self.session.lock();
            if !matches!(&state.slot, SessionSlot::Active(cur) if Arc::ptr_eq(cur, session)) {
                return false;
            }
            if !bytes.is_empty() {
                let mut rx = self.rx_queue.lock_irqsave();
                debug_assert_eq!(rx.session_gen, session.generation);
                for &byte in bytes {
                    if rx.queue.len() < USB_SERIAL_RX_QUEUE_CAP {
                        rx.queue.push_back(byte);
                    } else {
                        dropped += 1;
                    }
                }
            }
        }
        if dropped > 0 {
            let previous = self.dropped_rx.fetch_add(dropped, Ordering::AcqRel);
            if previous == 0 {
                warn!("usb-serial: ttyUSB{} RX queue full", self.index);
            }
        }
        if !bytes.is_empty() {
            // SAFETY: `session` and `rx_queue` locks have been released and
            // RX bytes are published before waking readers.
            unsafe { self.input_source.wake(IoEvents::IN) };
        }
        true
    }

    pub(super) fn spawn_rx_worker(self: &Arc<Self>, session: Arc<UsbSerialSession>) {
        let target_gen = session.generation;
        let backend = self.clone();
        let worker_session = Arc::clone(&session);
        let spawned = self.spawner.spawn_rx(Box::new(move || {
            backend.run_rx_worker(worker_session);
        }));
        if !spawned {
            let pending_fault = {
                let mut state = self.session.lock();
                if state.rx_worker_gen == Some(target_gen) {
                    state.rx_worker_gen = None;
                }
                match state.slot {
                    SessionSlot::Closing {
                        generation, fault, ..
                    } if generation == target_gen => Some(fault),
                    _ => None,
                }
            };
            if let Some(fault) = pending_fault {
                self.finish_session_teardown(session, fault, false);
            }
        }
    }

    fn run_rx_worker(self: Arc<Self>, session: Arc<UsbSerialSession>) {
        let mut buf = [0u8; USB_SERIAL_RX_CHUNK];
        loop {
            if !self.is_session_active(&session) {
                self.finish_session_teardown(session, TxFault::Io, true);
                break;
            }
            match session.ops.bulk_in(&mut buf) {
                Ok(0) => crate::task::yield_now(),
                Ok(actual) => {
                    if !self.push_rx_for_session(&session, &buf[..actual.min(buf.len())]) {
                        self.finish_session_teardown(session, TxFault::Io, true);
                        break;
                    }
                }
                Err(err) => {
                    let fault = TxFault::from_starry(&err);
                    self.finish_session_teardown(session, fault, true);
                    warn!(
                        "usb-serial: ttyUSB{} RX worker stopped: {err:?}",
                        self.index
                    );
                    break;
                }
            }
        }
    }
}
