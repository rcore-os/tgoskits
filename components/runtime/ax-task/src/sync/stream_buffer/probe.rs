//! Per-stream, task-controlled observations for real scheduler interleavings.

use alloc::sync::Arc;
use core::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};

use super::{StreamCore, StreamState};
use crate::{
    sync::{
        RawSpinLockIrqSaveGuard, WaitQueue,
        wait::{ReclaimProbe, WaitRegistration},
    },
    thread::WaitWakeDelivery,
};

#[derive(Default)]
pub(super) struct StreamProbeState {
    gate_armed: AtomicBool,
    gate_reached: AtomicBool,
    gate_released: AtomicBool,
    gate: WaitQueue,
    fail_wake: AtomicBool,
    attempts: AtomicUsize,
    delivered: AtomicUsize,
    parks: AtomicUsize,
    reclaim: Arc<ReclaimProbe>,
}

impl StreamProbeState {
    pub(super) fn publish_window_gate(&self) {
        if self.gate_armed.swap(false, Ordering::AcqRel) {
            self.gate_reached.store(true, Ordering::Release);
            self.gate.wait_timeout_until(Duration::from_secs(5), || {
                self.gate_released.load(Ordering::Acquire)
            });
        }
    }

    pub(super) fn observe_registration(&self, node: &mut Arc<WaitRegistration>) {
        if self.reclaim.hold.load(Ordering::Acquire) {
            let node = Arc::get_mut(node).expect("unpublished FIFO registration");
            node.reclaim_probe
                .get_or_insert_with(|| self.reclaim.clone());
        }
    }

    pub(super) fn record_park(&self) {
        self.parks.fetch_add(1, Ordering::Release);
    }

    pub(super) fn deliver(&self, wake: impl FnOnce() -> WaitWakeDelivery) -> WaitWakeDelivery {
        let result = if self.fail_wake.swap(false, Ordering::AcqRel) {
            WaitWakeDelivery::Unavailable
        } else {
            wake()
        };
        if result == WaitWakeDelivery::Delivered {
            self.delivered.fetch_add(1, Ordering::Release);
        }
        self.attempts.fetch_add(1, Ordering::Release);
        result
    }
}

/// Test-only controls for the receive publication and task-context release windows.
pub struct StreamBufferProbe {
    pub(super) core: Arc<StreamCore>,
}

impl StreamBufferProbe {
    /// Holds the state lock so that a concurrent hard-IRQ send observes `Busy`.
    pub fn hold_state(&self) -> StreamStateHold<'_> {
        StreamStateHold {
            _guard: self.core.state.lock_irqsave(),
        }
    }

    /// Stops the receiver between its empty observation and waiter publication.
    pub fn arm_publish_window_gate(&self) {
        self.core.probe.gate_armed.store(true, Ordering::Release);
    }

    /// Reports whether the receiver reached the one-shot publication gate.
    pub fn publish_window_reached(&self) -> bool {
        self.core.probe.gate_reached.load(Ordering::Acquire)
    }

    /// Allows the receiver to publish or observe a concurrent commit.
    pub fn release_publish_window_gate(&self) {
        self.core.probe.gate_released.store(true, Ordering::Release);
        self.core.probe.gate.notify_one();
    }

    /// Rejects one direct wake at the scheduler boundary, without a second send.
    pub fn fail_next_data_wake(&self) {
        self.core.probe.fail_wake.store(true, Ordering::Release);
    }

    /// Counts direct delivery attempts, including rejected wakes.
    pub fn wake_attempts(&self) -> usize {
        self.core.probe.attempts.load(Ordering::Acquire)
    }

    /// Counts successful direct deliveries, excluding worker retries.
    pub fn direct_wakes(&self) -> usize {
        self.core.probe.delivered.load(Ordering::Acquire)
    }

    /// Counts timed park attempts for this receiver, including re-parks.
    pub fn receive_parks(&self) -> usize {
        self.core.probe.parks.load(Ordering::Acquire)
    }

    /// Keeps the IRQ's selected reference in the worker until explicitly released.
    pub fn hold_reclamation(&self) {
        self.core.probe.reclaim.hold.store(true, Ordering::Release);
    }

    /// Reports whether the task worker received the selected reference.
    pub fn reclamation_pending(&self) -> bool {
        self.core.probe.reclaim.queued.load(Ordering::Acquire)
    }

    /// Allows the task worker to release its reference.
    pub fn release_reclamation(&self) {
        self.core.probe.reclaim.hold.store(false, Ordering::Release);
    }

    /// True only after final destruction of the registration outside hard IRQ.
    pub fn reclaimed_in_task(&self) -> bool {
        self.core
            .probe
            .reclaim
            .dropped_in_task
            .load(Ordering::Acquire)
    }
}

/// Guard holding the buffer state lock for one test-controlled stage.
pub struct StreamStateHold<'a> {
    _guard: RawSpinLockIrqSaveGuard<'a, StreamState>,
}
