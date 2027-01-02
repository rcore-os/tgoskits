//! Futex implementation.

use alloc::{borrow::Cow, collections::vec_deque::VecDeque, sync::Arc};
use core::{
    cmp::Ordering,
    sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering as AtomicOrdering, fence},
    time::Duration,
};

use ax_memory_addr::VirtAddr;
use ax_std::os::arceos::{
    task as scheduler,
    task::{
        thread::{
            ThreadWakeBatch,
            current::{CurrentParkDisposition, CurrentParkStart},
        },
        time::{MonotonicDeadline, MonotonicInstant},
    },
};
use ax_time::monotonic_time;

use crate::{
    mm::{AddrSpace, SharedFutexIdentity, SharedFutexRegion},
    sync::{Mutex, RawSpinLock},
    task::{ProcessData, UserTaskRef, future::WallClockWaiter, process_memory::ProcessMemoryShare},
    time::{ClockDeadline, ClockSnapshot},
};

mod observer;

use self::observer::{NoopObserver, WaitObserver};

const NESTED_FUTEX_BUCKET_LOCK_SUBCLASS: u32 = 1;
const FUTEX_BUCKET_COUNT: usize = 64;
/// Counts selected wait generations independently of coalesced scheduler wakes.
/// Linux futex_wake counts unqueued futex_q records even when wake_q_add_safe
/// finds the task already queued by another wake owner.
struct WakeBatch {
    tasks: ThreadWakeBatch,
    selected: usize,
}

impl WakeBatch {
    fn new() -> Self {
        Self {
            tasks: ThreadWakeBatch::new(),
            selected: 0,
        }
    }

    fn push(&mut self, wake: scheduler::thread::ThreadWakeHandle) {
        let _inserted = self.tasks.push(wake);
        self.selected += 1;
    }

    fn len(&self) -> usize {
        self.selected
    }
}

fn scheduler_monotonic_now() -> MonotonicInstant {
    MonotonicInstant::from_nanos(
        u64::try_from(monotonic_time().as_nanos())
            .expect("platform monotonic clock exceeds the nanosecond representation"),
    )
    .expect("platform monotonic clock exceeds the signed ktime domain")
}

fn wake_batch(wakes: WakeBatch) -> usize {
    wakes.tasks.wake_all();
    wakes.selected
}

/// Retry outcome from a futex operation's nofault user-memory phase.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FutexAccessError {
    /// The user word must be faulted in after releasing futex locks.
    UserFault,
    /// A bounded architecture atomic sequence should be retried.
    Retry,
    /// The futex operation failed without requiring a retry. `ENOMEM` is
    /// reported before waiter publication when the bounded queue cannot
    /// reserve its next slot.
    Operation(crate::Errno),
}

/// Failure to complete one serialized wait-queue attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FutexWaitError {
    /// The nofault condition check or scheduler park transaction failed.
    Access(FutexAccessError),
    /// A sticky scheduler wake was consumed before the domain waiter became
    /// authoritative, so the caller must discard its domain registration and
    /// retry the condition from the owning layer.
    SchedulerNotification,
}

