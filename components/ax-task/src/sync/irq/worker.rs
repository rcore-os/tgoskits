use core::time::Duration;

use crate::{
    runtime::service::reclaim::quiesce_irq_wait,
    sync::irq::{IrqRegisterResult, IrqWaitCell, IrqWaitRegistration, IrqWaitToken},
    thread::{
        TaskError, ThreadWakeHandle,
        current::{
            park::{CurrentParkStart, begin_current_park},
            validate_blocking_context,
        },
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
        validate_blocking_context()?;
        match event.register(&self.registration) {
            IrqRegisterResult::Occupied => Err(TaskError::InvalidConfiguration),
            IrqRegisterResult::ConsumedPending => Ok(()),
            IrqRegisterResult::Registered(token)
            | IrqRegisterResult::NotificationInFlight(token) => wait_token(token, None).map(|_| ()),
        }
    }

    /// Waits until notification or a relative timeout expires.
    ///
    /// The absolute deadline is armed directly on the scheduler park; this
    /// path builds no task wait queue and allocates no waiter storage.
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
    /// unrelated wakes or notifications cannot extend the wait. The wait
    /// path owns no second task wait queue and does not rebuild waiter
    /// storage on each park. Returns `true` when the deadline was reached
    /// without a consumed notification; a notification consumed before or
    /// concurrently with the deadline wins and returns `false`.
    pub fn wait_until_deadline(
        &self,
        event: &IrqWaitCell,
        deadline: MonotonicDeadline,
    ) -> Result<bool, TaskError> {
        validate_blocking_context()?;
        match event.register(&self.registration) {
            IrqRegisterResult::Occupied => Err(TaskError::InvalidConfiguration),
            IrqRegisterResult::ConsumedPending => Ok(false),
            IrqRegisterResult::Registered(token)
            | IrqRegisterResult::NotificationInFlight(token) => wait_token(token, Some(deadline)),
        }
    }
}

fn wait_token(
    token: IrqWaitToken<'_>,
    deadline: Option<MonotonicDeadline>,
) -> Result<bool, TaskError> {
    let outcome = (|| -> Result<bool, TaskError> {
        loop {
            if !token.is_attached() {
                return Ok(false);
            }
            if let Some(deadline) = deadline
                && crate::runtime::task_runtime::monotonic_now().reached(deadline)
            {
                return Ok(true);
            }
            match begin_current_park()? {
                CurrentParkStart::Notified => {}
                CurrentParkStart::Prepared(mut park) => {
                    if let Some(deadline) = deadline
                        && let Err(error) = park.arm_deadline(deadline)
                    {
                        park.cancel()?;
                        return Err(error);
                    }
                    let _resume = park.commit()?;
                }
            }
        }
    })();
    let quiesce = quiesce_irq_wait(token);
    match (outcome, quiesce) {
        (Ok(timed_out), Ok(())) => Ok(timed_out),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
    }
}
