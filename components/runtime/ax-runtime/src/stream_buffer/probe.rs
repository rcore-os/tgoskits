//! Per-stream, task-controlled observations for real scheduler interleavings.

use alloc::sync::Arc;
use core::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};

use ax_task::sync::{RawSpinLockIrqSaveGuard, WaitQueue, irq::IrqNotifyResult};

use super::StreamCore;

#[derive(Default)]
pub(super) struct StreamProbeState {
    pub(super) before_register: Gate,
    pub(super) before_commit: Gate,
    attempts: AtomicUsize,
    delivered: AtomicUsize,
}

impl StreamProbeState {
    pub(super) fn record_notification(&self, result: IrqNotifyResult) {
        if result == IrqNotifyResult::Notified {
            self.delivered.fetch_add(1, Ordering::Release);
        }
        self.attempts.fetch_add(1, Ordering::Release);
    }
}

/// One-shot task-side pause outside the commit lock.
#[derive(Default)]
pub struct Gate {
    armed: AtomicBool,
    reached: AtomicBool,
    released: AtomicBool,
    queue: WaitQueue,
}

impl Gate {
    /// Pause the next operation to reach this point.
    pub fn arm(&self) {
        self.armed.store(true, Ordering::Release);
    }

    /// Whether the selected operation has reached the gate.
    pub fn reached(&self) -> bool {
        self.reached.load(Ordering::Acquire)
    }

    /// Resume the paused task, including a release before it parks.
    pub fn release(&self) {
        self.released.store(true, Ordering::Release);
        self.queue.notify_one();
    }

    pub(super) fn pause(&self) {
        if self.armed.swap(false, Ordering::AcqRel) {
            self.reached.store(true, Ordering::Release);
            let expired = self.queue.wait_timeout_until(Duration::from_secs(5), || {
                self.released.load(Ordering::Acquire)
            });
            assert!(!expired, "stream test gate was not released");
        }
    }
}

/// Test controls for a single stream. Drop before observing final destruction.
pub struct StreamBufferProbe {
    pub(super) core: Arc<StreamCore>,
}

impl StreamBufferProbe {
    /// Holds the commit lock so a concurrent hard-IRQ send observes `Busy`.
    pub fn hold_state(&self) -> StreamStateHold<'_> {
        StreamStateHold {
            _guard: self.core.consumer_closed.lock_irqsave(),
        }
    }

    /// Between the empty observation and receiver registration.
    pub fn before_register(&self) -> &Gate {
        &self.core.probe.before_register
    }

    /// Between filling private slots and attempting a task-side commit.
    pub fn before_commit(&self) -> &Gate {
        &self.core.probe.before_commit
    }

    /// Rejects the next selected wake at the common IRQ delivery boundary.
    pub fn fail_next_data_wake(&self) {
        self.core.data_ready.fail_next_wake_for_test();
    }

    /// Publishes an unrelated notification without modifying the ring.
    pub fn notify_receiver(&self) {
        self.core.data_ready.notify();
    }

    /// Number of data notifications, including rejected deliveries.
    pub fn wake_attempts(&self) -> usize {
        self.core.probe.attempts.load(Ordering::Acquire)
    }

    /// Number of direct or already-retained scheduler wakes, excluding retries.
    pub fn direct_wakes(&self) -> usize {
        self.core.probe.delivered.load(Ordering::Acquire)
    }
}

/// Guard holding the commit lock for one test-controlled stage.
pub struct StreamStateHold<'a> {
    _guard: RawSpinLockIrqSaveGuard<'a, bool>,
}