impl From<FutexAccessError> for FutexWaitError {
    fn from(error: FutexAccessError) -> Self {
        Self::Access(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ParkNotificationAction {
    /// A scheduler notification is only a hint; the domain condition remains
    /// authoritative and must be observed again before publishing a waiter.
    RecheckCondition,
}

fn classify_park_notification(
    interrupted: bool,
    deadline_expired: bool,
) -> Result<ParkNotificationAction, FutexAccessError> {
    if interrupted {
        Err(FutexAccessError::Operation(crate::Errno::EINTR))
    } else if deadline_expired {
        Err(FutexAccessError::Operation(crate::Errno::ETIMEDOUT))
    } else {
        Ok(ParkNotificationAction::RecheckCondition)
    }
}

fn park_disposition_requires_condition_recheck(disposition: CurrentParkDisposition) -> bool {
    disposition == CurrentParkDisposition::NotifiedBeforeBlock
}

fn finish_infallible_wait(result: Result<bool, FutexWaitError>) -> crate::StarryResult<bool> {
    match result {
        Ok(waited) => Ok(waited),
        Err(FutexWaitError::SchedulerNotification) => Ok(false),
        Err(FutexWaitError::Access(FutexAccessError::Operation(errno))) => Err(errno.into()),
        Err(FutexWaitError::Access(FutexAccessError::UserFault | FutexAccessError::Retry)) => {
            unreachable!("infallible wait condition returned a nofault retry")
        }
    }
}

impl From<crate::StarryError> for FutexAccessError {
    fn from(error: crate::StarryError) -> Self {
        Self::Operation(error.linux_errno())
    }
}

fn map_park_error(error: scheduler::thread::TaskError) -> FutexAccessError {
    let error = match error {
        scheduler::thread::TaskError::TimerCapacity => crate::StarryError::NoMemory,
        scheduler::thread::TaskError::UnsafeContext => crate::StarryError::OperationNotPermitted,
        _ => crate::StarryError::BadState,
    };
    error.into()
}

fn reserve_waiter_slot<T>(
    queue: &mut VecDeque<T>,
    additional: usize,
) -> Result<(), FutexAccessError> {
    queue
        .try_reserve(additional)
        .map_err(|_| FutexAccessError::Operation(crate::Errno::ENOMEM))
}

/// Wait queue used by futex.
#[derive(Default)]
pub struct WaitQueue {
    // Queue mutation allocates and cancellation may enter the task scheduler.
    // User-memory conditions are nofault while this sleeping PI mutex is held;
    // page faults are resolved only after the guard is released.
    inner: Mutex<WaitQueueInner>,
}

#[derive(Default)]
struct WaitQueueInner {
    queue: VecDeque<Waiter>,
}

struct Waiter {
    task: UserTaskRef,
    bitset: u32,
    generation: u64,
}

const WAIT_IDLE: u8 = 0;
const WAIT_PREPARING: u8 = 1;
const WAIT_QUEUED: u8 = 2;
const WAIT_WOKEN: u8 = 3;
const WAIT_CANCELLED: u8 = 4;

/// Outcome of the cancellation side of the `WAIT_QUEUED` phase election.
///
/// [`ThreadWaitState::mark_cancelled`] and [`ThreadWaitState::mark_woken`]
/// both transition `WAIT_QUEUED` with a CAS, so exactly one side retires
/// the generation. A cancellation that loses must report
/// [`WaiterCancellation::AlreadyWoken`] so the caller completes the wait as
/// woken: the winning waker has already counted and queued its wake, and
/// reporting the wait as cancelled would silently drop it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WaiterCancellation {
    /// This caller retired the generation as cancelled.
    Cancelled,
    /// A waker had already elected this generation.
    AlreadyWoken,
}

impl WaiterCancellation {
    /// Whether a waker had already elected the generation.
    fn woken_by_waker(self) -> bool {
        self == Self::AlreadyWoken
    }
}

/// Generation-bearing wait state embedded in every Starry thread.
///
/// Queue entries retain a checked [`UserTaskRef`], so this storage cannot be
/// reclaimed while a waiter is linked. Only the current thread starts and
/// finishes a generation. Queue owners arbitrate wake, cancellation, and
/// requeue while holding the corresponding task-context PI mutex.
pub(crate) struct ThreadWaitState {
    generation: AtomicU64,
    phase: AtomicU8,
    // Requeue and cancellation only exchange one Arc-backed route record.
    // No IRQ path observes it and the guard is never held while taking the
    // table or wait-queue locks, so a short preemption-only spin lock is the
    // narrow capability this metadata needs.
    cleanup: RawSpinLock<Option<FutexWaitCleanup>>,
}

impl ThreadWaitState {
    /// Creates idle embedded wait state.
    pub(crate) const fn new() -> Self {
        Self {
            generation: AtomicU64::new(0),
            phase: AtomicU8::new(WAIT_IDLE),
            cleanup: RawSpinLock::new(None),
        }
    }

    fn begin(&self, cleanup: Option<FutexWaitCleanup>) -> Result<u64, FutexAccessError> {
        self.phase
            .compare_exchange(
                WAIT_IDLE,
                WAIT_PREPARING,
                AtomicOrdering::Acquire,
                AtomicOrdering::Relaxed,
            )
            .map_err(|_| FutexAccessError::Operation(crate::Errno::EFAULT))?;
        let generation = self
            .generation
            .fetch_add(1, AtomicOrdering::Relaxed)
            .wrapping_add(1);
        *self.cleanup.lock() = cleanup;
        self.phase.store(WAIT_QUEUED, AtomicOrdering::Release);
        Ok(generation)
    }

    fn is_generation(&self, generation: u64) -> bool {
        self.generation.load(AtomicOrdering::Acquire) == generation
    }

    fn is_woken(&self, generation: u64) -> bool {
        self.is_generation(generation) && self.phase.load(AtomicOrdering::Acquire) == WAIT_WOKEN
    }

    fn is_cancelled(&self, generation: u64) -> bool {
        !self.is_generation(generation)
            || self.phase.load(AtomicOrdering::Acquire) == WAIT_CANCELLED
    }

    fn mark_woken(&self, generation: u64) -> bool {
        self.is_generation(generation)
            && self
                .phase
                .compare_exchange(
                    WAIT_QUEUED,
                    WAIT_WOKEN,
                    AtomicOrdering::Release,
                    AtomicOrdering::Relaxed,
                )
                .is_ok()
    }

    /// Retires the wait `generation` as cancelled, reporting the phase
    /// election against [`ThreadWaitState::mark_woken`].
    fn mark_cancelled(&self, generation: u64) -> WaiterCancellation {
        if !self.is_generation(generation) {
            return WaiterCancellation::Cancelled;
        }
        match self.phase.compare_exchange(
            WAIT_QUEUED,
            WAIT_CANCELLED,
            AtomicOrdering::AcqRel,
            AtomicOrdering::Acquire,
        ) {
            Ok(_) => WaiterCancellation::Cancelled,
            Err(WAIT_WOKEN) => WaiterCancellation::AlreadyWoken,
            // A concurrent cancellation already retired this generation.
            Err(_) => WaiterCancellation::Cancelled,
        }
    }

    fn finish(&self, generation: u64) {
        if !self.is_generation(generation) {
            return;
        }
        *self.cleanup.lock() = None;
        let phase = self.phase.load(AtomicOrdering::Acquire);
        assert!(
            phase == WAIT_WOKEN || phase == WAIT_CANCELLED,
            "only a completed wait generation may return to idle"
        );
        self.phase.store(WAIT_IDLE, AtomicOrdering::Release);
    }

    fn set_cleanup_if_queued(&self, generation: u64, cleanup: FutexWaitCleanup) -> bool {
        let mut current = self.cleanup.lock();
        if !self.is_generation(generation)
            || self.phase.load(AtomicOrdering::Acquire) != WAIT_QUEUED
        {
            return false;
        }
        *current = Some(cleanup);
        true
    }

    fn remove_from_current_queue(&self, task: &UserTaskRef, generation: u64) -> bool {
        let Some(first) = self.cleanup.lock().clone() else {
            return false;
        };
        if first.remove_waiter(task, generation) {
            return true;
        }

        // Requeue publishes the new cleanup route before moving the waiter
        // while holding both buckets. A canceller may have sampled the old
        // route just before that publication; after marking the generation
        // cancelled no later requeue can win, so one route refresh is enough.
        let Some(current) = self.cleanup.lock().clone() else {
            return true;
        };
        if !first.same_route(&current) {
            current.remove_waiter(task, generation);
        }
        true
    }
}

impl Waiter {
    fn state(&self) -> &ThreadWaitState {
        self.task.as_thread().wait_state()
    }

    fn is_cancelled(&self) -> bool {
        self.state().is_cancelled(self.generation)
    }

    fn mark_woken(&self) -> bool {
        self.state().mark_woken(self.generation)
    }

    fn set_cleanup_if_queued(&self, cleanup: FutexWaitCleanup) -> bool {
        self.state().set_cleanup_if_queued(self.generation, cleanup)
    }

    fn matches(&self, task: &UserTaskRef, generation: u64) -> bool {
        self.generation == generation && self.task.id() == task.id()
    }
}

/// Identifies where a queued waiter must be removed if its wait is cancelled.
#[derive(Clone)]
pub struct FutexWaitCleanup {
    domain: FutexDomainOwner,
    key: FutexKey,
}

impl FutexWaitCleanup {
    fn remove_waiter(&self, task: &UserTaskRef, generation: u64) -> bool {
        self.domain
            .domain()
            .remove_waiter(&self.key, task, generation)
    }

    fn same_route(&self, other: &Self) -> bool {
        self.domain.same(&other.domain) && self.key.same(&other.key)
    }
}

impl WaitQueue {
    /// Creates a new `WaitQueue`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Waits if the given condition is met.
    ///
    /// Returns `false` when no waiter was committed, either because the
    /// condition cleared or because a sticky scheduler notification requires
    /// the condition owner to retry after discarding its temporary state.
    /// Queue capacity is reserved before scheduler park publication. A
    /// reservation failure returns `ENOMEM` without changing scheduler or
    /// waiter state; this Starry-specific bounded-queue extension is shared
    /// by futex, file-lock, and System V message-queue waiters.
    pub fn wait_if(
        &self,
        task: &UserTaskRef,
        bitset: u32,
        timeout: Option<Duration>,
        condition: impl FnOnce() -> bool + Unpin,
    ) -> crate::StarryResult<bool> {
        self.wait_if_with_cleanup(task, bitset, timeout, None, condition)
    }

    /// Waits with explicit futex-table cleanup metadata.
    ///
    /// This is used by futex requeue paths, where a waiter may be moved to a
    /// different wait queue before it times out or is interrupted.
    pub fn wait_if_with_cleanup(
        &self,
        task: &UserTaskRef,
        bitset: u32,
        timeout: Option<Duration>,
        cleanup: Option<FutexWaitCleanup>,
        condition: impl FnOnce() -> bool + Unpin,
    ) -> crate::StarryResult<bool> {
        finish_infallible_wait(self.wait_if_with_cleanup_nofault(
            task,
            bitset,
            timeout,
            cleanup,
            || Ok(condition()),
        ))
    }

    /// Waits while serializing a nofault user-word check with queue insertion.
    ///
    /// Architecture access retries remain [`FutexWaitError::Access`], while a
    /// scheduler wake-before-park is reported separately so callers do not
    /// confuse a scheduling hint with a user-memory fault protocol.
    /// The futex queue reserves capacity before the non-preemptible
    /// publication transaction. A failed reservation returns `ENOMEM` before
    /// a waiter or scheduler park is published.
    pub fn wait_if_with_cleanup_nofault(
        &self,
        task: &UserTaskRef,
        bitset: u32,
        timeout: Option<Duration>,
        cleanup: Option<FutexWaitCleanup>,
        condition: impl FnOnce() -> Result<bool, FutexAccessError> + Unpin,
    ) -> Result<bool, FutexWaitError> {
        self.wait_if_with_cleanup_nofault_with_task(
            || task.clone(),
            bitset,
            timeout,
            cleanup,
            condition,
        )
    }

    fn wait_if_with_cleanup_nofault_with_task(
        &self,
        task: impl FnOnce() -> UserTaskRef,
        bitset: u32,
        timeout: Option<Duration>,
        cleanup: Option<FutexWaitCleanup>,
        condition: impl FnOnce() -> Result<bool, FutexAccessError> + Unpin,
    ) -> Result<bool, FutexWaitError> {
        self.wait_if_impl(task, bitset, timeout, cleanup, condition, &mut NoopObserver)
    }

    fn wait_if_impl(
        &self,
        task: impl FnOnce() -> UserTaskRef,
        bitset: u32,
        timeout: Option<Duration>,
        cleanup: Option<FutexWaitCleanup>,
        condition: impl FnOnce() -> Result<bool, FutexAccessError> + Unpin,
        observer: &mut impl WaitObserver,
    ) -> Result<bool, FutexWaitError> {
        let deadline = timeout.map(|timeout| scheduler_monotonic_now().deadline_after(timeout));

        let (task, generation, mut park) = {
            let mut inner = self.inner.lock();
            if !condition()? {
                return Ok(false);
            }
            let task = task();
            reserve_waiter_slot(&mut inner.queue, 1)?;
            // Keep scheduler park preparation and domain-waiter publication
            // in one non-preemptible transaction. Linux holds the futex
            // hash-bucket lock across TASK_INTERRUPTIBLE publication and
            // futex_queue(), so a same-CPU producer cannot run between those
            // two steps and observe an incomplete waiter. The reservation is
            // completed before this guard is acquired because VecDeque growth
            // may sleep; its bounded allocation failure is reported as
            // ENOMEM instead of entering the publication transaction.
            let publication = scheduler::thread::current::begin_current_park_with_preempt_guard()
                .map_err(map_park_error)?;
            if matches!(publication.start(), CurrentParkStart::Notified) {
                let deadline_expired =
                    deadline.is_some_and(|deadline| scheduler_monotonic_now().reached(deadline));
                drop(inner);
                drop(publication);
                return match classify_park_notification(task.take_interrupt(), deadline_expired)? {
                    ParkNotificationAction::RecheckCondition => {
                        Err(FutexWaitError::SchedulerNotification)
                    }
                };
            }
            // Check pending task interruption after entering PARKING so a signal
            // whose scheduler notification was coalesced with or consumed by an
            // earlier wake cannot strand the thread in Blocked.
            if task.take_interrupt() {
                drop(inner);
                let CurrentParkStart::Prepared(park) = publication.into_start() else {
                    unreachable!("notified park was handled before waiter publication")
                };
                park.cancel().map_err(map_park_error)?;
                return Err(FutexAccessError::Operation(crate::Errno::EINTR).into());
            }
            let generation = match task.as_thread().wait_state().begin(cleanup) {
                Ok(generation) => generation,
                Err(error) => {
                    drop(inner);
                    let CurrentParkStart::Prepared(park) = publication.into_start() else {
                        unreachable!("notified park was handled before waiter publication")
                    };
                    park.cancel().map_err(map_park_error)?;
                    return Err(error.into());
                }
            };
            inner.queue.push_back(Waiter {
                task: task.clone(),
                bitset,
                generation,
            });
            drop(inner);
            let CurrentParkStart::Prepared(park) = publication.into_start() else {
                unreachable!("notified park was handled before waiter publication")
            };
            (task, generation, park)
        };

        loop {
            if let Some(deadline) = deadline
                && let Err(error) = park.arm_deadline(deadline)
            {
                let outcome = Self::cancel_waiter(self, &task, generation);
                if outcome.woken_by_waker() {
                    task.as_thread().wait_state().finish(generation);
                    let _ = park.cancel().map_err(map_park_error);
                    return Ok(true);
                }
                park.cancel().map_err(map_park_error)?;
                return Err(map_park_error(error).into());
            }

            let resume = match park.commit() {
                Ok(resume) => resume,
                Err(error) => {
                    if Self::cancel_waiter(self, &task, generation).woken_by_waker() {
                        task.as_thread().wait_state().finish(generation);
                        return Ok(true);
                    }
                    return Err(map_park_error(error).into());
                }
            };
            if task.as_thread().wait_state().is_woken(generation) {
                task.as_thread().wait_state().finish(generation);
                return Ok(true);
            }
            if task.interrupted() {
                if Self::cancel_waiter(self, &task, generation).woken_by_waker() {
                    task.as_thread().wait_state().finish(generation);
                    return Ok(true);
                }
                let _ = task.take_interrupt();
                return Err(FutexAccessError::Operation(crate::Errno::EINTR).into());
            }
            if resume.deadline_expired()
                || deadline.is_some_and(|deadline| scheduler_monotonic_now().reached(deadline))
            {
                if Self::cancel_waiter(self, &task, generation).woken_by_waker() {
                    task.as_thread().wait_state().finish(generation);
                    return Ok(true);
                }
                return Err(FutexAccessError::Operation(crate::Errno::ETIMEDOUT).into());
            }
            if park_disposition_requires_condition_recheck(resume.disposition()) {
                if Self::cancel_waiter(self, &task, generation).woken_by_waker() {
                    task.as_thread().wait_state().finish(generation);
                    return Ok(true);
                }
                return Err(FutexWaitError::SchedulerNotification);
            }

            observer.before_repark(&task);

            park = match self.begin_repark(&task, generation)? {
                CurrentParkStart::Notified
                    if task.as_thread().wait_state().is_woken(generation) =>
                {
                    task.as_thread().wait_state().finish(generation);
                    return Ok(true);
                }
                CurrentParkStart::Notified if task.interrupted() => {
                    if Self::cancel_waiter(self, &task, generation).woken_by_waker() {
                        task.as_thread().wait_state().finish(generation);
                        return Ok(true);
                    }
                    let _ = task.take_interrupt();
                    return Err(FutexAccessError::Operation(crate::Errno::EINTR).into());
                }
                CurrentParkStart::Notified => {
                    if Self::cancel_waiter(self, &task, generation).woken_by_waker() {
                        task.as_thread().wait_state().finish(generation);
                        return Ok(true);
                    }
                    let deadline_expired = deadline
                        .is_some_and(|deadline| scheduler_monotonic_now().reached(deadline));
                    return match classify_park_notification(false, deadline_expired)? {
                        ParkNotificationAction::RecheckCondition => {
                            Err(FutexWaitError::SchedulerNotification)
                        }
                    };
                }
                CurrentParkStart::Prepared(park) => {
                    observer.repark_prepared(&task);
                    if task.as_thread().wait_state().is_woken(generation) {
                        let park_result = park.cancel().map_err(map_park_error);
                        task.as_thread().wait_state().finish(generation);
                        park_result?;
                        return Ok(true);
                    }
                    if task.interrupted() {
                        // Leave ThreadState::Parking before acquiring the sleeping
                        // queue mutex in cancel_waiter, then arbitrate against a
                        // concurrent wake via the single WAIT_QUEUED CAS.
                        let park_result = park.cancel().map_err(map_park_error);
                        if park_result.is_ok() {
                            observer.before_interrupt_cancel(&task);
                        }
                        let outcome = Self::cancel_waiter(self, &task, generation);
                        park_result?;
                        if outcome.woken_by_waker() {
                            task.as_thread().wait_state().finish(generation);
                            return Ok(true);
                        }
                        let _ = task.take_interrupt();
                        return Err(FutexAccessError::Operation(crate::Errno::EINTR).into());
                    }
                    park
                }
            };
        }
    }

    /// Cancels the published waiter for `generation`, reporting whether a
    /// waker had already elected it. See [`cancel_futex_waiter`]: the woken
    /// case is finished as woken by the caller.
    fn cancel_waiter(queue: &Self, task: &UserTaskRef, generation: u64) -> WaiterCancellation {
        let state = task.as_thread().wait_state();
        let outcome = state.mark_cancelled(generation);
        if !state.remove_from_current_queue(task, generation) {
            queue.remove_waiter(task, generation);
        }
        if outcome == WaiterCancellation::Cancelled {
            state.finish(generation);
        }
        outcome
    }

    fn begin_repark(
        &self,
        task: &UserTaskRef,
        generation: u64,
    ) -> Result<CurrentParkStart, FutexAccessError> {
        Self::begin_repark_with(scheduler::thread::current::begin_current_park, || {
            Self::cancel_waiter(self, task, generation)
        })
    }

    fn begin_repark_with(
        begin: impl FnOnce() -> Result<CurrentParkStart, scheduler::thread::TaskError>,
        cleanup: impl FnOnce() -> WaiterCancellation,
    ) -> Result<CurrentParkStart, FutexAccessError> {
        match begin() {
            Ok(start) => Ok(start),
            Err(error) => {
                // A waker may have elected this generation while park setup
                // failed. Surface the sticky notification so the caller's
                // `Notified if is_woken` arm completes the wait as woken
                // instead of dropping an already counted wake.
                if cleanup().woken_by_waker() {
                    return Ok(CurrentParkStart::Notified);
                }
                Err(map_park_error(error))
            }
        }
    }

    fn wake_locked(queue: &mut VecDeque<Waiter>, count: usize, mask: u32, wakes: &mut WakeBatch) {
        let base = wakes.len();
        let mut index = 0;
        while index < queue.len() {
            if queue[index].is_cancelled() {
                queue.remove(index);
                continue;
            }
            if wakes.len() - base >= count || (queue[index].bitset & mask) == 0 {
                index += 1;
                continue;
            }
            let waiter = queue.remove(index).expect("waiter index checked");
            if waiter.mark_woken() {
                Self::push_wake(wakes, waiter);
            }
        }
    }

    fn push_wake(wakes: &mut WakeBatch, waiter: Waiter) {
        // mark_woken already selected this generation under its queue lock.
        // The task-level wake_q node may still belong to an earlier selector.
        wakes.push(waiter.task.into_wake_handle());
    }

    /// Wakes up at most `count` tasks whose bitset intersects with the given
    /// bitmask.
    pub fn wake(&self, count: usize, mask: u32) -> usize {
        let mut wakes = WakeBatch::new();
        {
            let mut inner = self.inner.lock();
            Self::wake_locked(&mut inner.queue, count, mask, &mut wakes);
        }

        wake_batch(wakes)
    }

    fn remove_waiter(&self, task: &UserTaskRef, generation: u64) -> bool {
        let mut inner = self.inner.lock();
        inner
            .queue
            .retain(|waiter| !waiter.matches(task, generation));
        inner.queue.is_empty()
    }
}

/// A key that uniquely identifies a futex in the system.
#[derive(Clone)]
pub(crate) enum FutexKey {
    /// A private futex follows Linux `current->mm`, not the process/TGID.
    Private { mm_generation: u64, address: usize },

    /// A shared futex follows a stable backing object and mapping offset.
    Shared { identity: SharedFutexIdentity },
}

/// Selects how a futex key should be resolved.
#[derive(Clone, Copy)]
pub enum FutexKeyMode {
    /// Always use the current process private futex table.
    Private,
    /// Use the VMA backend to detect shared futexes, otherwise private.
    Auto,
}

impl FutexKey {
    /// Creates a new `FutexKey`.
    fn new(aspace: &AddrSpace, mm_generation: u64, address: usize, mode: FutexKeyMode) -> Self {
        if matches!(mode, FutexKeyMode::Auto)
            && let Some(identity) = aspace.shared_futex_identity(VirtAddr::from_usize(address))
        {
            return Self::Shared { identity };
        }
        Self::Private {
            mm_generation,
            address,
        }
    }

    fn bucket_hash(&self) -> usize {
        match self {
            Self::Private {
                mm_generation,
                address,
            } => mix_futex_hash(*address, *mm_generation as usize),
            Self::Shared { identity } => {
                let region = match identity.region() {
                    SharedFutexRegion::SharedMemory(id) => id.get(),
                    SharedFutexRegion::File(id) => id.get(),
                };
                mix_futex_hash(identity.offset(), region as usize)
            }
        }
    }

    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Private {
                    mm_generation: left_mm,
                    address: left_address,
                },
                Self::Private {
                    mm_generation: right_mm,
                    address: right_address,
                },
            ) => left_mm == right_mm && left_address == right_address,
            (Self::Shared { identity: left }, Self::Shared { identity: right }) => left == right,
            _ => false,
        }
    }
}

