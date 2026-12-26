//! Counting permits with direct handoff and no priority donation.

use alloc::sync::Arc;

use super::{
    RawSpinLock, WaitOrder,
    wait::{WaitRegistration, WaitSet},
};
use crate::{
    runtime::{context::runtime_task_system, task_runtime},
    thread::{
        TaskError,
        current::{self, CurrentParkStart},
    },
    time::MonotonicDeadline,
};

/// A counting semaphore. FIFO release and nonblocking acquisition are
/// IRQ-safe. Priority operations require task context.
pub struct Semaphore {
    state: RawSpinLock<Permits>,
    waiters: WaitSet,
}

struct Permits {
    available: usize,
    reserved: usize,
    // Updated under the object lock with every insertion, grant and unlink.
    // An uncontended release never needs to lock the separate wait index.
    queued: usize,
    maximum: usize,
}
impl Permits {
    fn take(&mut self) -> bool {
        if self.available == 0 {
            return false;
        }
        self.available -= 1;
        true
    }

    fn release(
        &mut self,
        waiters: &WaitSet,
    ) -> Result<Option<Arc<WaitRegistration>>, SemaphoreError> {
        if self.available == self.maximum - self.reserved {
            return Err(SemaphoreError::CountOverflow);
        }
        Ok(self.assign(waiters))
    }

    /// Transfers an existing permit. The caller has either checked capacity
    /// or just removed a reservation under this same object lock.
    fn assign(&mut self, waiters: &WaitSet) -> Option<Arc<WaitRegistration>> {
        if self.queued == 0 {
            self.available += 1;
            return None;
        }
        let selected = waiters.pop(None).expect("queued semaphore waiter");
        self.queued -= 1;
        self.reserved += 1;
        Some(selected)
    }

    fn cancel(&mut self, node: &Arc<WaitRegistration>) {
        node.unlink();
        self.queued -= 1;
    }
}

/// Failure to acquire or release a counting semaphore.
#[derive(Debug, Clone, Copy, Eq, PartialEq, thiserror::Error)]
pub enum SemaphoreError {
    /// The interruption predicate won cancellation.
    #[error("semaphore wait interrupted")]
    Interrupted,
    /// The absolute deadline expired before a grant.
    #[error("semaphore wait timed out")]
    TimedOut,
    /// Available and reserved permits would exceed the configured limit.
    #[error("semaphore permit count overflow")]
    CountOverflow,
    /// The scheduler rejected the caller's context or park transaction.
    #[error(transparent)]
    Task(#[from] TaskError),
}

impl Semaphore {
    /// Creates a FIFO semaphore bounded by the machine word size.
    pub const fn new(permits: usize) -> Self {
        Self::with_order(permits, WaitOrder::Fifo)
    }

