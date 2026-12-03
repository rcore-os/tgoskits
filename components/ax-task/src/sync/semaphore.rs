//! Counting semaphores with raw IRQ-safe metadata and ordinary task waits.

use alloc::{collections::VecDeque, sync::Arc};
use core::sync::atomic::{AtomicBool, Ordering};

use super::RawSpinLock;
use crate::{
    runtime::task_runtime,
    sched::SchedulePolicy,
    thread::{
        TaskError, ThreadWakeHandle,
        current::{self, CurrentParkStart},
    },
    time::MonotonicDeadline,
};

/// A counting semaphore without priority inheritance or task ownership.
///
/// `up` and `try_down` are IRQ-safe. Blocking acquisition is task-only and
/// grants queued waiters in FIFO order without allowing a new caller to steal
/// a published grant.
pub struct Semaphore {
    state: RawSpinLock<SemaphoreState>,
}

/// A counting semaphore that grants FIFO/RR waiters by base RT priority.
///
/// Blocking acquisition snapshots the caller's base scheduling policy before
/// consuming or reserving a permit. Higher RT priorities receive the next
/// handoff; equal priorities keep registration order. `set_policy` and PI
/// donation do not reorder an existing registration.
///
/// `up` and `try_down` keep the [`Semaphore`] IRQ-safe contract. Blocking
/// acquisition is task-only and rejects base policies other than FIFO or RR.
/// Strict priority ordering can starve low-priority waiters; use [`Semaphore`]
/// for resources that require fair progress. Registration inserts into a
/// snapshot-ordered queue under the semaphore lock, so an IRQ producer of a
/// contended instance can wait for an O(N) insertion; this does not promise a
/// fixed IRQ latency bound.
pub struct RtSemaphore {
    semaphore: Semaphore,
}

struct SemaphoreState {
    permits: usize,
    waiters: VecDeque<Arc<SemaphoreWaiter>>,
}
struct SemaphoreWaiter {
    /// Snapshot of the FIFO/RR priority; zero marks a default FIFO waiter.
    priority: u8,
    wake: ThreadWakeHandle,
    granted: AtomicBool,
    handoff_complete: AtomicBool,
}

/// Failure to acquire or release a counting semaphore.
#[derive(Debug, thiserror::Error)]
pub enum SemaphoreError {
    /// The task's interruption predicate became true before a grant.
    #[error("semaphore wait interrupted")]
    Interrupted,
    /// The absolute deadline expired before a grant.
    #[error("semaphore wait timed out")]
    TimedOut,
    /// The available permit count cannot be incremented.
    #[error("semaphore permit count overflow")]
    CountOverflow,
    /// The scheduler rejected the caller's context or park transaction.
    #[error(transparent)]
    Task(#[from] TaskError),
}

/// Failure to acquire an [`RtSemaphore`].
#[derive(Debug, thiserror::Error)]
pub enum RtSemaphoreError {
    /// Blocking acquisition requires a FIFO or round-robin base policy.
    #[error("real-time semaphore requires a FIFO or round-robin base policy, found {0:?}")]
    UnsupportedPolicy(SchedulePolicy),
    /// The wait failed after the caller's policy was accepted.
    #[error(transparent)]
    Wait(#[from] SemaphoreError),
}

impl From<TaskError> for RtSemaphoreError {
    fn from(error: TaskError) -> Self {
        Self::Wait(error.into())
    }
}

struct SemaphoreRegistration<'a> {
    semaphore: &'a Semaphore,
    waiter: Arc<SemaphoreWaiter>,
    consumed: bool,
}

impl Semaphore {
    /// Creates a semaphore with `permits` initially available grants.
    pub const fn new(permits: usize) -> Self {
        Self {
            state: RawSpinLock::new(SemaphoreState {
                permits,
                waiters: VecDeque::new(),
            }),
        }
    }

    /// Consumes one available permit without blocking, including in IRQ context.
    pub fn try_down(&self) -> bool {
        let mut state = self.state.lock_irqsave();
        if state.permits == 0 {
            return false;
        }
        state.permits -= 1;
        true
    }

    /// Releases a permit or directly grants the oldest queued waiter.
    pub fn up(&self) -> Result<(), SemaphoreError> {
        // Like Linux wake_q flushing, keep the producer executing until the
        // post-lock wake and queue-reference release are both complete.
        let _preempt = crate::runtime::lock::PreemptScope::enter();
        let waiter = {
            let mut state = self.state.lock_irqsave();
            if let Some(waiter) = state.waiters.pop_front() {
                waiter.granted.store(true, Ordering::Release);
                Some(waiter)
            } else {
                state.permits = state
                    .permits
                    .checked_add(1)
                    .ok_or(SemaphoreError::CountOverflow)?;
                None
            }
        };
        if let Some(waiter) = waiter {
            // Borrow the pre-existing task-context wake reference. IRQ release
            // neither clones nor destroys a ThreadWakeHandle.
            waiter.wake.wake();
            let _state = self.state.lock_irqsave();
            waiter.handoff_complete.store(true, Ordering::Release);
            // The receiver holds its registration reference until it observes
            // handoff_complete under this lock. It may drop that reference
            // immediately after this decrement, but the decrement itself
            // cannot be final.
            debug_assert!(
                Arc::strong_count(&waiter) > 1,
                "semaphore handoff released the final waiter reference in up()"
            );
            drop(waiter);
        }
        Ok(())
    }