fn mix_futex_hash(first: usize, second: usize) -> usize {
    let mut value = first ^ second.rotate_left(17);
    value ^= value >> 30;
    value = value.wrapping_mul(0xbf58_476d_1ce4_e5b9usize);
    value ^= value >> 27;
    value = value.wrapping_mul(0x94d0_49bb_1331_11ebusize);
    value ^ (value >> 31)
}

struct FutexBucketWaiter {
    key: FutexKey,
    waiter: Waiter,
}

struct FutexBucket {
    waiters: Mutex<VecDeque<FutexBucketWaiter>>,
    // Linux's futex hash bucket keeps a lockless waiter hint so wakeups can
    // avoid taking the bucket lock when no waiter can be present. The hint is
    // deliberately bucket-wide (not key-specific), and is only a fast-path
    // filter; the queue remains authoritative under `waiters`.
    pending: AtomicUsize,
}

impl FutexBucket {
    const fn new() -> Self {
        Self {
            waiters: Mutex::new(VecDeque::new()),
            pending: AtomicUsize::new(0),
        }
    }

    fn reserve_waiter(&self) -> FutexBucketReservation<'_> {
        self.pending.fetch_add(1, AtomicOrdering::Relaxed);
        // Publish the reservation before a producer is allowed to sample the
        // hint and skip the lock, matching Linux's waiter-before-wake barrier.
        fence(AtomicOrdering::SeqCst);
        FutexBucketReservation {
            bucket: self,
            linked: false,
        }
    }

    fn reserve_requeued_waiter(&self) {
        self.pending.fetch_add(1, AtomicOrdering::Relaxed);
        fence(AtomicOrdering::SeqCst);
    }

    fn waiter_removed(&self) {
        let previous = self.pending.fetch_sub(1, AtomicOrdering::Release);
        debug_assert!(previous > 0, "futex bucket waiter hint underflow");
    }

    fn has_pending_waiters(&self) -> bool {
        fence(AtomicOrdering::SeqCst);
        self.pending.load(AtomicOrdering::Acquire) != 0
    }
}

