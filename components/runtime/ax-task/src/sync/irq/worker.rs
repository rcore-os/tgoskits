use core::time::Duration;

use crate::{
    runtime::{service::reclaim::quiesce_irq_wait, task_runtime},
    sync::irq::{IrqRegisterResult, IrqWaitCell, IrqWaitRegistration},
    thread::{
        TaskError, ThreadWakeHandle,
        current::{acquire_worker_park_permit, park::wait_for_direct_wake},
    },
    time::MonotonicDeadline,
};

/// Fixed-owner waiter for one hard-IRQ notification cell.
///
/// The IRQ registration and the scheduler park transaction are the only two
/// ownership edges. The waiter deliberately does not enqueue the same thread
/// in a second task wait queue: a direct IRQ wake already targets the park
/// generation owned by the scheduler.
#[derive(Debug)]
pub struct IrqWorkerWaiter {
    registration: IrqWaitRegistration,
}

impl IrqWorkerWaiter {
    /// Binds a reusable IRQ registration to one fixed scheduler thread.
    pub fn new(wake_owner: ThreadWakeHandle) -> Self {
        Self {
            registration: IrqWaitRegistration::new(wake_owner),
        }
    }

    /// Retires the reusable registration in task context.
    ///
    /// The owner must stop waiting first; see
    /// [`IrqWaitRegistration::retire`] for the in-flight-notifier rule.
    pub fn retire(self) {
        self.registration.retire();
    }

    /// Retires the registration like [`Self::retire`], invoking `on_wait`
    /// exactly once if an in-flight notifier reference had to be awaited.
    pub(crate) fn retire_with_observer(self, on_wait: impl FnMut()) {
        self.registration.retire_with_observer(on_wait);
    }

    /// Waits until the cell consumes one pending or concurrent notification.
    ///
    /// Unrelated scheduler wakes are retried without republishing the IRQ
    /// registration. This is the same fixed-waiter ownership used by Linux
    /// completion workers: the producer wakes the scheduler task directly and
    /// the scheduler remains the sole owner of its blocked/runnable state.
    pub fn wait(&self, event: &IrqWaitCell) -> Result<(), TaskError> {
        self.wait_until(event, None).map(|_| ())
    }

    /// Returns true if the relative timeout elapsed with the cell still attached.
    pub fn wait_timeout(&self, event: &IrqWaitCell, timeout: Duration) -> Result<bool, TaskError> {
        self.wait_until(
            event,
            Some(task_runtime::monotonic_now().deadline_after(timeout)),
        )
    }

    /// Waits until notification or the supplied absolute deadline, without
    /// extending the deadline on unrelated wakes. Returns `true` if the
    /// deadline elapsed with the cell still attached.
    pub fn wait_until_deadline(
        &self,
        event: &IrqWaitCell,
        deadline: MonotonicDeadline,
    ) -> Result<bool, TaskError> {
        self.wait_until(event, Some(deadline))
    }

    fn wait_until(
        &self,
        event: &IrqWaitCell,
        deadline: Option<MonotonicDeadline>,
    ) -> Result<bool, TaskError> {
        let permit = acquire_worker_park_permit()?;
        let token = match event.register(&self.registration) {
            IrqRegisterResult::Occupied => return Err(TaskError::InvalidConfiguration),
            IrqRegisterResult::ConsumedPending => return Ok(false),
            IrqRegisterResult::Registered(token)
            | IrqRegisterResult::NotificationInFlight(token) => token,
        };
        let result = wait_for_direct_wake(&permit, deadline, || !token.is_attached());
        // A timer or scheduler failure must also release the IRQ registration.
        quiesce_irq_wait(token)?;
        result
    }
}
