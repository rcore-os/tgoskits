use core::time::Duration;

use crate::{
    runtime::service::reclaim::quiesce_irq_wait,
    sync::{
        WaitQueue,
        irq::{IrqRegisterResult, IrqWaitCell, IrqWaitRegistration},
    },
    thread::{
        TaskError, ThreadWakeHandle,
        current::park::{CurrentParkStart, begin_current_park},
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
        match event.register(&self.registration) {
            IrqRegisterResult::Occupied => Err(TaskError::InvalidConfiguration),
            IrqRegisterResult::ConsumedPending => Ok(()),
            IrqRegisterResult::Registered(token)
            | IrqRegisterResult::NotificationInFlight(token) => loop {
                if !token.is_attached() {
                    return quiesce_irq_wait(token);
                }
                match begin_current_park()? {
                    CurrentParkStart::Notified => {}
                    CurrentParkStart::Prepared(park) => {
                        let _resume = park.commit()?;
                    }
                }
            },
        }
    }

    /// Waits until notification or a relative timeout expires.
    ///
    /// The timeout path retains the generic wait-queue race arbitration until
    /// the IRQ registration exposes a typed notify-versus-timeout outcome.
    /// The unbounded completion hot path uses [`Self::wait`] and owns no
    /// detached task wait queue.
    pub fn wait_timeout(&self, event: &IrqWaitCell, timeout: Duration) -> Result<bool, TaskError> {
        self.wait_until_deadline(
            event,
            crate::runtime::task_runtime::monotonic_now().deadline_after(timeout),
        )
    }

    /// Waits until notification or an absolute deadline, without rebasing it.
    ///
    /// Unlike sampling a rounded remaining duration across retries, the
    /// caller's deadline is armed directly on each park, so repeated
    /// unrelated wakes or notifications cannot extend the wait. Returns
    /// `true` when the deadline was reached without a consumed notification.
    pub fn wait_until_deadline(
        &self,
        event: &IrqWaitCell,
        deadline: MonotonicDeadline,
    ) -> Result<bool, TaskError> {
        match event.register(&self.registration) {
            IrqRegisterResult::Occupied => Err(TaskError::InvalidConfiguration),
            IrqRegisterResult::ConsumedPending => Ok(false),
            IrqRegisterResult::Registered(token)
            | IrqRegisterResult::NotificationInFlight(token) => {
                let park = WaitQueue::new();
                let timed_out = park.wait_until_deadline(deadline, || !token.is_attached());
                quiesce_irq_wait(token)?;
                Ok(timed_out)
            }
        }
    }
}