struct FutexBucketReservation<'a> {
    bucket: &'a FutexBucket,
    linked: bool,
}

impl FutexBucketReservation<'_> {
    fn commit(mut self) {
        self.linked = true;
    }
}

impl Drop for FutexBucketReservation<'_> {
    fn drop(&mut self) {
        if !self.linked {
            self.bucket.waiter_removed();
        }
    }
}

static NEXT_PRIVATE_FUTEX_DOMAIN: AtomicU64 = AtomicU64::new(1);
static SHARED_FUTEX_DOMAIN: FutexDomain = FutexDomain::new_shared();

/// Fixed Linux-style futex hash buckets owned by one mm generation.
pub(crate) struct FutexDomain {
    generation: u64,
    buckets: [FutexBucket; FUTEX_BUCKET_COUNT],
}

impl FutexDomain {
    const fn new_shared() -> Self {
        Self {
            generation: 0,
            buckets: [const { FutexBucket::new() }; FUTEX_BUCKET_COUNT],
        }
    }

    pub(crate) fn new_private() -> Self {
        let generation = NEXT_PRIVATE_FUTEX_DOMAIN.fetch_add(1, AtomicOrdering::Relaxed);
        assert_ne!(generation, 0, "private futex mm generation exhausted");
        Self {
            generation,
            buckets: [const { FutexBucket::new() }; FUTEX_BUCKET_COUNT],
        }
    }