    /// Creates a semaphore with an explicit grant order.
    pub const fn with_order(permits: usize, order: WaitOrder) -> Self {
        Self::from_counts(permits, usize::MAX, order)
    }
    /// Creates a bounded semaphore. Outstanding grants count towards the limit.
    pub const fn with_order_bounded(
        initial: usize,
        maximum: usize,
        order: WaitOrder,
    ) -> Result<Self, SemaphoreError> {
        if initial > maximum || maximum == 0 {
            return Err(SemaphoreError::CountOverflow);
        }
        Ok(Self::from_counts(initial, maximum, order))
    }
    const fn from_counts(available: usize, maximum: usize, order: WaitOrder) -> Self {
        Self {
            state: RawSpinLock::new(Permits {
                available,
                reserved: 0,
                queued: 0,
                maximum,
            }),
            waiters: WaitSet::new(order),
        }
    }
    fn check_context(&self) -> Result<(), SemaphoreError> {
        if self.waiters.order() == WaitOrder::Priority {
            crate::runtime::context::validate_task_context()?;
        }
        Ok(())
    }
    /// Attempts acquisition without consuming another task's reservation.
    pub fn try_down(&self) -> Result<bool, SemaphoreError> {
        self.check_context()?;
        Ok(self.state.lock_irqsave().take())
    }
    /// Grants one waiting task or makes one permit available.
    pub fn up(&self) -> Result<(), SemaphoreError> {
        self.check_context()?;
        let selected = self.state.lock_irqsave().release(&self.waiters)?;
        if let Some(node) = selected {
            deliver(node);
        }
        Ok(())
    }
    /// Waits without interruption until one permit is granted.
    pub fn down(&self) -> Result<(), SemaphoreError> {
        self.acquire(None, || false)
    }
    /// The interruption publisher must also wake this task.
    pub fn down_interruptible(
        &self,
        interrupted: impl FnMut() -> bool,
    ) -> Result<(), SemaphoreError> {
        self.acquire(None, interrupted)
    }
    /// Waits until the original absolute deadline, including across early wakes.
    pub fn down_until(&self, deadline: MonotonicDeadline) -> Result<(), SemaphoreError> {
        self.acquire(Some(deadline), || false)
    }
    fn acquire(
        &self,
        deadline: Option<MonotonicDeadline>,
        mut interrupted: impl FnMut() -> bool,
    ) -> Result<(), SemaphoreError> {
        current::validate_blocking_context()?;
        if self.state.lock_irqsave().take() {
            return Ok(());
        }
        let mut node = self
            .waiters
            .prepare(current::current_thread_handle()?.into_wake_handle());
        let park = loop {
            if let Some(error) = cancellation(deadline, interrupted()) {
                return Err(error);
            }
            if let CurrentParkStart::Prepared(park) = current::begin_current_park()? {
                break park;
            }
            if self.state.lock_irqsave().take() {
                return Ok(());
            }
        };
        node.start(&park);
        let queued = node.publish(&self.state, |permits| {
            if !permits.take() {
                permits.queued += 1;
                return true;
            }
            // An up raced park preparation. Reserve until cancellation of
            // the now-unnecessary park succeeds, just like a direct grant.
            permits.reserved += 1;
            false
        });
        let queued = match queued {
            Ok(queued) => queued,
            Err(error) => {
                park.cancel()?;
                return Err(error.into());
            }
        };
        let mut registration = Acquisition {
            semaphore: self,
            node,
            finished: false,
        };
        if !queued {
            park.cancel()?;
            return registration.finish(None).expect("reserved grant");
        }
        registration.wait(park, deadline, interrupted)
    }
}

impl Acquisition<'_> {
    fn wait(
        &mut self,
        mut park: current::PreparedCurrentPark,
        deadline: Option<MonotonicDeadline>,
        mut interrupted: impl FnMut() -> bool,
    ) -> Result<(), SemaphoreError> {
        loop {
            if let Some(end) = deadline
                && let Err(error) = park.arm_deadline(end)
            {
                let error = park.cancel().err().unwrap_or(error);
                return self
                    .finish(Some(error.into()))
                    .expect("timer failure resolves wait");
            }
            let result = park.commit();
            loop {
                let failure = match result {
                    Err(error) => Some(error.into()),
                    Ok(_) => cancellation(deadline, interrupted()),
                };
                if let Some(outcome) = self.finish(failure) {
                    return outcome;
                }
                match current::begin_current_park() {
                    Ok(CurrentParkStart::Notified) => continue,
                    Ok(CurrentParkStart::Prepared(next)) => {
                        park = next;
                        break;
                    }
                    Err(error) => {
                        return self
                            .finish(Some(error.into()))
                            .expect("park failure resolves wait");
                    }
                }
            }
            // Keep the original sequence across unrelated wakes. A grant in
            // the gap targets the retired generation and is consumed here.
            let queued = {
                let _state = self.semaphore.state.lock_irqsave();
                if self.node.queued() {
                    self.node.rearm(park.generation());
                    true
                } else {
                    false
                }
            };
            if !queued {
                park.cancel()?;
                return self.finish(None).expect("selected grant");
            }
        }
    }
}

fn cancellation(deadline: Option<MonotonicDeadline>, interrupted: bool) -> Option<SemaphoreError> {
    if interrupted {
        Some(SemaphoreError::Interrupted)
    } else if deadline.is_some_and(|end| task_runtime::monotonic_now().reached(end)) {
        Some(SemaphoreError::TimedOut)
    } else {
        None
    }
}

fn deliver(node: Arc<WaitRegistration>) {
    // Removal freezes the generation. A receiver may already have consumed
    // the grant and entered an unrelated park when this producer runs.
    let system = runtime_task_system().expect("registered waiter has a live scheduler");
    system.wake_park_generation(&node.wake.core, node.generation());
    if task_runtime::in_hard_irq() {
        system.retired_waiters.push(node);
        system.publish_resource_release_ready();
    }
}

struct Acquisition<'a> {
    semaphore: &'a Semaphore,
    node: Arc<WaitRegistration>,
    finished: bool,
}

impl Acquisition<'_> {
    fn finish(&mut self, failure: Option<SemaphoreError>) -> Option<Result<(), SemaphoreError>> {
        let mut state = self.semaphore.state.lock_irqsave();
        let result = if self.node.queued() {
            let error = failure?;
            state.cancel(&self.node);
            Err(error)
        } else {
            state.reserved -= 1;
            Ok(())
        };
        self.finished = true;
        Some(result)
    }
}
impl Drop for Acquisition<'_> {
    fn drop(&mut self) {
        let mut transfer = None;
        if !self.finished {
            let mut state = self.semaphore.state.lock_irqsave();
            if self.node.queued() {
                state.cancel(&self.node);
            } else {
                state.reserved -= 1;
                transfer = state.assign(&self.semaphore.waiters);
            }
        }
        self.node.unbind();
        if let Some(next) = transfer {
            deliver(next);
        }
    }
}
