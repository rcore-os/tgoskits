#[cfg(feature = "drivers")]
use core::time::Duration;

use ax_lazyinit::OnceLock;
use ax_task::{
    sync::irq::{IrqWaitCell, IrqWorkerWaiter},
    thread::{TaskError, ThreadId, current::current_thread_handle},
};

/// One coalescing IRQ doorbell consumed by exactly one runtime worker.
///
/// Hard IRQ owns only publication to [`IrqWaitCell`]. Scheduler state and
/// task-context fanout remain owned by the fixed worker which calls
/// [`Self::wait`].
pub struct FixedIrqWorkerSignal {
    doorbell: IrqWaitCell,
    waiter: FixedIrqWaiter,
}

impl FixedIrqWorkerSignal {
    /// Creates a dormant coalescing signal with no bound worker thread.
    ///
    /// The first call to [`Self::wait`] binds ownership to the calling worker;
    /// later waits from a different thread return `InvalidConfiguration`.
    pub const fn new() -> Self {
        Self {
            doorbell: IrqWaitCell::new(),
            waiter: FixedIrqWaiter::new(),
        }
    }

    /// Publishes work from task or hard IRQ context without entering
    /// task-owned wait queues.
    pub fn notify(&self) {
        self.doorbell.notify();
    }

    /// Consumes one coalesced notification on the signal's fixed worker.
    pub fn wait(&self) -> Result<(), TaskError> {
        self.waiter.current()?.wait(&self.doorbell)
    }

    /// Rechecks worker-owned state after a local timer expiry even when a
    /// producer cannot use the cross-CPU interrupt transport.
    #[cfg(feature = "drivers")]
    pub(crate) fn wait_timeout(&self, timeout: Duration) -> Result<bool, TaskError> {
        self.waiter.current()?.wait_timeout(&self.doorbell, timeout)
    }

    #[cfg(all(feature = "drivers", feature = "fault-injection"))]
    pub(crate) fn is_blocked_for_test(&self) -> bool {
        self.waiter.0.get().is_some_and(|waiter| {
            waiter.thread.state() == ax_task::thread::ThreadState::Blocked
                && self.doorbell.has_waiter_for_test()
        })
    }

    #[cfg(all(test, feature = "drivers"))]
    pub(crate) fn is_pending(&self) -> bool {
        self.doorbell.is_pending()
    }
}

impl Default for FixedIrqWorkerSignal {
    fn default() -> Self {
        Self::new()
    }
}

/// The receiving side owns the task lease, independently of the lifetime
/// of the IRQ source that publishes to the cell.
pub(crate) struct FixedIrqWaiter(OnceLock<BoundWorker>);

impl FixedIrqWaiter {
    pub(crate) const fn new() -> Self {
        Self(OnceLock::new())
    }

    pub(crate) fn current(&self) -> Result<&IrqWorkerWaiter, TaskError> {
        let current = current_thread_handle()?;
        let waiter = self.0.call_once(|| BoundWorker {
            owner: current.id(),
            #[cfg(all(feature = "drivers", feature = "fault-injection"))]
            thread: current.clone(),
            irq: IrqWorkerWaiter::new(current.wake_handle()),
        });
        if waiter.owner != current.id() {
            return Err(TaskError::InvalidConfiguration);
        }
        Ok(&waiter.irq)
    }
}

struct BoundWorker {
    owner: ThreadId,
    #[cfg(all(feature = "drivers", feature = "fault-injection"))]
    thread: ax_task::thread::ThreadHandle,
    irq: IrqWorkerWaiter,
}