    fn generation(&self) -> u64 {
        self.generation
    }

    fn bucket(&self, key: &FutexKey) -> (usize, &FutexBucket) {
        let index = key.bucket_hash() % FUTEX_BUCKET_COUNT;
        (index, &self.buckets[index])
    }

    fn remove_waiter(&self, key: &FutexKey, task: &UserTaskRef, generation: u64) -> bool {
        let (_, bucket) = self.bucket(key);
        let mut waiters = bucket.waiters.lock();
        let Some(index) = waiters
            .iter()
            .position(|entry| entry.key.same(key) && entry.waiter.matches(task, generation))
        else {
            return false;
        };
        waiters.remove(index);
        bucket.waiter_removed();
        true
    }
}

#[derive(Clone)]
enum FutexDomainOwner {
    Private(Arc<FutexDomain>),
    Shared,
}

impl FutexDomainOwner {
    fn domain(&self) -> &FutexDomain {
        match self {
            Self::Private(domain) => domain,
            Self::Shared => &SHARED_FUTEX_DOMAIN,
        }
    }

    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Private(left), Self::Private(right)) => Arc::ptr_eq(left, right),
            (Self::Shared, Self::Shared) => true,
            _ => false,
        }
    }
}

enum FutexDomainAccess<'a> {
    Private(Cow<'a, Arc<FutexDomain>>),
    Shared,
}

impl FutexDomainAccess<'_> {
    fn domain(&self) -> &FutexDomain {
        match self {
            Self::Private(domain) => domain,
            Self::Shared => &SHARED_FUTEX_DOMAIN,
        }
    }

    /// Retains the domain when a waiter route outlives syscall resolution.
    fn retained(&self) -> FutexDomainOwner {
        match self {
            Self::Private(domain) => FutexDomainOwner::Private(Arc::clone(domain.as_ref())),
            Self::Shared => FutexDomainOwner::Shared,
        }
    }
}

/// Futex ownership bound to one user execution loop's MM generation.
///
/// Sibling exec waits for this thread to leave the thread group, after which
/// it cannot issue another syscall. The caller rebuilds this binding alongside
/// the user execution context after its own exec handoff. Shared keys are still
/// re-resolved after a fault because VMA backing within the MM may have changed.
pub(crate) struct FutexContext<'task> {
    task: &'task UserTaskRef,
    memory: ProcessMemoryShare,
}

impl<'task> FutexContext<'task> {
    pub(crate) fn new(task: &'task UserTaskRef) -> Self {
        let memory = task.as_thread().proc_data.memory_share();
        Self { task, memory }
    }

    pub(crate) fn task(&self) -> &'task UserTaskRef {
        self.task
    }

    fn resolve_keys(
        &self,
        first_address: usize,
        second_address: Option<usize>,
        mode: FutexKeyMode,
    ) -> (FutexKey, Option<FutexKey>) {
        if matches!(mode, FutexKeyMode::Private) {
            let mm_generation = self.memory.private_futexes_ref().generation();
            return (
                FutexKey::Private {
                    mm_generation,
                    address: first_address,
                },
                second_address.map(|address| FutexKey::Private {
                    mm_generation,
                    address,
                }),
            );
        }

        let mm_pin = self.memory.aspace();
        let aspace = mm_pin.lock();
        let mm_generation = self.memory.private_futexes_ref().generation();
        (
            FutexKey::new(&aspace, mm_generation, first_address, mode),
            second_address.map(|address| FutexKey::new(&aspace, mm_generation, address, mode)),
        )
    }

    fn domain_for(&self, key: &FutexKey) -> FutexDomainAccess<'_> {
        match key {
            FutexKey::Private { .. } => {
                FutexDomainAccess::Private(Cow::Borrowed(self.memory.private_futexes_ref()))
            }
            FutexKey::Shared { .. } => FutexDomainAccess::Shared,
        }
    }

    pub(crate) fn resolve(&self, address: usize, mode: FutexKeyMode) -> ResolvedFutex<'_> {
        let (key, None) = self.resolve_keys(address, None, mode) else {
            unreachable!("single futex resolution returned a second key")
        };
        let domain = self.domain_for(&key);
        ResolvedFutex { key, domain }
    }

    pub(crate) fn resolve_pair(
        &self,
        first_address: usize,
        second_address: usize,
        mode: FutexKeyMode,
    ) -> (ResolvedFutex<'_>, ResolvedFutex<'_>) {
        let (first_key, Some(second_key)) =
            self.resolve_keys(first_address, Some(second_address), mode)
        else {
            unreachable!("paired futex resolution omitted the second key")
        };
        let first_domain = self.domain_for(&first_key);
        let second_domain = self.domain_for(&second_key);
        (
            ResolvedFutex {
                key: first_key,
                domain: first_domain,
            },
            ResolvedFutex {
                key: second_key,
                domain: second_domain,
            },
        )
    }
}

