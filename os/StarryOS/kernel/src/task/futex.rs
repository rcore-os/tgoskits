//! Futex implementation.

use alloc::{borrow::Cow, collections::vec_deque::VecDeque, sync::Arc};
use core::{
    cmp::Ordering,
    sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering as AtomicOrdering, fence},
    time::Duration,
};

use ax_memory_addr::VirtAddr;
use ax_runtime::hal::time::monotonic_time;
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

use crate::{
    mm::{AddrSpace, SharedFutexIdentity, SharedFutexRegion},
    sync::{LockdepMutexExt, Mutex, RawSpinLock},
    task::{ProcessData, UserTaskRef, future::WallClockWaiter, process_memory::ProcessMemoryShare},
    time::{ClockDeadline, ClockSnapshot},
};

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

fn reserve_waiter_slot<T>(queue: &mut VecDeque<T>, additional: usize) -> Result<(), FutexAccessError> {
    queue
        .try_reserve(additional)
        .map_err(|_| FutexAccessError::Operation(crate::Errno::ENOMEM))
}

#[cfg(axtest)]
const FUTEX_PUBLICATION_PROBE_ARMED: u8 = 1;
#[cfg(axtest)]
const FUTEX_PUBLICATION_PROBE_GUARDED: u8 = 2;
#[cfg(axtest)]
const FUTEX_PUBLICATION_PROBE_UNGUARDED: u8 = 3;
#[cfg(axtest)]
const FUTEX_PUBLICATION_PROBE_PASSED: u8 = 4;
#[cfg(axtest)]
const FUTEX_PUBLICATION_PROBE_FAILED: u8 = 5;

#[cfg(axtest)]
static FUTEX_PUBLICATION_PROBE: AtomicU8 = AtomicU8::new(0);