    /// Waits without interruption until one permit is granted.
    pub fn down(&self) -> Result<(), SemaphoreError> {
        self.acquire(None, || false)
    }

    /// Waits until a permit is granted or an ordinary wake observes interruption.
    /// The interruption publisher must also wake this task.
    pub fn down_interruptible(
        &self,
        interrupted: impl FnMut() -> bool,
    ) -> Result<(), SemaphoreError> {
        self.acquire(None, interrupted)
    }

    /// Waits for a permit until an absolute monotonic deadline.
    pub fn down_until(&self, deadline: MonotonicDeadline) -> Result<(), SemaphoreError> {
        self.acquire(Some(deadline), || false)
    }

    fn acquire(
        &self,
        deadline: Option<MonotonicDeadline>,
        interrupted: impl FnMut() -> bool,
    ) -> Result<(), SemaphoreError> {
        current::validate_blocking_context()?;
        if self.try_down() {
            return Ok(());
        }
        let wake = current::current_thread_handle()?.into_wake_handle();
        self.acquire_registered(0, wake, deadline, interrupted)
    }

    fn acquire_registered(
        &self,
        priority: u8,
        wake: ThreadWakeHandle,
        deadline: Option<MonotonicDeadline>,
        mut interrupted: impl FnMut() -> bool,
    ) -> Result<(), SemaphoreError> {
        let mut registration = SemaphoreRegistration {
            semaphore: self,
            consumed: false,
            waiter: Arc::new(SemaphoreWaiter {
                priority,
                wake,
                granted: AtomicBool::new(false),
                handoff_complete: AtomicBool::new(false),
            }),
        };
        if self.enqueue(&registration.waiter) {
            return Ok(());
        }
        loop {
            let interruption = interrupted();
            let expired =
                deadline.is_some_and(|deadline| task_runtime::monotonic_now().reached(deadline));
            {
                let mut state = self.state.lock_irqsave();
                if registration.waiter.granted.load(Ordering::Acquire) {
                    if registration.waiter.handoff_complete.load(Ordering::Acquire) {
                        #[cfg(feature = "fault-injection")]
                        if FAIL_NEXT_GRANTED_ACQUISITION
                            .compare_exchange(
                                current::current_thread_id()?.as_u64(),
                                0,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            )
                            .is_ok()
                        {
                            return Err(TaskError::TimerCapacity.into());
                        }
                        registration.consumed = true;
                        return Ok(());
                    }
                    drop(state);
                    core::hint::spin_loop();
                    continue;
                }
                if interruption || expired {
                    // Grant versus cancellation is decided by the same raw
                    // lock; Drop must not race a late grant after this choice.
                    registration.remove_locked(&mut state);
                    return Err(if interruption {
                        SemaphoreError::Interrupted
                    } else {
                        SemaphoreError::TimedOut
                    });
                }
            }
            let CurrentParkStart::Prepared(mut park) = current::begin_current_park()? else {
                continue;
            };
            let granted = {
                let _state = self.state.lock_irqsave();
                registration.waiter.granted.load(Ordering::Acquire)
            };
            if granted {
                park.cancel()?;
                continue;
            }
            if let Some(deadline) = deadline
                && let Err(error) = arm_wait_deadline(&mut park, deadline)
            {
                park.cancel()?;
                return Err(error.into());
            }
            park.commit()?;
        }
    }

    /// Returns true if a permit became available before registration.
    fn enqueue(&self, waiter: &Arc<SemaphoreWaiter>) -> bool {
        let mut replacement = VecDeque::new();
        loop {
            let mut state = self.state.lock_irqsave();
            if state.permits != 0 {
                state.permits -= 1;
                return true;
            }
            if state.waiters.len() < state.waiters.capacity() {
                queue_waiter(&mut state.waiters, waiter);
                return false;
            }
            if replacement.capacity() > state.waiters.len() {
                replacement.append(&mut state.waiters);
                core::mem::swap(&mut state.waiters, &mut replacement);
                queue_waiter(&mut state.waiters, waiter);
                return false;
            }
            let capacity = state
                .waiters
                .len()
                .checked_add(1)
                .expect("waiter count exhausted");
            drop(state);
            // Allocation and destruction of replacement storage are task-only.
            replacement = VecDeque::with_capacity(capacity);
        }
    }
}

impl RtSemaphore {
    /// Creates a priority-granting semaphore with `permits` available grants.
    pub const fn new(permits: usize) -> Self {
        Self {
            semaphore: Semaphore::new(permits),
        }
    }

    /// Consumes one available permit without blocking, including in IRQ context.
    ///
    /// This never registers a waiter, inspects the caller's policy, or takes a
    /// grant already reserved for a queued waiter.
    pub fn try_down(&self) -> bool {
        self.semaphore.try_down()
    }