/// Key and ownership domain resolved together for one futex operation.
///
/// Synchronous resolution borrows its context's pinned domain. Exit-time
/// resolution and persistent waiter cleanup retain independent ownership.
pub(crate) struct ResolvedFutex<'a> {
    key: FutexKey,
    domain: FutexDomainAccess<'a>,
}

impl ResolvedFutex<'_> {
    fn cleanup(&self) -> FutexWaitCleanup {
        FutexWaitCleanup {
            domain: self.domain.retained(),
            key: self.key.clone(),
        }
    }

    pub(crate) fn wait_nofault_until(
        &self,
        task: &UserTaskRef,
        bitset: u32,
        deadline: Option<ClockDeadline>,
        condition: impl FnOnce() -> Result<bool, FutexAccessError> + Unpin,
    ) -> Result<bool, FutexWaitError> {
        self.wait_nofault_until_impl(task, bitset, deadline, condition, &mut NoopObserver)
    }

    fn wait_nofault_until_impl(
        &self,
        task: &UserTaskRef,
        bitset: u32,
        deadline: Option<ClockDeadline>,
        condition: impl FnOnce() -> Result<bool, FutexAccessError> + Unpin,
        observer: &mut impl WaitObserver,
    ) -> Result<bool, FutexWaitError> {
        let task = task.clone();
        // Event/waker allocation is restricted to absolute realtime waits and
        // occurs before taking the futex bucket or preparing a scheduler park.
        let mut clock_waiter = deadline
            .filter(|deadline| deadline.is_realtime())
            .map(|_| WallClockWaiter::new(&task));
        let (_, bucket) = self.domain.domain().bucket(&self.key);
        let (generation, mut park) = {
            let reservation = bucket.reserve_waiter();
            let mut waiters = bucket.waiters.lock();
            if !condition()? {
                return Ok(false);
            }
            // Complete queue growth before acquiring the publication guard.
            // This bounded allocation failure is surfaced as ENOMEM so no
            // allocator path can run while scheduler state is PARKING.
            reserve_waiter_slot(&mut waiters, 1)?;
            // Linux keeps the futex hash-bucket lock across TASK_INTERRUPTIBLE
            // publication and futex_queue(). Keep the equivalent Starry
            // scheduler and domain-queue publication non-preemptible so a
            // same-CPU producer cannot observe the task as parked before its
            // waiter is authoritative.
            let publication = scheduler::thread::current::begin_current_park_with_preempt_guard()
                .map_err(map_park_error)?;
            if matches!(publication.start(), CurrentParkStart::Notified) {
                let deadline_expired = deadline.is_some_and(|deadline| deadline.lag().is_some());
                drop(waiters);
                drop(publication);
                return match classify_park_notification(task.take_interrupt(), deadline_expired)? {
                    ParkNotificationAction::RecheckCondition => {
                        Err(FutexWaitError::SchedulerNotification)
                    }
                };
            }
            // Check pending task interruption after entering PARKING so a signal
            // whose scheduler notification was coalesced with or consumed by an
            // earlier wake cannot strand the thread in Blocked.
            if task.take_interrupt() {
                drop(waiters);
                let CurrentParkStart::Prepared(park) = publication.into_start() else {
                    unreachable!("notified park was handled before waiter publication")
                };
                park.cancel().map_err(map_park_error)?;
                return Err(FutexAccessError::Operation(crate::Errno::EINTR).into());
            }
            let generation = match task.as_thread().wait_state().begin(Some(self.cleanup())) {
                Ok(generation) => generation,
                Err(error) => {
                    drop(waiters);
                    let CurrentParkStart::Prepared(park) = publication.into_start() else {
                        unreachable!("notified park was handled before waiter publication")
                    };
                    park.cancel().map_err(map_park_error)?;
                    return Err(error.into());
                }
            };
            let CurrentParkStart::Prepared(prepared_park) = publication.start() else {
                unreachable!("notified park was handled before waiter publication")
            };
            observer.before_publish(prepared_park);
            waiters.push_back(FutexBucketWaiter {
                key: self.key.clone(),
                waiter: Waiter {
                    task: task.clone(),
                    bitset,
                    generation,
                },
            });
            reservation.commit();
            drop(waiters);
            let CurrentParkStart::Prepared(park) = publication.into_start() else {
                unreachable!("notified park was handled before waiter publication")
            };
            (generation, park)
        };

        loop {
            let mut clock_changed = clock_waiter.as_mut().is_some_and(WallClockWaiter::refresh);
            let scheduler_deadline = deadline.map(|deadline| {
                let monotonic = match deadline {
                    ClockDeadline::Monotonic(value) => value,
                    ClockDeadline::Realtime(_) => {
                        deadline.resolve_monotonic(ClockSnapshot::capture())
                    }
                };
                MonotonicDeadline::from_duration(monotonic)
            });
            if let Some(deadline) = scheduler_deadline
                && let Err(error) = park.arm_deadline(deadline)
            {
                let outcome = cancel_futex_waiter(&task, generation);
                if outcome.woken_by_waker() {
                    task.as_thread().wait_state().finish(generation);
                    let _ = park.cancel().map_err(map_park_error);
                    return Ok(true);
                }
                park.cancel().map_err(map_park_error)?;
                return Err(map_park_error(error).into());
            }

            let resume = match park.commit() {
                Ok(resume) => resume,
                Err(error) => {
                    if cancel_futex_waiter(&task, generation).woken_by_waker() {
                        task.as_thread().wait_state().finish(generation);
                        return Ok(true);
                    }
                    return Err(map_park_error(error).into());
                }
            };
            if task.as_thread().wait_state().is_woken(generation) {
                task.as_thread().wait_state().finish(generation);
                return Ok(true);
            }
            if task.interrupted() {
                if cancel_futex_waiter(&task, generation).woken_by_waker() {
                    task.as_thread().wait_state().finish(generation);
                    return Ok(true);
                }
                let _ = task.take_interrupt();
                return Err(FutexAccessError::Operation(crate::Errno::EINTR).into());
            }
            if deadline.is_some_and(|deadline| deadline.lag().is_some()) {
                if cancel_futex_waiter(&task, generation).woken_by_waker() {
                    task.as_thread().wait_state().finish(generation);
                    return Ok(true);
                }
                return Err(FutexAccessError::Operation(crate::Errno::ETIMEDOUT).into());
            }
            clock_changed |= clock_waiter.as_mut().is_some_and(WallClockWaiter::refresh);
            if !clock_changed && park_disposition_requires_condition_recheck(resume.disposition()) {
                if cancel_futex_waiter(&task, generation).woken_by_waker() {
                    task.as_thread().wait_state().finish(generation);
                    return Ok(true);
                }
                return Err(FutexWaitError::SchedulerNotification);
            }

            observer.before_repark(&task);

            park = loop {
                match scheduler::thread::current::begin_current_park() {
                    Ok(CurrentParkStart::Notified)
                        if task.as_thread().wait_state().is_woken(generation) =>
                    {
                        task.as_thread().wait_state().finish(generation);
                        return Ok(true);
                    }
                    Ok(CurrentParkStart::Notified) if task.interrupted() => {
                        if cancel_futex_waiter(&task, generation).woken_by_waker() {
                            task.as_thread().wait_state().finish(generation);
                            return Ok(true);
                        }
                        let _ = task.take_interrupt();
                        return Err(FutexAccessError::Operation(crate::Errno::EINTR).into());
                    }
                    Ok(CurrentParkStart::Notified) => {
                        clock_changed |=
                            clock_waiter.as_mut().is_some_and(WallClockWaiter::refresh);
                        if clock_changed
                            && !deadline.is_some_and(|deadline| deadline.lag().is_some())
                        {
                            // Keep the published domain waiter authoritative across
                            // clock changes; rechecking the user word could lose an
                            // already queued wait after userspace changed the word.
                            continue;
                        }
                        if cancel_futex_waiter(&task, generation).woken_by_waker() {
                            task.as_thread().wait_state().finish(generation);
                            return Ok(true);
                        }
                        let deadline_expired =
                            deadline.is_some_and(|deadline| deadline.lag().is_some());
                        return match classify_park_notification(false, deadline_expired)? {
                            ParkNotificationAction::RecheckCondition => {
                                Err(FutexWaitError::SchedulerNotification)
                            }
                        };
                    }
                    Ok(CurrentParkStart::Prepared(park)) => {
                        observer.repark_prepared(&task);
                        if task.as_thread().wait_state().is_woken(generation) {
                            let park_result = park.cancel().map_err(map_park_error);
                            task.as_thread().wait_state().finish(generation);
                            park_result?;
                            return Ok(true);
                        }
                        if task.interrupted() {
                            // Leave ThreadState::Parking before acquiring the sleeping
                            // bucket mutex in cancel_futex_waiter, then arbitrate against
                            // a concurrent wake via the single WAIT_QUEUED CAS.
                            let park_result = park.cancel().map_err(map_park_error);
                            if park_result.is_ok() {
                                observer.before_interrupt_cancel(&task);
                            }
                            let outcome = cancel_futex_waiter(&task, generation);
                            park_result?;
                            if outcome.woken_by_waker() {
                                task.as_thread().wait_state().finish(generation);
                                return Ok(true);
                            }
                            let _ = task.take_interrupt();
                            return Err(FutexAccessError::Operation(crate::Errno::EINTR).into());
                        }
                        break park;
                    }
                    Err(error) => {
                        if cancel_futex_waiter(&task, generation).woken_by_waker() {
                            task.as_thread().wait_state().finish(generation);
                            return Ok(true);
                        }
                        return Err(map_park_error(error).into());
                    }
                }
            };
        }
    }

    pub(crate) fn wake(&self, count: usize, mask: u32) -> usize {
        let (_, bucket) = self.domain.domain().bucket(&self.key);
        if count == 0 || mask == 0 || !bucket.has_pending_waiters() {
            return 0;
        }
        let mut wakes = WakeBatch::new();
        {
            let mut waiters = bucket.waiters.lock();
            collect_futex_wakes(bucket, &mut waiters, &self.key, count, mask, &mut wakes);
        }
        wake_batch(wakes)
    }

    pub(crate) fn requeue_to(
        &self,
        target: &Self,
        wake_count: usize,
        wake_mask: u32,
        requeue_count: usize,
        condition: impl FnOnce() -> Result<bool, FutexAccessError>,
    ) -> Result<Option<usize>, FutexAccessError> {
        let request = FutexRequeueRequest {
            wake_count,
            wake_mask,
            requeue_count,
        };
        let (_, source_bucket) = self.domain.domain().bucket(&self.key);
        let (_, target_bucket) = target.domain.domain().bucket(&target.key);
        let mut condition = Some(condition);
        let mut wakes = WakeBatch::new();

        let count =
            match core::ptr::from_ref(source_bucket).cmp(&core::ptr::from_ref(target_bucket)) {
                Ordering::Less => {
                    let mut source_waiters = source_bucket.waiters.lock();
                    let mut target_waiters = target_bucket
                        .waiters
                        .lock_nested(NESTED_FUTEX_BUCKET_LOCK_SUBCLASS);
                    if !condition.take().expect("condition used once")()? {
                        return Ok(None);
                    }
                    collect_futex_requeue(
                        (source_bucket, &mut source_waiters),
                        &self.key,
                        (target_bucket, &mut target_waiters),
                        target,
                        request,
                        &mut wakes,
                    )
                }
                Ordering::Greater => {
                    let mut target_waiters = target_bucket.waiters.lock();
                    let mut source_waiters = source_bucket
                        .waiters
                        .lock_nested(NESTED_FUTEX_BUCKET_LOCK_SUBCLASS);
                    if !condition.take().expect("condition used once")()? {
                        return Ok(None);
                    }
                    collect_futex_requeue(
                        (source_bucket, &mut source_waiters),
                        &self.key,
                        (target_bucket, &mut target_waiters),
                        target,
                        request,
                        &mut wakes,
                    )
                }
                Ordering::Equal => {
                    let mut waiters = source_bucket.waiters.lock();
                    if !condition.take().expect("condition used once")()? {
                        return Ok(None);
                    }
                    collect_futex_requeue_same_bucket(
                        source_bucket,
                        &mut waiters,
                        &self.key,
                        target,
                        request,
                        &mut wakes,
                    )
                }
            };
        let woken = wake_batch(wakes);
        debug_assert!(count >= woken);
        Ok(Some(count))
    }

    pub(crate) fn wake_op(
        &self,
        wake_count: usize,
        target: &Self,
        wake2_count: usize,
        condition: impl FnOnce() -> Result<bool, FutexAccessError>,
    ) -> Result<usize, FutexAccessError> {
        let (_, source_bucket) = self.domain.domain().bucket(&self.key);
        let (_, target_bucket) = target.domain.domain().bucket(&target.key);
        let mut condition = Some(condition);
        let mut wakes = WakeBatch::new();
        match core::ptr::from_ref(source_bucket).cmp(&core::ptr::from_ref(target_bucket)) {
            Ordering::Less => {
                let mut source_waiters = source_bucket.waiters.lock();
                let mut target_waiters = target_bucket
                    .waiters
                    .lock_nested(NESTED_FUTEX_BUCKET_LOCK_SUBCLASS);
                let wake_second = condition.take().expect("condition used once")()?;
                collect_futex_wakes(
                    source_bucket,
                    &mut source_waiters,
                    &self.key,
                    wake_count,
                    u32::MAX,
                    &mut wakes,
                );
                if wake_second {
                    collect_futex_wakes(
                        target_bucket,
                        &mut target_waiters,
                        &target.key,
                        wake2_count,
                        u32::MAX,
                        &mut wakes,
                    );
                }
            }
            Ordering::Greater => {
                let mut target_waiters = target_bucket.waiters.lock();
                let mut source_waiters = source_bucket
                    .waiters
                    .lock_nested(NESTED_FUTEX_BUCKET_LOCK_SUBCLASS);
                let wake_second = condition.take().expect("condition used once")()?;
                collect_futex_wakes(
                    source_bucket,
                    &mut source_waiters,
                    &self.key,
                    wake_count,
                    u32::MAX,
                    &mut wakes,
                );
                if wake_second {
                    collect_futex_wakes(
                        target_bucket,
                        &mut target_waiters,
                        &target.key,
                        wake2_count,
                        u32::MAX,
                        &mut wakes,
                    );
                }
            }
            Ordering::Equal => {
                let mut waiters = source_bucket.waiters.lock();
                let wake_second = condition.take().expect("condition used once")()?;
                collect_futex_wakes(
                    source_bucket,
                    &mut waiters,
                    &self.key,
                    wake_count,
                    u32::MAX,
                    &mut wakes,
                );
                if wake_second {
                    collect_futex_wakes(
                        source_bucket,
                        &mut waiters,
                        &target.key,
                        wake2_count,
                        u32::MAX,
                        &mut wakes,
                    );
                }
            }
        }
        Ok(wake_batch(wakes))
    }
}