#[cfg(axtest)]
fn futex_publication_probe(wake: &scheduler::thread::ThreadWakeHandle) {
    if FUTEX_PUBLICATION_PROBE
        .compare_exchange(
            FUTEX_PUBLICATION_PROBE_ARMED,
            0,
            AtomicOrdering::AcqRel,
            AtomicOrdering::Relaxed,
        )
        .is_err()
    {
        return;
    }
    let guarded = scheduler::thread::current::validate_blocking_context().is_err();
    FUTEX_PUBLICATION_PROBE.store(
        if guarded {
            FUTEX_PUBLICATION_PROBE_GUARDED
        } else {
            FUTEX_PUBLICATION_PROBE_UNGUARDED
        },
        AtomicOrdering::Release,
    );
    // Inject the wake before the domain waiter is linked. The scheduler must
    // retain it as a sticky park notification so the test does not depend on
    // a timing window or a second task.
    let _ = wake.wake();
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

    fn mark_cancelled(&self, generation: u64) {
        if self.is_generation(generation) {
            let _ = self.phase.compare_exchange(
                WAIT_QUEUED,
                WAIT_CANCELLED,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
            );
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

enum WaitParkStart<P> {
    Notified,
    Prepared(P),
}

trait WaitQueueDomain {
    type Task: Clone;
    type QueueGuard<'a>
    where
        Self: 'a;
    type Pub;
    type Park;

    fn lock_queue(&self) -> Self::QueueGuard<'_>;
    fn reserve_slot(&self, guard: &mut Self::QueueGuard<'_>) -> Result<(), FutexAccessError>;
    fn push_waiter(&self, guard: &mut Self::QueueGuard<'_>, task: Self::Task, bitset: u32, generation: u64);
    fn cancel_waiter(&self, task: &Self::Task, generation: u64);
    fn wait_state(task: &Self::Task) -> &ThreadWaitState;
    fn take_interrupt(task: &Self::Task) -> bool;
    fn begin_park_guarded(&self, task: &Self::Task) -> Result<Self::Pub, FutexAccessError>;
    fn pub_is_notified(pub_guard: &Self::Pub) -> bool;
    fn pub_into_start(pub_guard: Self::Pub) -> WaitParkStart<Self::Park>;
    fn begin_repark(&self, task: &Self::Task) -> Result<WaitParkStart<Self::Park>, FutexAccessError>;
    fn commit_park(park: Self::Park, deadline: Option<MonotonicDeadline>) -> Result<(bool, CurrentParkDisposition), FutexAccessError>;
    fn cancel_park(park: Self::Park) -> Result<(), FutexAccessError>;
}

impl WaitQueueDomain for WaitQueue {
    type Task = UserTaskRef;
    type QueueGuard<'a> = crate::sync::MutexGuard<'a, WaitQueueInner>;
    type Pub = scheduler::thread::current::CurrentParkPublication;
    type Park = scheduler::thread::current::PreparedCurrentPark;

    fn lock_queue(&self) -> Self::QueueGuard<'_> { self.inner.lock() }
    fn reserve_slot(&self, guard: &mut Self::QueueGuard<'_>) -> Result<(), FutexAccessError> { reserve_waiter_slot(&mut guard.queue, 1) }
    fn push_waiter(&self, guard: &mut Self::QueueGuard<'_>, task: Self::Task, bitset: u32, generation: u64) {
        guard.queue.push_back(Waiter { task, bitset, generation });
    }
    fn cancel_waiter(&self, task: &Self::Task, generation: u64) { Self::cancel_waiter(self, task, generation); }
    fn wait_state(task: &Self::Task) -> &ThreadWaitState { task.as_thread().wait_state() }
    fn take_interrupt(task: &Self::Task) -> bool { task.take_interrupt() }
    fn begin_park_guarded(&self, _task: &Self::Task) -> Result<Self::Pub, FutexAccessError> {
        scheduler::thread::current::begin_current_park_with_preempt_guard().map_err(map_park_error)
    }
    fn pub_is_notified(pub_guard: &Self::Pub) -> bool {
        matches!(pub_guard.start(), CurrentParkStart::Notified)
    }
    fn pub_into_start(pub_guard: Self::Pub) -> WaitParkStart<Self::Park> {
        match pub_guard.into_start() {
            CurrentParkStart::Notified => WaitParkStart::Notified,
            CurrentParkStart::Prepared(park) => WaitParkStart::Prepared(park),
        }
    }
    fn begin_repark(&self, _task: &Self::Task) -> Result<WaitParkStart<Self::Park>, FutexAccessError> {
        match scheduler::thread::current::begin_current_park().map_err(map_park_error)? {
            CurrentParkStart::Notified => Ok(WaitParkStart::Notified),
            CurrentParkStart::Prepared(park) => Ok(WaitParkStart::Prepared(park)),
        }
    }
    fn commit_park(mut park: Self::Park, deadline: Option<MonotonicDeadline>) -> Result<(bool, CurrentParkDisposition), FutexAccessError> {
        if let Some(d) = deadline
            && let Err(e) = park.arm_deadline(d)
        {
            park.cancel().map_err(map_park_error)?;
            return Err(map_park_error(e));
        }
        let resume = park.commit().map_err(map_park_error)?;
        Ok((resume.deadline_expired() || deadline.is_some_and(|d| scheduler_monotonic_now().reached(d)), resume.disposition()))
    }
    fn cancel_park(park: Self::Park) -> Result<(), FutexAccessError> { park.cancel().map_err(map_park_error) }
}

fn run_wait_if_transaction<D: WaitQueueDomain>(
    domain: &D,
    task: impl FnOnce() -> D::Task,
    bitset: u32,
    deadline: Option<MonotonicDeadline>,
    cleanup: Option<FutexWaitCleanup>,
    condition: impl FnOnce() -> Result<bool, FutexAccessError> + Unpin,
) -> Result<bool, FutexWaitError> {
    let (task, generation, mut park) = {
        let mut inner = domain.lock_queue();
        if !condition()? {
            return Ok(false);
        }
        let task = task();
        // Pre-reserve queue capacity before entering PARKING so VecDeque growth
        // cannot sleep while holding the publication preempt guard.
        domain.reserve_slot(&mut inner)?;
        let publication = domain.begin_park_guarded(&task)?;
        if D::pub_is_notified(&publication) {
            let deadline_expired = deadline.is_some_and(|d| scheduler_monotonic_now().reached(d));
            drop(inner);
            drop(publication);
            return match classify_park_notification(D::take_interrupt(&task), deadline_expired)? {
                ParkNotificationAction::RecheckCondition => Err(FutexWaitError::SchedulerNotification),
            };
        }
        // Check pending task interruption after entering PARKING so a signal
        // whose scheduler notification was coalesced with or consumed by an
        // earlier domain wake cannot strand the thread in Blocked.
        if D::take_interrupt(&task) {
            drop(inner);
            let WaitParkStart::Prepared(park) = D::pub_into_start(publication) else {
                unreachable!("notified park was handled before waiter publication")
            };
            D::cancel_park(park)?;
            return Err(FutexAccessError::Operation(crate::Errno::EINTR).into());
        }
        let generation = match D::wait_state(&task).begin(cleanup) {
            Ok(generation) => generation,
            Err(error) => {
                drop(inner);
                let WaitParkStart::Prepared(park) = D::pub_into_start(publication) else {
                    unreachable!("notified park was handled before waiter publication")
                };
                D::cancel_park(park)?;
                return Err(error.into());
            }
        };
        domain.push_waiter(&mut inner, task.clone(), bitset, generation);
        drop(inner);
        let WaitParkStart::Prepared(park) = D::pub_into_start(publication) else {
            unreachable!("notified park was handled before waiter publication")
        };
        (task, generation, park)
    };

    loop {
        let (deadline_expired, disposition) = match D::commit_park(park, deadline) {
            Ok(resume) => resume,
            Err(error) => {
                domain.cancel_waiter(&task, generation);
                return Err(error.into());
            }
        };
        if D::wait_state(&task).is_woken(generation) {
            D::wait_state(&task).finish(generation);
            return Ok(true);
        }
        if D::take_interrupt(&task) {
            domain.cancel_waiter(&task, generation);
            return Err(FutexAccessError::Operation(crate::Errno::EINTR).into());
        }
        if deadline_expired {
            domain.cancel_waiter(&task, generation);
            return Err(FutexAccessError::Operation(crate::Errno::ETIMEDOUT).into());
        }
        if park_disposition_requires_condition_recheck(disposition) {
            domain.cancel_waiter(&task, generation);
            return Err(FutexWaitError::SchedulerNotification);
        }

        park = match domain.begin_repark(&task) {
            Ok(WaitParkStart::Notified) if D::wait_state(&task).is_woken(generation) => {
                D::wait_state(&task).finish(generation);
                return Ok(true);
            }
            Ok(WaitParkStart::Notified) if D::take_interrupt(&task) => {
                domain.cancel_waiter(&task, generation);
                return Err(FutexAccessError::Operation(crate::Errno::EINTR).into());
            }
            Ok(WaitParkStart::Notified) => {
                domain.cancel_waiter(&task, generation);
                let deadline_expired = deadline.is_some_and(|d| scheduler_monotonic_now().reached(d));
                return match classify_park_notification(false, deadline_expired)? {
                    ParkNotificationAction::RecheckCondition => Err(FutexWaitError::SchedulerNotification),
                };
            }
            Ok(WaitParkStart::Prepared(park)) => {
                if D::wait_state(&task).is_woken(generation) {
                    D::wait_state(&task).finish(generation);
                    D::cancel_park(park)?;
                    return Ok(true);
                }
                if D::take_interrupt(&task) {
                    domain.cancel_waiter(&task, generation);
                    D::cancel_park(park)?;
                    return Err(FutexAccessError::Operation(crate::Errno::EINTR).into());
                }
                park
            }
            Err(error) => {
                domain.cancel_waiter(&task, generation);
                return Err(error.into());
            }
        };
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
        let deadline = timeout.map(|t| scheduler_monotonic_now().deadline_after(t));
        run_wait_if_transaction(self, task, bitset, deadline, cleanup, condition)
    }

    fn cancel_waiter(queue: &Self, task: &UserTaskRef, generation: u64) {
        let state = task.as_thread().wait_state();
        state.mark_cancelled(generation);
        if !state.remove_from_current_queue(task, generation) {
            queue.remove_waiter(task, generation);
        }
        state.finish(generation);
    }

    #[cfg(axtest)]
    fn begin_repark_with(
        begin: impl FnOnce() -> Result<CurrentParkStart, scheduler::thread::TaskError>,
        cleanup: impl FnOnce(),
    ) -> Result<CurrentParkStart, FutexAccessError> {
        match begin() {
            Ok(start) => Ok(start),
            Err(error) => {
                cleanup();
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
            let publication =
                scheduler::thread::current::begin_current_park_with_preempt_guard()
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
            #[cfg(axtest)]
            let publication_wake = match publication.start() {
                CurrentParkStart::Prepared(park) => park.wake_handle(),
                CurrentParkStart::Notified => {
                    unreachable!("notified park was handled before waiter publication")
                }
            };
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
            #[cfg(axtest)]
            {
                futex_publication_probe(&publication_wake);
                drop(publication_wake);
            }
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
                cancel_futex_waiter(&task, generation);
                park.cancel().map_err(map_park_error)?;
                return Err(map_park_error(error).into());
            }

            let resume = match park.commit() {
                Ok(resume) => resume,
                Err(error) => {
                    cancel_futex_waiter(&task, generation);
                    return Err(map_park_error(error).into());
                }
            };
            if task.as_thread().wait_state().is_woken(generation) {
                task.as_thread().wait_state().finish(generation);
                return Ok(true);
            }
            if task.take_interrupt() {
                cancel_futex_waiter(&task, generation);
                return Err(FutexAccessError::Operation(crate::Errno::EINTR).into());
            }
            if deadline.is_some_and(|deadline| deadline.lag().is_some()) {
                cancel_futex_waiter(&task, generation);
                return Err(FutexAccessError::Operation(crate::Errno::ETIMEDOUT).into());
            }
            clock_changed |= clock_waiter.as_mut().is_some_and(WallClockWaiter::refresh);
            if !clock_changed && park_disposition_requires_condition_recheck(resume.disposition()) {
                cancel_futex_waiter(&task, generation);
                return Err(FutexWaitError::SchedulerNotification);
            }

            park = loop {
                match scheduler::thread::current::begin_current_park() {
                    Ok(CurrentParkStart::Notified)
                        if task.as_thread().wait_state().is_woken(generation) =>
                    {
                        task.as_thread().wait_state().finish(generation);
                        return Ok(true);
                    }
                    Ok(CurrentParkStart::Notified) if task.take_interrupt() => {
                        cancel_futex_waiter(&task, generation);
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
                        cancel_futex_waiter(&task, generation);
                        let deadline_expired =
                            deadline.is_some_and(|deadline| deadline.lag().is_some());
                        return match classify_park_notification(false, deadline_expired)? {
                            ParkNotificationAction::RecheckCondition => {
                                Err(FutexWaitError::SchedulerNotification)
                            }
                        };
                    }
                    Ok(CurrentParkStart::Prepared(park)) => {
                        if task.as_thread().wait_state().is_woken(generation) {
                            task.as_thread().wait_state().finish(generation);
                            park.cancel().map_err(map_park_error)?;
                            return Ok(true);
                        }
                        if task.take_interrupt() {
                            cancel_futex_waiter(&task, generation);
                            park.cancel().map_err(map_park_error)?;
                            return Err(FutexAccessError::Operation(crate::Errno::EINTR).into());
                        }
                        break park;
                    }
                    Err(error) => {
                        cancel_futex_waiter(&task, generation);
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

fn cancel_futex_waiter(task: &UserTaskRef, generation: u64) {
    let state = task.as_thread().wait_state();
    state.mark_cancelled(generation);
    let _ = state.remove_from_current_queue(task, generation);
    state.finish(generation);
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

#[cfg(axtest)]
fn empty_wake_op_leaves_fixed_buckets_empty_for_test() -> bool {
    let domain = Arc::new(FutexDomain::new_private());
    let source = ResolvedFutex {
        key: FutexKey::Private {
            mm_generation: domain.generation(),
            address: 0x1000,
        },
        domain: FutexDomainAccess::Private(Cow::Owned(domain.clone())),
    };
    let target = ResolvedFutex {
        key: FutexKey::Private {
            mm_generation: domain.generation(),
            address: 0x2000,
        },
        domain: FutexDomainAccess::Private(Cow::Owned(domain.clone())),
    };
    assert_eq!(source.wake_op(0, &target, 0, || Ok(false)), Ok(0));
    domain
        .buckets
        .iter()
        .all(|bucket| bucket.waiters.lock().is_empty())
}

#[cfg(axtest)]
fn futex_nofault_failure_is_transactional_for_test() -> bool {
    let wait_queue = WaitQueue::new();
    let wait_result = wait_queue.wait_if_with_cleanup_nofault_with_task(
        || panic!("a failed nofault condition must not clone a user task"),
        u32::MAX,
        None,
        None,
        || Err(FutexAccessError::UserFault),
    );
    if wait_result != Err(FutexWaitError::Access(FutexAccessError::UserFault))
        || !wait_queue.inner.lock().queue.is_empty()
    {
        return false;
    }

    let domain = Arc::new(FutexDomain::new_private());
    let source = ResolvedFutex {
        key: FutexKey::Private {
            mm_generation: domain.generation(),
            address: 0x1000,
        },
        domain: FutexDomainAccess::Private(Cow::Owned(domain.clone())),
    };
    let target = ResolvedFutex {
        key: FutexKey::Private {
            mm_generation: domain.generation(),
            address: 0x2000,
        },
        domain: FutexDomainAccess::Private(Cow::Owned(domain.clone())),
    };

    if source.wake_op(1, &target, 1, || Err(FutexAccessError::UserFault))
        != Err(FutexAccessError::UserFault)
        || source.requeue_to(&target, 1, u32::MAX, 1, || Err(FutexAccessError::Retry))
            != Err(FutexAccessError::Retry)
    {
        return false;
    }

    domain.buckets.iter().all(|bucket| {
        bucket
            .waiters
            .try_lock()
            .is_some_and(|waiters| waiters.is_empty())
    })
}

#[cfg(axtest)]
fn futex_keys_follow_mm_and_backing_identity_for_test() -> bool {
    let first_mm = FutexDomain::new_private();
    let second_mm = FutexDomain::new_private();
    let first = FutexKey::Private {
        mm_generation: first_mm.generation(),
        address: 0x1000,
    };
    let same_mm = FutexKey::Private {
        mm_generation: first_mm.generation(),
        address: 0x1000,
    };
    let other_mm = FutexKey::Private {
        mm_generation: second_mm.generation(),
        address: 0x1000,
    };
    let make_shared = || {
        let start = VirtAddr::from(0x1000);
        let object = Arc::new(crate::mm::SharedMemoryObject::allocate(0x1000, 0x1000).unwrap());
        let operation = crate::mm::MappingOperation::new_shared(start, object);
        FutexKey::Shared {
            identity: operation.shared_futex_identity(start + 0x20).unwrap(),
        }
    };
    let same_file = make_shared();
    let alias = same_file.clone();
    let different_file = make_shared();

    first.same(&same_mm)
        && !first.same(&other_mm)
        && same_file.same(&alias)
        && !same_file.same(&different_file)
}

#[cfg(axtest)]
fn false_wait_condition_short_circuits_for_test() -> bool {
    let queue = WaitQueue::new();
    queue.wait_if_with_cleanup_nofault_with_task(
        || panic!("false futex condition attempted to clone a user task"),
        u32::MAX,
        None,
        None,
        || Ok(false),
    ) == Ok(false)
}

#[cfg(axtest)]
fn park_prepare_error_cleans_waiter_for_test() -> bool {
    let linked = AtomicUsize::new(1);
    let result = WaitQueue::begin_repark_with(
        || Err(scheduler::thread::TaskError::RuntimeFailure(0x4655_5458)),
        || {
            linked.store(0, AtomicOrdering::Release);
        },
    );
    result.is_err() && linked.load(AtomicOrdering::Acquire) == 0
}

#[cfg(axtest)]
fn waiter_reservation_failure_is_transactional_for_test() -> bool {
    let bucket = FutexBucket::new();
    let reservation = bucket.reserve_waiter();
    let mut waiters = bucket.waiters.lock();
    let result = reserve_waiter_slot(&mut waiters, usize::MAX);
    let queue_is_empty = waiters.is_empty();
    drop(waiters);
    drop(reservation);
    result == Err(FutexAccessError::Operation(crate::Errno::ENOMEM))
        && queue_is_empty
        && !bucket.has_pending_waiters()
}

#[cfg(axtest)]
fn futex_publication_guard_is_transactional_for_test() -> bool {
    use alloc::{string::String, sync::Arc, vec::Vec};

    use crate::{
        namespace::NsProxy,
        task::{
            PidReservation, PidReservationKind, Process, ProcessData, ProcessDataInit,
            ProcessImage, ROOT_PID_NS, Tgid, Tid, TidNumber, Thread, UserThreadOptions,
            prepare_user_thread,
        },
    };

    let reservation = PidReservation::reserve(&ROOT_PID_NS, PidReservationKind::ProcessLeader)
        .expect("futex publication probe must reserve a test identity");
    let identity = reservation.identity();
    let tid = identity
        .acquire_role::<Tid>()
        .expect("futex publication probe must reserve a TID");
    let tgid = identity
        .acquire_role::<Tgid>()
        .expect("futex publication probe must reserve a TGID");
    let mut aspace = crate::mm::new_user_aspace_empty().expect("test MM must be allocated");
    crate::mm::copy_from_kernel(&mut aspace).expect("test MM must retain kernel mappings");
    let mm = crate::mm::MmHandle::from_arc(Arc::new(crate::sync::Mutex::new(aspace)))
        .expect("test MM identity must be unique");
    let parent = TidNumber::from(identity.root_number());
    let process = ProcessData::new(
        Process::new_for_axtest(identity.clone()),
        identity.clone(),
        tgid,
        ProcessDataInit::new(
            ProcessImage::new(
                String::new(),
                Arc::new(Vec::new()),
                Arc::new(Vec::new()),
                Vec::new(),
                String::from("/"),
                String::from("/"),
            ),
            mm,
            Arc::default(),
            NsProxy::new_root(),
            None,
            parent,
        ),
    );
    let thread = Thread::new(
        identity,
        tid,
        process,
        None,
        Default::default(),
        scope_local::Scope::new(),
    )
    .expect("futex publication probe must create a test thread");

    FUTEX_PUBLICATION_PROBE.store(FUTEX_PUBLICATION_PROBE_ARMED, AtomicOrdering::Release);
    let task = prepare_user_thread(
        || {
            let task = crate::task::current_user_task();
            let context = FutexContext::new(&task);
            let resolved = context.resolve(0x1000, FutexKeyMode::Private);
            let wait_result = resolved.wait_nofault_until(&task, u32::MAX, None, || Ok(true));
            let (_, bucket) = resolved.domain.domain().bucket(&resolved.key);
            let queue_empty = bucket.waiters.lock().is_empty();
            let probe = FUTEX_PUBLICATION_PROBE.load(AtomicOrdering::Acquire);
            let clean = !bucket.has_pending_waiters();
            let passed = probe == FUTEX_PUBLICATION_PROBE_GUARDED
                && matches!(wait_result, Err(FutexWaitError::SchedulerNotification))
                && queue_empty
                && clean;
            FUTEX_PUBLICATION_PROBE.store(
                if passed {
                    FUTEX_PUBLICATION_PROBE_PASSED
                } else {
                    FUTEX_PUBLICATION_PROBE_FAILED
                },
                AtomicOrdering::Release,
            );
        },
        thread,
        UserThreadOptions::new("futex-publication-probe")
            .expect("futex publication probe must create a task name"),
    )
    .expect("futex publication probe must prepare a task")
    .stage()
    .expect("futex publication probe must stage a task")
    .activate();
    let _exit_code = task.join();
    drop(reservation);
    FUTEX_PUBLICATION_PROBE.load(AtomicOrdering::Acquire) == FUTEX_PUBLICATION_PROBE_PASSED
}

#[cfg(axtest)]
fn park_notification_rechecks_condition_for_test() -> bool {
    matches!(
        classify_park_notification(false, false),
        Ok(ParkNotificationAction::RecheckCondition)
    ) && classify_park_notification(true, false)
        == Err(FutexAccessError::Operation(crate::Errno::EINTR))
        && classify_park_notification(false, true)
            == Err(FutexAccessError::Operation(crate::Errno::ETIMEDOUT))
        && matches!(
            finish_infallible_wait(Err(FutexWaitError::SchedulerNotification)),
            Ok(false)
        )
        && park_disposition_requires_condition_recheck(CurrentParkDisposition::NotifiedBeforeBlock)
        && !park_disposition_requires_condition_recheck(CurrentParkDisposition::BlockedAndResumed)
}

#[cfg(all(test, axtest))]
mod axtests {
    use ax_memory_addr::{MemoryAddr, PAGE_SIZE_4K, VirtAddr};
    use ax_runtime::hal::paging::MappingFlags;

    use super::*;
    use crate::mm::{MappingOperation, SharedMemoryObject};

    #[axtest::axtest]
    fn coalesced_scheduler_wake_still_counts_each_selected_wait() {
        let prepared = ax_runtime::thread::builder("futex-wake-coalescing".into())
            .prepare(|| panic!("a wake batch must not activate a new thread"))
            .unwrap();
        let handle = prepared.thread_handle();
        let mut first = WakeBatch::new();
        let mut second = WakeBatch::new();
        // A task may observe WAIT_WOKEN and begin another generation before
        // the first selector drains its task-level wake_q node.
        first.push(handle.wake_handle());
        second.push(handle.wake_handle());
        let second_count = wake_batch(second);
        let first_count = wake_batch(first);
        drop(prepared);
        handle.join().unwrap();
        assert_eq!(first_count, 1);
        assert_eq!(
            second_count, 1,
            "coalescing scheduler delivery must not erase a selected futex wait"
        );
    }

    #[axtest::axtest]
    fn empty_wake_op_leaves_fixed_buckets_empty() {
        assert!(super::empty_wake_op_leaves_fixed_buckets_empty_for_test());
    }

    #[axtest::axtest]
    fn nofault_failure_is_transactional() {
        assert!(super::futex_nofault_failure_is_transactional_for_test());
    }

    #[axtest::axtest]
    fn keys_follow_mm_and_backing_identity() {
        assert!(super::futex_keys_follow_mm_and_backing_identity_for_test());
    }

    #[axtest::axtest]
    fn false_wait_condition_short_circuits() {
        assert!(super::false_wait_condition_short_circuits_for_test());
    }

    #[axtest::axtest]
    fn park_prepare_error_cleans_waiter() {
        assert!(super::park_prepare_error_cleans_waiter_for_test());
    }

    #[axtest::axtest]
    fn waiter_reservation_failure_is_transactional() {
        assert!(super::waiter_reservation_failure_is_transactional_for_test());
    }

    #[axtest::axtest]
    fn futex_publication_guard_is_transactional() {
        assert!(super::futex_publication_guard_is_transactional_for_test());
    }

    #[axtest::axtest]
    fn park_notification_rechecks_condition() {
        assert!(super::park_notification_rechecks_condition_for_test());
    }
    fn shared_offset(key: FutexKey) -> usize {
        match key {
            FutexKey::Shared { identity } => identity.offset(),
            FutexKey::Private { .. } => panic!("shared mapping produced a private futex key"),
        }
    }

    #[axtest::axtest]
    fn shared_futex_key_survives_vma_split() {
        let start = VirtAddr::from_usize(0x7100_0000);
        let second_page = start.checked_add(PAGE_SIZE_4K).unwrap();
        let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
        let pages = Arc::new(SharedMemoryObject::allocate(PAGE_SIZE_4K * 2, PAGE_SIZE_4K).unwrap());
        let mut aspace = AddrSpace::new_empty(start, PAGE_SIZE_4K * 2).unwrap();
        aspace
            .map(
                start,
                PAGE_SIZE_4K * 2,
                flags,
                false,
                MappingOperation::new_shared(start, pages),
            )
            .unwrap();

        let before = shared_offset(FutexKey::new(
            &aspace,
            0,
            second_page.as_usize(),
            FutexKeyMode::Auto,
        ));
        aspace
            .protect(
                second_page,
                PAGE_SIZE_4K,
                MappingFlags::READ | MappingFlags::USER,
            )
            .unwrap();
        let after = shared_offset(FutexKey::new(
            &aspace,
            0,
            second_page.as_usize(),
            FutexKeyMode::Auto,
        ));

        aspace.reset_uninstalled_for_loader().unwrap();
        assert_eq!(before, after, "VMA split changed shared futex identity");
    }
}

#[cfg(all(test, not(axtest)))]
mod wake_ordering_tests {
    use loom::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering, fence},
        },
        thread,
    };

    // The wake_q store/load litmus: a coalesced selector must not be paired
    // with a drainer that misses the state published before that selection.
    #[test]
    fn coalesced_wake_observes_published_state() {
        loom::model(|| {
            let linked = Arc::new(AtomicBool::new(true));
            let wakeable = Arc::new(AtomicBool::new(false));
            let selector = {
                let linked = linked.clone();
                let wakeable = wakeable.clone();
                thread::spawn(move || {
                    wakeable.store(true, Ordering::Release);
                    fence(Ordering::SeqCst);
                    linked
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_err()
                })
            };
            let drainer = thread::spawn(move || {
                linked.store(false, Ordering::Release);
                fence(Ordering::SeqCst);
                wakeable.load(Ordering::Acquire)
            });
            let coalesced = selector.join().unwrap();
            let observed = drainer.join().unwrap();
            assert!(
                !coalesced || observed,
                "coalesced wake missed the published wait state"
            );
        });
    }
}

#[cfg(all(test, not(axtest)))]
mod wait_interrupt_tests {
    use alloc::{collections::VecDeque, sync::Arc};
    use core::{cell::RefCell, sync::atomic::{AtomicU16, Ordering}};
    use std::sync::Mutex as StdMutex;

    use ax_std::os::arceos::task::{thread::current::CurrentParkDisposition, time::MonotonicDeadline};

    use super::{
        FutexAccessError, FutexWaitError, ThreadWaitState, WaitParkStart, WaitQueueDomain,
        finish_infallible_wait, run_wait_if_transaction,
    };
    use crate::task::interruption::InterruptState;

    const STATE_MASK: u16 = 0b111;
    const RUNNING: u16 = 2;
    const PARKING: u16 = 3;
    const BLOCKED: u16 = 4;
    const WAKE_PENDING: u16 = 1 << 3;
    const PARK_NOTIFIED: u16 = 1 << 4;
    const WAKE_STATE_PUBLISHED: u16 = WAKE_PENDING | PARK_NOTIFIED;

    struct Adv {
        rng: u64,
        kill: u8,
        peer_budget: u16,
        peer_wake: bool,
        spurious_unblock_once: bool,
        mark_woken_on_repark: bool,
        publish_intr_on_repark: bool,
        commit_count: usize,
        repark_count: usize,
    }

    struct SimWaitEnv {
        sched: AtomicU16,
        wait: ThreadWaitState,
        intr: InterruptState,
        queue: StdMutex<VecDeque<u64>>,
        adv: RefCell<Adv>,
    }

    impl SimWaitEnv {
        fn new(seed: u64, kill: u8, peer_budget: u16) -> Arc<Self> {
            Arc::new(Self {
                sched: AtomicU16::new(RUNNING),
                wait: ThreadWaitState::new(),
                intr: InterruptState::new(),
                queue: StdMutex::new(VecDeque::new()),
                adv: RefCell::new(Adv {
                    rng: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15),
                    kill,
                    peer_budget,
                    peer_wake: false,
                    spurious_unblock_once: false,
                    mark_woken_on_repark: false,
                    publish_intr_on_repark: false,
                    commit_count: 0,
                    repark_count: 0,
                }),
            })
        }

        fn raw(&self) -> u16 { self.sched.load(Ordering::Acquire) }

        fn wake(&self) {
            if self.sched.fetch_or(WAKE_STATE_PUBLISHED, Ordering::AcqRel) & STATE_MASK == BLOCKED {
                let _ = self.sched.fetch_and(!WAKE_STATE_PUBLISHED, Ordering::AcqRel);
                let _ = self.sched.compare_exchange(BLOCKED, RUNNING, Ordering::AcqRel, Ordering::Acquire);
            }
        }

        fn prepare_park(&self) -> bool {
            if self.sched.fetch_and(!WAKE_STATE_PUBLISHED, Ordering::AcqRel) & PARK_NOTIFIED != 0 { return false; }
            let _ = self.sched.compare_exchange(RUNNING, PARKING, Ordering::AcqRel, Ordering::Acquire);
            true
        }

        fn publish_blocked(&self) -> bool {
            let mut obs = self.sched.load(Ordering::Acquire);
            loop {
                assert_eq!(obs & STATE_MASK, PARKING);
                let (st, blocked) = if obs & PARK_NOTIFIED != 0 { (RUNNING, false) } else { (BLOCKED, true) };
                match self.sched.compare_exchange_weak(obs, (obs & !(STATE_MASK | WAKE_STATE_PUBLISHED)) | st, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => return blocked,
                    Err(cur) => obs = cur,
                }
            }
        }

        fn next(adv: &mut Adv) -> u64 {
            let mut x = adv.rng;
            x ^= x << 13; x ^= x >> 7; x ^= x << 17;
            adv.rng = if x == 0 { 0x9E37_79B9_7F4A_7C15 } else { x };
            adv.rng
        }

        fn step_killer(&self, adv: &mut Adv) {
            if adv.kill == 0 { self.intr.publish(); adv.kill = 1; }
            else if adv.kill == 1 { self.wake(); adv.kill = 2; }
        }

        fn step_peer(&self, adv: &mut Adv) {
            if adv.peer_wake { self.wake(); adv.peer_wake = false; return; }
            if adv.peer_budget == 0 { return; }
            let Ok(mut q) = self.queue.try_lock() else { return };
            if let Some(g) = q.pop_front() {
                drop(q);
                adv.peer_budget -= 1;
                if self.wait.mark_woken(g) {
                    if Self::next(adv) & 1 == 0 { self.wake(); } else { adv.peer_wake = true; }
                }
            }
        }

        fn maybe_step(&self) {
            let mut adv = self.adv.borrow_mut();
            for _ in 0..(Self::next(&mut adv) % 3) {
                match Self::next(&mut adv) % 6 { 0 | 1 => self.step_killer(&mut adv), 2 | 3 => self.step_peer(&mut adv), _ => {} }
            }
        }

        fn drive_until_unblocked(&self) {
            let mut adv = self.adv.borrow_mut();
            for _ in 0..32 {
                if self.raw() & STATE_MASK != BLOCKED { return; }
                if adv.peer_wake && (Self::next(&mut adv) & 1 == 0 || adv.kill != 1) { self.step_peer(&mut adv); }
                else if adv.kill < 2 { self.step_killer(&mut adv); }
                else if adv.peer_budget > 0 { self.step_peer(&mut adv); }
                else { break; }
            }
            assert_ne!(self.raw() & STATE_MASK, BLOCKED, "ORACLE VIOLATION: stranded in Blocked! state_raw={:#06x} intr={}", self.raw(), self.intr.is_pending());
        }
    }

    impl WaitQueueDomain for Arc<SimWaitEnv> {
        type Task = Arc<SimWaitEnv>;
        type QueueGuard<'a> = std::sync::MutexGuard<'a, VecDeque<u64>>;
        type Pub = (Arc<SimWaitEnv>, bool);
        type Park = Arc<SimWaitEnv>;

        fn lock_queue(&self) -> Self::QueueGuard<'_> { self.queue.lock().unwrap() }
        fn reserve_slot(&self, _g: &mut Self::QueueGuard<'_>) -> Result<(), FutexAccessError> { Ok(()) }
        fn push_waiter(&self, g: &mut Self::QueueGuard<'_>, _t: Self::Task, _b: u32, generation: u64) { g.push_back(generation); }
        fn cancel_waiter(&self, task: &Self::Task, generation: u64) {
            task.wait.mark_cancelled(generation);
            self.queue.lock().unwrap().retain(|&g| g != generation);
            task.wait.finish(generation);
        }
        fn wait_state(task: &Self::Task) -> &ThreadWaitState { &task.wait }
        fn take_interrupt(task: &Self::Task) -> bool { task.intr.consume() }
        fn begin_park_guarded(&self, t: &Self::Task) -> Result<Self::Pub, FutexAccessError> {
            t.maybe_step();
            let prep = t.prepare_park();
            t.maybe_step();
            Ok((t.clone(), !prep))
        }
        fn pub_is_notified(p: &Self::Pub) -> bool { p.1 }
        fn pub_into_start(p: Self::Pub) -> WaitParkStart<Self::Park> { if p.1 { WaitParkStart::Notified } else { WaitParkStart::Prepared(p.0) } }
        fn begin_repark(
            &self,
            t: &Self::Task,
        ) -> Result<WaitParkStart<Self::Park>, FutexAccessError> {
            t.maybe_step();
            if t.prepare_park() {
                let (mark_woken, publish_intr) = {
                    let mut adv = t.adv.borrow_mut();
                    adv.repark_count += 1;
                    let mw = core::mem::take(&mut adv.mark_woken_on_repark);
                    let pi = core::mem::take(&mut adv.publish_intr_on_repark);
                    (mw, pi)
                };
                if mark_woken {
                    if let Some(generation) = t.queue.lock().unwrap().pop_front() {
                        assert!(t.wait.mark_woken(generation));
                    }
                }
                if publish_intr {
                    t.intr.publish();
                }
                Ok(WaitParkStart::Prepared(t.clone()))
            } else {
                Ok(WaitParkStart::Notified)
            }
        }
        fn commit_park(
            park: Self::Park,
            _d: Option<MonotonicDeadline>,
        ) -> Result<(bool, CurrentParkDisposition), FutexAccessError> {
            park.maybe_step();
            if !park.publish_blocked() {
                park.maybe_step();
                return Ok((false, CurrentParkDisposition::NotifiedBeforeBlock));
            }
            {
                let mut adv = park.adv.borrow_mut();
                adv.commit_count += 1;
                assert!(
                    !(adv.kill == 2
                        && !adv.peer_wake
                        && adv.peer_budget == 0
                        && (park.raw() & WAKE_STATE_PUBLISHED) == 0
                        && park.intr.is_pending()),
                    "ORACLE VIOLATION: Blocked with wake_pending=false! state_raw={:#06x}",
                    park.raw()
                );
                if adv.spurious_unblock_once {
                    adv.spurious_unblock_once = false;
                    park.wake();
                }
            }
            park.drive_until_unblocked();
            Ok((false, CurrentParkDisposition::BlockedAndResumed))
        }
        fn cancel_park(park: Self::Park) -> Result<(), FutexAccessError> {
            let mut obs = park.sched.load(Ordering::Acquire);
            loop {
                if obs & STATE_MASK != PARKING {
                    return Ok(());
                }
                let next = (obs & !STATE_MASK) | RUNNING;
                match park.sched.compare_exchange_weak(obs, next, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => return Ok(()),
                    Err(cur) => obs = cur,
                }
            }
        }
    }

    #[test]
    fn interrupt_after_consumed_wake_aborts_before_block() {
        let env = SimWaitEnv::new(1, 2, 0);
        env.intr.publish();
        let res = run_wait_if_transaction(&env, || env.clone(), !0u32, None, None, || Ok(true));
        assert_eq!(res, Err(FutexWaitError::Access(FutexAccessError::Operation(crate::Errno::EINTR))));
        assert_eq!(env.raw() & STATE_MASK, RUNNING);
        assert!(env.queue.lock().unwrap().is_empty());
        assert!(!env.intr.is_pending());
    }

    #[test]
    fn interrupt_on_repark_aborts_before_reblock() {
        let env = SimWaitEnv::new(1, 2, 0);
        {
            let mut adv = env.adv.borrow_mut();
            adv.spurious_unblock_once = true;
            adv.publish_intr_on_repark = true;
        }
        let res = run_wait_if_transaction(&env, || env.clone(), !0u32, None, None, || Ok(true));
        assert_eq!(
            res,
            Err(FutexWaitError::Access(FutexAccessError::Operation(
                crate::Errno::EINTR
            )))
        );
        assert_eq!(env.adv.borrow().commit_count, 1);
        assert_eq!(env.adv.borrow().repark_count, 1);
        assert_eq!(env.raw() & STATE_MASK, RUNNING);
        assert!(env.queue.lock().unwrap().is_empty());
        assert!(!env.intr.is_pending());
        let generation = env
            .wait
            .begin(None)
            .expect("repark abort must finish waiter state");
        env.wait.mark_cancelled(generation);
        env.wait.finish(generation);
    }

    #[test]
    fn woken_on_repark_wins_over_pending_interrupt() {
        let env = SimWaitEnv::new(1, 2, 0);
        {
            let mut adv = env.adv.borrow_mut();
            adv.spurious_unblock_once = true;
            adv.mark_woken_on_repark = true;
            adv.publish_intr_on_repark = true;
        }
        let res = run_wait_if_transaction(&env, || env.clone(), !0u32, None, None, || Ok(true));
        assert_eq!(res, Ok(true));
        assert_eq!(env.adv.borrow().commit_count, 1);
        assert_eq!(env.adv.borrow().repark_count, 1);
        assert_eq!(env.raw() & STATE_MASK, RUNNING);
        assert!(env.queue.lock().unwrap().is_empty());
        assert!(env.intr.is_pending());
        let generation = env
            .wait
            .begin(None)
            .expect("repark wake must finish waiter state");
        env.wait.mark_cancelled(generation);
        env.wait.finish(generation);
    }

    #[test]
    fn deterministic_prng_fuzz_fcntl_sigkill_shadow_oracle() {
        for seed in 1u64..=256 {
            let env = SimWaitEnv::new(seed, 0, 6);
            for iter in 0..64 {
                env.maybe_step();
                match finish_infallible_wait(run_wait_if_transaction(&env, || env.clone(), !0u32, None, None, || Ok(true))) {
                    Ok(_) => assert!(iter < 63, "seed={seed}: exceeded retry bound"),
                    Err(err) if err.linux_errno() == crate::Errno::EINTR => break,
                    Err(other) => panic!("unexpected error on seed={seed}: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn loom_sigkill_vs_peer_wake_never_strands() {
        use loom::{sync::{Arc as LoomArc, atomic::{AtomicU8, AtomicU16, Ordering as LoomOrdering}}, thread};

        const WAIT_IDLE: u8 = 0;
        const WAIT_QUEUED: u8 = 1;
        const WAIT_WOKEN: u8 = 2;
        struct LoomState { lifecycle: AtomicU16, intr_pub: AtomicU8, wait_phase: AtomicU8 }

        impl LoomState {
            fn wake(&self) {
                if self.lifecycle.fetch_or(WAKE_STATE_PUBLISHED, LoomOrdering::AcqRel) & STATE_MASK == BLOCKED {
                    let _ = self.lifecycle.compare_exchange(BLOCKED | WAKE_STATE_PUBLISHED, RUNNING, LoomOrdering::AcqRel, LoomOrdering::Acquire);
                }
            }
            fn prepare_park(&self) -> bool {
                if self.lifecycle.fetch_and(!WAKE_STATE_PUBLISHED, LoomOrdering::AcqRel) & PARK_NOTIFIED != 0 { return false; }
                self.lifecycle.compare_exchange(RUNNING, PARKING, LoomOrdering::AcqRel, LoomOrdering::Acquire).is_ok()
            }
            fn publish_blocked(&self) -> bool {
                match self.lifecycle.compare_exchange(PARKING, BLOCKED, LoomOrdering::AcqRel, LoomOrdering::Acquire) {
                    Ok(_) => true,
                    Err(cur) => {
                        let _ = self.lifecycle.compare_exchange(cur, (cur & !(STATE_MASK | WAKE_STATE_PUBLISHED)) | RUNNING, LoomOrdering::AcqRel, LoomOrdering::Acquire);
                        false
                    }
                }
            }
        }

        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(2);
        builder.check(|| {
            let st = LoomArc::new(LoomState { lifecycle: AtomicU16::new(RUNNING), intr_pub: AtomicU8::new(0), wait_phase: AtomicU8::new(WAIT_IDLE) });
            let killer = { let st = st.clone(); thread::spawn(move || { st.intr_pub.store(1, LoomOrdering::Release); st.wake(); }) };
            let peer = { let st = st.clone(); thread::spawn(move || { if st.wait_phase.compare_exchange(WAIT_QUEUED, WAIT_WOKEN, LoomOrdering::Release, LoomOrdering::Relaxed).is_ok() { st.wake(); } }) };

            let mut intr_ack = 0u8;
            let take_interrupt = |ack: &mut u8| -> bool {
                let p = st.intr_pub.load(LoomOrdering::Acquire);
                if p > *ack { *ack = p; true } else { false }
            };
            for _round in 0..2 {
                if !st.prepare_park() { if take_interrupt(&mut intr_ack) { break; } continue; }
                if take_interrupt(&mut intr_ack) { let _ = st.lifecycle.compare_exchange(PARKING, RUNNING, LoomOrdering::AcqRel, LoomOrdering::Acquire); break; }
                st.wait_phase.store(WAIT_QUEUED, LoomOrdering::Release);
                if st.publish_blocked() && (st.lifecycle.load(LoomOrdering::Acquire) & STATE_MASK) == BLOCKED { break; }
                if st.wait_phase.load(LoomOrdering::Acquire) == WAIT_WOKEN { st.wait_phase.store(WAIT_IDLE, LoomOrdering::Release); continue; }
                if take_interrupt(&mut intr_ack) { break; }
            }
            killer.join().unwrap();
            peer.join().unwrap();
            let raw = st.lifecycle.load(LoomOrdering::Acquire);
            assert!(raw & STATE_MASK != BLOCKED || raw & WAKE_STATE_PUBLISHED != 0, "LOOM VIOLATION: state_raw={raw:#06x} intr=({}/{intr_ack})", st.intr_pub.load(LoomOrdering::Acquire));
        });
    }
}