    /// Releases a permit to the highest-priority queued waiter, or to the
    /// public count when no waiter is registered.
    pub fn up(&self) -> Result<(), SemaphoreError> {
        self.semaphore.up()
    }

    /// Waits without interruption until one permit is granted.
    pub fn down(&self) -> Result<(), RtSemaphoreError> {
        self.acquire_priority(None, || false)
    }

    /// Waits until a permit is granted or an ordinary wake observes interruption.
    /// The interruption publisher must also wake this task.
    pub fn down_interruptible(
        &self,
        interrupted: impl FnMut() -> bool,
    ) -> Result<(), RtSemaphoreError> {
        self.acquire_priority(None, interrupted)
    }

    /// Waits for a permit until an absolute monotonic deadline.
    pub fn down_until(&self, deadline: MonotonicDeadline) -> Result<(), RtSemaphoreError> {
        self.acquire_priority(Some(deadline), || false)
    }

    fn acquire_priority(
        &self,
        deadline: Option<MonotonicDeadline>,
        interrupted: impl FnMut() -> bool,
    ) -> Result<(), RtSemaphoreError> {
        current::validate_blocking_context()?;
        // Read the scheduler core directly so a permit-fast acquisition does
        // not take an external management lease. The core becomes the wake
        // capability only when this call must actually block.
        let core = current::current_thread_core_arc()?;
        // Snapshot the base policy once, before touching the permit count. PI
        // donation and later policy changes never affect this registration key.
        let policy = core.base_policy_snapshot();
        let priority = match policy {
            SchedulePolicy::Fifo { priority } | SchedulePolicy::RoundRobin { priority, .. } => {
                priority.get()
            }
            _ => return Err(RtSemaphoreError::UnsupportedPolicy(policy)),
        };
        if self.semaphore.try_down() {
            return Ok(());
        }
        let wake = ThreadWakeHandle::from_core(core);
        self.semaphore
            .acquire_registered(priority, wake, deadline, interrupted)?;
        Ok(())
    }
}

/// Inserts `waiter` after every queued waiter whose snapshot priority is at
/// least as large. Equal keys therefore retain actual registration order.
///
/// Priority insertion scans under the semaphore's IRQ-safe state lock, so it is
/// O(N) and does not establish a fixed IRQ latency bound.
fn queue_waiter(waiters: &mut VecDeque<Arc<SemaphoreWaiter>>, waiter: &Arc<SemaphoreWaiter>) {
    if waiter.priority == 0 {
        waiters.push_back(Arc::clone(waiter));
        return;
    }
    let index = waiters
        .iter()
        .position(|queued| queued.priority < waiter.priority)
        .unwrap_or(waiters.len());
    waiters.insert(index, Arc::clone(waiter));
}

#[cfg(feature = "fault-injection")]
static FAIL_NEXT_TIMER: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

#[cfg(feature = "fault-injection")]
static FAIL_NEXT_GRANTED_ACQUISITION: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

#[cfg(feature = "fault-injection")]
/// Injects the next semaphore timer-registration failure for a real-runtime test.
pub fn fail_next_semaphore_timer_registration() {
    FAIL_NEXT_TIMER.store(
        current::current_thread_id()
            .expect("timer fault probe requires a task")
            .as_u64(),
        Ordering::Release,
    );
}

#[cfg(feature = "fault-injection")]
/// Injects a failure in the next already-granted semaphore acquisition.
///
/// The waiter observes its reserved handoff, then exits before consuming it.
pub fn fail_next_semaphore_granted_acquisition() {
    FAIL_NEXT_GRANTED_ACQUISITION.store(
        current::current_thread_id()
            .expect("grant fault probe requires a task")
            .as_u64(),
        Ordering::Release,
    );
}

fn arm_wait_deadline(
    park: &mut current::PreparedCurrentPark,
    deadline: MonotonicDeadline,
) -> Result<(), TaskError> {
    #[cfg(feature = "fault-injection")]
    if FAIL_NEXT_TIMER
        .compare_exchange(
            current::current_thread_id()?.as_u64(),
            0,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
    {
        return Err(TaskError::TimerCapacity);
    }
    park.arm_deadline(deadline)
}

impl SemaphoreRegistration<'_> {
    fn remove_locked(&self, state: &mut SemaphoreState) {
        if let Some(index) = state
            .waiters
            .iter()
            .position(|waiter| Arc::ptr_eq(waiter, &self.waiter))
        {
            state.waiters.remove(index);
        }
    }
}

impl Drop for SemaphoreRegistration<'_> {
    fn drop(&mut self) {
        let restore = loop {
            let mut state = self.semaphore.state.lock_irqsave();
            self.remove_locked(&mut state);
            let granted = self.waiter.granted.load(Ordering::Acquire);
            if granted && !self.waiter.handoff_complete.load(Ordering::Acquire) {
                drop(state);
                core::hint::spin_loop();
                continue;
            }
            break !self.consumed && granted;
        };
        if restore {
            self.semaphore
                .up()
                .expect("a cancelled acquisition must return its reserved permit");
        }
    }
}