/// Cancels the published futex waiter for `generation`, reporting whether a
/// waker had already elected it. The woken case is finished as woken by the
/// caller, so a wake that `FUTEX_WAKE` already counted is never discarded as
/// a cancellation.
fn cancel_futex_waiter(task: &UserTaskRef, generation: u64) -> WaiterCancellation {
    let state = task.as_thread().wait_state();
    let outcome = state.mark_cancelled(generation);
    let _ = state.remove_from_current_queue(task, generation);
    if outcome == WaiterCancellation::Cancelled {
        state.finish(generation);
    }
    outcome
}

fn collect_futex_wakes(
    bucket: &FutexBucket,
    waiters: &mut VecDeque<FutexBucketWaiter>,
    key: &FutexKey,
    count: usize,
    mask: u32,
    wakes: &mut WakeBatch,
) {
    let base = wakes.len();
    let mut index = 0;
    while index < waiters.len() {
        if waiters[index].waiter.is_cancelled() {
            waiters.remove(index);
            bucket.waiter_removed();
            continue;
        }
        if !waiters[index].key.same(key)
            || wakes.len() - base >= count
            || (waiters[index].waiter.bitset & mask) == 0
        {
            index += 1;
            continue;
        }
        let waiter = waiters
            .remove(index)
            .expect("futex waiter index checked")
            .waiter;
        bucket.waiter_removed();
        if waiter.mark_woken() {
            WaitQueue::push_wake(wakes, waiter);
        }
    }
}

fn collect_futex_requeue(
    source_queue: (&FutexBucket, &mut VecDeque<FutexBucketWaiter>),
    source_key: &FutexKey,
    target_queue: (&FutexBucket, &mut VecDeque<FutexBucketWaiter>),
    target: &ResolvedFutex<'_>,
    request: FutexRequeueRequest,
    wakes: &mut WakeBatch,
) -> usize {
    let (source_bucket, source) = source_queue;
    let (target_bucket, target_waiters) = target_queue;
    let wake_base = wakes.len();
    collect_futex_wakes(
        source_bucket,
        source,
        source_key,
        request.wake_count,
        request.wake_mask,
        wakes,
    );
    let woken = wakes.len() - wake_base;
    let mut requeued = 0;
    let mut index = 0;
    while index < source.len() && requeued < request.requeue_count {
        if source[index].waiter.is_cancelled() {
            source.remove(index);
            source_bucket.waiter_removed();
            continue;
        }
        if !source[index].key.same(source_key) {
            index += 1;
            continue;
        }
        if !source[index].waiter.set_cleanup_if_queued(target.cleanup()) {
            index += 1;
            continue;
        }
        // Publish the target-bucket hint before unlinking the source entry.
        // A concurrent wake may observe the hint and wait for this bucket
        // lock, but can never miss the entry once the lock is released.
        target_bucket.reserve_requeued_waiter();
        let mut entry = source.remove(index).expect("futex waiter index checked");
        source_bucket.waiter_removed();
        entry.key = target.key.clone();
        target_waiters.push_back(entry);
        requeued += 1;
    }
    woken + requeued
}

fn collect_futex_requeue_same_bucket(
    bucket: &FutexBucket,
    waiters: &mut VecDeque<FutexBucketWaiter>,
    source_key: &FutexKey,
    target: &ResolvedFutex<'_>,
    request: FutexRequeueRequest,
    wakes: &mut WakeBatch,
) -> usize {
    let wake_base = wakes.len();
    collect_futex_wakes(
        bucket,
        waiters,
        source_key,
        request.wake_count,
        request.wake_mask,
        wakes,
    );
    let woken = wakes.len() - wake_base;
    // Ordinary Linux requeue counts selected waiters even if the key stays
    // unchanged. Only PI requeue rejects identical source and target keys.
    let mut requeued = 0;
    for entry in waiters.iter_mut() {
        if requeued == request.requeue_count {
            break;
        }
        if entry.key.same(source_key)
            && !entry.waiter.is_cancelled()
            && entry.waiter.set_cleanup_if_queued(target.cleanup())
        {
            entry.key = target.key.clone();
            requeued += 1;
        }
    }
    woken + requeued
}

#[derive(Clone, Copy)]
struct FutexRequeueRequest {
    wake_count: usize,
    wake_mask: u32,
    requeue_count: usize,
}

/// Resolves an exit-time futex against the exiting process's captured mm.
pub(crate) fn resolve_futex_for_process_teardown(
    proc_data: &ProcessData,
    address: usize,
) -> ResolvedFutex<'static> {
    let memory = proc_data.memory_share();
    let private = memory.private_futexes();
    let aspace = memory.aspace();
    let key = FutexKey::new(
        &aspace.lock(),
        private.generation(),
        address,
        FutexKeyMode::Auto,
    );
    let domain = match key {
        FutexKey::Private { .. } => FutexDomainAccess::Private(Cow::Owned(private)),
        FutexKey::Shared { .. } => FutexDomainAccess::Shared,
    };
    ResolvedFutex { key, domain }
}

#[cfg(all(test, axtest))]
mod axtests;

#[cfg(all(test, not(axtest)))]
mod tests;
