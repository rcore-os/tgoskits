//! Task-context wait queues built on the generation-checked park handshake.

use alloc::{sync::Arc, vec::Vec};
use core::{
    sync::atomic::{AtomicU64, AtomicUsize, Ordering, fence},
    time::Duration,
};

use super::{RawSpinLock, WaitOrder, wait::WaitSet};
use crate::{
    runtime::{lock::PreemptScope, task_runtime},
    thread::{
        TaskError, ThreadId, ThreadWakeHandle, WaitWakeClaim, WaitWakeClaimState, WaitWakeDelivery,
        WakeIntent,
        current::{
            CurrentParkStart, PreparedCurrentPark, acquire_blocking_permit, current_thread_handle,
            park::begin_current_park_with_permit,
        },
    },
    time::MonotonicDeadline,
};

/// An ordered queue of scheduler threads that may sleep in ordinary task context.
///
/// This object intentionally has no hard-IRQ notification API. IRQ producers
/// should wake one fixed service thread through [`crate::sync::irq::IrqWaitCell`], then let
/// that thread fan out notifications here.
#[derive(Debug)]
pub struct WaitQueue {
    waiters: WaitSet,
    publication: RawSpinLock<()>,
    notification_generation: AtomicU64,
    active_wait_attempts: AtomicUsize,
}

/// An exact wake capability for one externally registered task waiter.
///
/// Composite wait sources use this token to place task waiters and non-task
/// callbacks in one externally ordered exclusive queue. The token contains no
/// general thread handle and is valid only for its park generation.
#[derive(Clone, Debug)]
pub struct WaitQueueWakeToken {
    waiter: Arc<WaiterWake>,
}

/// Result of selecting one exact [`WaitQueueWakeToken`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitQueueWakeOutcome {
    /// The selected park generation became runnable.
    Delivered,
    /// Delivery could not currently reach an online scheduler owner.
    Retry,
    /// The park generation was cancelled, completed, or exited.
    Stale,
}

/// Result of publishing an exact waiter into a composite notification source.
pub enum WaitQueueRegistration<G> {
    /// The waiter is ordered in the source and the lease must remain alive.
    Armed(G),
    /// A notification crossed the predicate-to-registration window.
    Retry(G),
}

/// Outcome of one single-waiter notification attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotifyOneOutcome {
    /// One waiter was selected and its wake was delivered.
    Delivered,
    /// No waiter was queued, or every queue entry was stale.
    Empty,
    /// The selected waiter could not be placed on any target CPU and was
    /// requeued. Previously folded into `false`, which a one-shot producer
    /// reads as "queue empty", stranding the waiter until its deadline.
    RequeuedUnavailable,
}

/// Result of one internal wake sweep pass.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct WakeSweep {
    /// Waiters whose wake was delivered.
    delivered: usize,
    /// At least one unplaceable waiter was re-published for a later wake.
    requeued: bool,
}

/// Selection scope of one internal wake sweep.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SweepScope {
    /// The whole queue, including entries re-published during the sweep.
    Whole,
    /// Registrations published before the sweep's selection section starts.
    ///
    /// The snapshot frontier is read under the publication lock, so a waiter
    /// published before this call cannot be excluded by a boundary read that
    /// raced its enqueue the way a caller-side snapshot could.
    FromStart,
    /// Entries up to one caller-captured frontier. The consumer publishes its
    /// state before capture, so a waiter enqueued after capture observes that
    /// state on its own recheck and needs no delivery from this sweep.
    Through(u64),
}

impl WaitQueueWakeToken {
    /// Selects one exact registered waiter with ordinary task-context intent.
    pub fn notify(&self) -> WaitQueueWakeOutcome {
        self.notify_with_intent(WakeIntent::Normal)
    }

    /// Selects one exact registered waiter with Linux `WF_SYNC` intent.
    pub fn notify_sync(&self) -> WaitQueueWakeOutcome {
        self.notify_with_intent(WakeIntent::Sync)
    }

    /// Returns whether this park generation can still accept a wake delivery.
    pub fn is_active(&self) -> bool {
        self.waiter.claim.is_active()
    }

    fn notify_with_intent(&self, intent: WakeIntent) -> WaitQueueWakeOutcome {
        assert_task_context_notification();
        let claim_owner = match self.waiter.try_select() {
            WaiterSelection::Selected(claim_owner) => claim_owner,
            WaiterSelection::Retry => return WaitQueueWakeOutcome::Retry,
            WaiterSelection::Stale => return WaitQueueWakeOutcome::Stale,
        };
        // Scheduler delivery enters `ThreadSchedulerActivity`, which pins the
        // waker CPU exactly across Linux's try_to_wake_up-style transaction.
        // This externally owned waiter contains no CPU-local state before then.
        let delivery = claim_owner
            .wake
            .deliver_wait_claim_from_task(&claim_owner.claim, intent);
        match delivery {
            WaitWakeDelivery::Delivered => {
                debug_assert_eq!(self.waiter.deactivate(), WaiterRemoval::Delivered);
                WaitQueueWakeOutcome::Delivered
            }
            WaitWakeDelivery::Cancelled | WaitWakeDelivery::Exited => {
                self.waiter.deactivate();
                WaitQueueWakeOutcome::Stale
            }
            WaitWakeDelivery::Unavailable => {
                if claim_owner.requeue_after_unavailable() {
                    WaitQueueWakeOutcome::Retry
                } else {
                    self.waiter.deactivate();
                    WaitQueueWakeOutcome::Stale
                }
            }
        }
    }
}

impl WaitQueue {
    /// Creates an empty wait queue suitable for static initialization.
    pub const fn new() -> Self {
        Self::with_order(WaitOrder::Fifo)
    }

    /// Creates a condition queue with the specified selection order.
    pub const fn with_order(order: WaitOrder) -> Self {
        Self {
            waiters: WaitSet::new(order),
            publication: RawSpinLock::new(()),
            notification_generation: AtomicU64::new(0),
            active_wait_attempts: AtomicUsize::new(0),
        }
    }

    /// Blocks the current thread until one task-context notification selects it.
    #[track_caller]
    pub fn wait(&self) {
        self.wait_once(None)
            .expect("wait queue park must satisfy scheduler invariants");
    }

    /// Blocks until `condition` observes true.
    ///
    /// The predicate runs in ordinary task context without the internal waiter
    /// lock. A producer must publish the state observed by `condition` before
    /// notifying this queue. The notification generation closes the interval
    /// between the predicate check and waiter insertion without calling
    /// arbitrary code from a scheduler-sensitive critical section.
    #[track_caller]
    pub fn wait_until<F>(&self, condition: F)
    where
        F: Fn() -> bool,
    {
        self.try_wait_until(condition)
            .expect("conditional wait must satisfy scheduler invariants");
    }

    /// Fallible form of [`Self::wait_until`] for runtime and OS glue.
    ///
    /// The predicate follows the same publish-before-notify contract as
    /// [`Self::wait_until`].
    ///
    /// # Errors
    ///
    /// Returns [`TaskError::UnsafeContext`] in hard IRQ context and propagates
    /// scheduler, timer-capacity, and runtime capability failures.
    pub fn try_wait_until<F>(&self, condition: F) -> Result<(), TaskError>
    where
        F: Fn() -> bool,
    {
        loop {
            if self.wait_once_if(None, &condition)? {
                return Ok(());
            }
        }
    }

    /// Blocks until notification or the relative timeout elapses.
    ///
    /// Returns `true` only when the timer won removal from the queue. A racing
    /// notification that already selected this waiter wins over the deadline.
    #[track_caller]
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let deadline = task_runtime::monotonic_now().deadline_after(timeout);
        loop {
            if task_runtime::monotonic_now().reached(deadline) {
                return true;
            }
            let outcome = self
                .wait_once(Some(deadline))
                .expect("timed wait must satisfy scheduler invariants");
            if outcome == WaitOutcome::Notified {
                return false;
            }
            if task_runtime::monotonic_now().reached(deadline) {
                return true;
            }
        }
    }

    /// Blocks until `condition` becomes true or the relative timeout elapses.
    ///
    /// Returns `true` for timeout and `false` when the condition wins.
    #[track_caller]
    pub fn wait_timeout_until<F>(&self, timeout: Duration, condition: F) -> bool
    where
        F: Fn() -> bool,
    {
        self.wait_until_deadline(
            task_runtime::monotonic_now().deadline_after(timeout),
            condition,
        )
    }

    /// Blocks until `condition` becomes true or an absolute deadline elapses.
    ///
    /// `deadline` is measured against the runtime monotonic clock. Unlike a
    /// relative timeout loop, this method never rebases the deadline after a
    /// spurious wake, so repeated notifications cannot extend the wait.
    /// Returns `true` for timeout and `false` when the condition wins.
    #[track_caller]
    pub fn wait_until_deadline<F>(&self, deadline: MonotonicDeadline, condition: F) -> bool
    where
        F: Fn() -> bool,
    {
        loop {
            if task_runtime::monotonic_now().reached(deadline) {
                return !condition();
            }
            let condition_met = self
                .wait_once_if(Some(deadline), &condition)
                .unwrap_or_else(|error| {
                    panic!("timed conditional wait must satisfy scheduler invariants: {error:?}")
                });
            if condition_met {
                return false;
            }
        }
    }

    /// Selects and wakes the next eligible waiter from ordinary task context.
    ///
    /// # Panics
    ///
    /// Panics in hard IRQ context. IRQ producers must use
    /// [`crate::sync::irq::IrqWaitCell`] to wake one fixed service thread.
    pub fn notify_one(&self) -> bool {
        self.notify_one_with_intent(WakeIntent::Normal)
    }

    /// Like [`Self::notify_one`], but surfaces an unavailable requeue to the
    /// producer so a one-shot notification can retry or arm a fallback
    /// instead of silently stranding the requeued waiter.
    pub fn notify_one_outcome(&self) -> NotifyOneOutcome {
        self.notify_one_bounded(None)
    }

    /// One one-shot sweep over an optional selection boundary.
    ///
    /// The boundary fixes the selection scope at the caller's call start:
    /// entries re-published after it (a requeued waiter, a task that
    /// re-entered the queue) carry a later sequence and stay out of this
    /// call, so a wake-all consumer can neither count one waiter twice nor
    /// fail to terminate under continuous re-entry.
    pub fn notify_one_bounded(&self, boundary: Option<u64>) -> NotifyOneOutcome {
        assert_task_context_notification();
        if !self.may_have_active_wait_attempts() {
            return NotifyOneOutcome::Empty;
        }
        let _preempt = PreemptScope::enter();
        let sweep = self.wake_sweep(
            WakeIntent::Normal,
            boundary.map_or(SweepScope::Whole, SweepScope::Through),
            1,
        );
        if sweep.delivered > 0 {
            NotifyOneOutcome::Delivered
        } else if sweep.requeued {
            NotifyOneOutcome::RequeuedUnavailable
        } else {
            NotifyOneOutcome::Empty
        }
    }

    /// Selects one waiter with Linux `WF_SYNC` scheduling intent.
    ///
    /// The selected waiter becomes runnable immediately. The hint only tells
    /// Fair placement and wakeup preemption that this task-context producer
    /// expects to block shortly after publishing the condition.
    pub fn notify_one_sync(&self) -> bool {
        self.notify_one_with_intent(WakeIntent::Sync)
    }

    fn notify_one_with_intent(&self, intent: WakeIntent) -> bool {
        assert_task_context_notification();
        if !self.may_have_active_wait_attempts() {
            return false;
        }
        self.wake_sweep(intent, SweepScope::Whole, 1).delivered == 1
    }

    /// Notifies the registrations present at the start of this broadcast.
    /// Re-entering a wait creates a later sequence and cannot prolong it.
    pub fn notify_all(&self) {
        assert_task_context_notification();
        if self.may_have_active_wait_attempts() {
            // The broadcast scope is fixed once, snapshotted under the
            // publication lock when the sweep starts: retries never expand it
            // and a task that re-enters the queue cannot prolong the call.
            self.wake_sweep(WakeIntent::Normal, SweepScope::FromStart, usize::MAX);
        }
    }

    /// Returns the selection boundary for a wake-all that starts now.
    ///
    /// Wake-all consumers pass it to [`Self::notify_one_bounded`] so one call
    /// can neither count a re-entered waiter twice nor fail to terminate
    /// under continuous re-entry.
    pub fn broadcast_frontier(&self) -> u64 {
        self.waiters.frontier()
    }

    /// The one internal wake sweep: selection, delivery and re-publication
    /// shared by every notification adapter.
    ///
    /// Stops after `limit` delivered wakes or when the selection is exhausted
    /// inside `scope` (`Whole` scans the whole queue). Unavailable
    /// deliveries are re-published after the sweep, keeping the same entry
    /// from being selected forever while it is retried.
    fn wake_sweep(&self, intent: WakeIntent, scope: SweepScope, limit: usize) -> WakeSweep {
        let (mut selected, boundary) = {
            let _guard = self.publication.lock_irqsave();
            self.notification_generation.fetch_add(1, Ordering::Release);
            let boundary = match scope {
                SweepScope::Whole => None,
                SweepScope::FromStart => Some(self.waiters.frontier()),
                SweepScope::Through(through) => Some(through),
            };
            (self.waiters.pop(boundary), boundary)
        };
        // Keep unavailable entries out of the index until the sweep ends:
        // otherwise the same entry could be selected forever. Only failed
        // task-context deliveries allocate, outside all guards.
        let mut retry = Vec::new();
        let mut delivered = 0;
        while let Some(node) = selected {
            if node.claim.select() {
                match node.wake.deliver_wait_claim_from_task(&node.claim, intent) {
                    WaitWakeDelivery::Delivered => {
                        delivered += 1;
                        if delivered >= limit {
                            break;
                        }
                    }
                    WaitWakeDelivery::Unavailable => retry.push(node),
                    WaitWakeDelivery::Cancelled | WaitWakeDelivery::Exited => {}
                }
            }
            selected = self.waiters.pop(boundary);
        }
        let mut requeued = false;
        for node in retry {
            // A retired task may no longer have a schedulable wait key.
            if node
                .publish(&self.publication, |_| node.claim.requeue_cancelled())
                .is_err()
            {
                node.claim.deactivate();
            } else {
                requeued = true;
            }
        }
        WakeSweep {
            delivered,
            requeued,
        }
    }

    fn wait_once(&self, deadline: Option<MonotonicDeadline>) -> Result<WaitOutcome, TaskError> {
        self.wait_once_inner(deadline, None)
    }

    fn wait_once_if(
        &self,
        deadline: Option<MonotonicDeadline>,
        condition: &dyn Fn() -> bool,
    ) -> Result<bool, TaskError> {
        match self.wait_once_inner(deadline, Some(condition))? {
            WaitOutcome::Condition => Ok(true),
            WaitOutcome::Notified | WaitOutcome::OtherWake => Ok(false),
        }
    }

    fn wait_once_inner(
        &self,
        deadline: Option<MonotonicDeadline>,
        condition: Option<&dyn Fn() -> bool>,
    ) -> Result<WaitOutcome, TaskError> {
        // Validate sleepability before taking the queue's non-sleeping
        // publication lock. This permit cannot escape the park attempt.
        let permit = acquire_blocking_permit()?;
        let _active_attempt = ActiveWaitAttempt::begin(&self.active_wait_attempts);
        let observed = self.notification_generation.load(Ordering::Acquire);
        if condition.is_some_and(|ready| ready()) {
            return Ok(WaitOutcome::Condition);
        }
        let mut node = self
            .waiters
            .prepare(current_thread_handle()?.into_wake_handle());
        let CurrentParkStart::Prepared(park) = begin_current_park_with_permit(&permit)? else {
            return Ok(WaitOutcome::OtherWake);
        };
        node.start(&park);
        match node.publish(&self.publication, |_| {
            self.notification_generation.load(Ordering::Acquire) == observed
        }) {
            Ok(true) => {}
            rejected => {
                park.cancel()?;
                return rejected.map(|_| WaitOutcome::OtherWake);
            }
        }
        #[cfg(feature = "fault-injection")]
        crate::diagnostics::park_wake_race::receiver_registered(park.thread_id());
        let result = commit_wait_park(park, deadline);
        let delivered = {
            let _guard = self.publication.lock_irqsave();
            node.unlink();
            node.claim.deactivate()
        };
        node.unbind();
        result?;
        Ok(if delivered {
            WaitOutcome::Notified
        } else {
            WaitOutcome::OtherWake
        })
    }

    fn may_have_active_wait_attempts(&self) -> bool {
        // This is the same store/full-barrier/load pairing used by Linux's
        // wq_has_sleeper(). A producer publishes its condition before this
        // fence. A waiter publishes the attempt through a SeqCst RMW before
        // checking the condition. Therefore either this load observes the
        // attempt and the notifier takes the queue lock, or the waiter observes
        // the producer state before it may park.
        fence(Ordering::SeqCst);
        self.active_wait_attempts.load(Ordering::SeqCst) != 0
    }
}

/// Maximum requeue-retry attempts per one-shot wake consumer call. A waiter
/// that stays unplaceable beyond the bound remains queued and is delivered by
/// a later wake or its own deadline; the bound keeps every one-shot producer
/// call terminating while no scheduler-ready CPU is reachable.
pub const MAX_REQUEUED_WAKE_RETRIES: u32 = 8;

#[cfg(feature = "fault-injection")]
static FAIL_NEXT_WAKE_DELIVERIES: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

#[cfg(feature = "fault-injection")]
/// Injects the next wake-delivery failures for a real-runtime test.
pub fn fail_next_wake_deliveries(count: u32) {
    FAIL_NEXT_WAKE_DELIVERIES.store(count, core::sync::atomic::Ordering::Release);
}

#[cfg(feature = "fault-injection")]
pub(crate) fn consume_wake_delivery_fault() -> bool {
    FAIL_NEXT_WAKE_DELIVERIES
        .try_update(
            core::sync::atomic::Ordering::AcqRel,
            core::sync::atomic::Ordering::Acquire,
            |remaining| remaining.checked_sub(1),
        )
        .is_ok()
}

/// Shared delivery loop for one-shot wait-queue wakes: wakes up to `count`
/// waiters (or all when `count` is `u32::MAX`) through one-shot `wake_one`
/// notifications, retrying a requeued waiter with the pipe wake pattern
/// (retry once immediately, then `yield_now` between retries) for at most
/// [`MAX_REQUEUED_WAKE_RETRIES`] attempts per call.
pub fn wake_from(
    count: u32,
    mut wake_one: impl FnMut() -> NotifyOneOutcome,
    mut yield_now: impl FnMut(),
) -> usize {
    let limit = if count == u32::MAX {
        usize::MAX
    } else {
        count as usize
    };
    let mut woken = 0;
    // A requeued waiter is still queued: retry the one-shot wake before
    // yielding (the pipe wake pattern) instead of reading the outcome as
    // an empty queue and stranding the waiter until its deadline.
    let mut retried = false;
    let mut retries_left = MAX_REQUEUED_WAKE_RETRIES;
    while woken < limit {
        match wake_one() {
            NotifyOneOutcome::Delivered => {
                woken += 1;
                retried = false;
            }
            NotifyOneOutcome::Empty => break,
            NotifyOneOutcome::RequeuedUnavailable => {
                if retries_left == 0 {
                    break;
                }
                retries_left -= 1;
                if retried {
                    yield_now();
                }
                retried = true;
            }
        }
    }
    woken
}

/// Blocks until `condition` is true while publishing one exact wake token.
///
/// `acquire` returns the caller's publication guard. If it locks the external
/// queue protecting `condition`, that lock is held while the scheduler park is
/// prepared and `register` publishes the token, then released before commit.
/// This is the Linux waitqueue order: a contending rtmutex can sleep while the
/// caller is still `Running`, while the lock closes the predicate-to-enqueue
/// race before `Parking` becomes visible.
///
/// Sources that instead publish their state before looking for a token may use
/// a unit guard and have `register` publish the token, recheck the state, and
/// return [`WaitQueueRegistration::Retry`] if publication raced a state change.
///
/// The returned registration lease keeps the token in the caller's sole
/// ordered source until this attempt resumes or is cancelled. No second
/// internal task queue owns the same waiter.
///
/// Returns whether at least one registered token was selected while this call
/// waited. Callers may use that result to continue Linux-style exclusive
/// handoff when the condition remains consumable.
#[track_caller]
pub fn wait_until_registered<F, L, R, G, H>(condition: F, acquire: L, register: R) -> bool
where
    F: Fn() -> bool,
    L: FnMut() -> G,
    R: FnMut(&mut G, WaitQueueWakeToken) -> WaitQueueRegistration<H>,
{
    matches!(
        wait_until_registered_inner(None, condition, acquire, register),
        RegisteredWaitOutcome::Condition { selected: true }
    )
}

/// Registered counterpart of [`WaitQueue::wait_until_deadline`].
///
/// Uses the publication and lease contract of [`wait_until_registered`]. The
/// same absolute monotonic `deadline` applies to every park attempt. Returns
/// `true` for timeout and `false` when `condition` is met. The final predicate
/// check at expiry runs without the publication guard.
#[track_caller]
pub fn wait_until_registered_deadline<F, L, R, G, H>(
    deadline: MonotonicDeadline,
    condition: F,
    acquire: L,
    register: R,
) -> bool
where
    F: Fn() -> bool,
    L: FnMut() -> G,
    R: FnMut(&mut G, WaitQueueWakeToken) -> WaitQueueRegistration<H>,
{
    matches!(
        wait_until_registered_inner(Some(deadline), condition, acquire, register),
        RegisteredWaitOutcome::TimedOut
    )
}

enum RegisteredWaitOutcome {
    Condition { selected: bool },
    TimedOut,
}

#[track_caller]
fn wait_until_registered_inner<F, L, R, G, H>(
    deadline: Option<MonotonicDeadline>,
    condition: F,
    mut acquire: L,
    mut register: R,
) -> RegisteredWaitOutcome
where
    F: Fn() -> bool,
    L: FnMut() -> G,
    R: FnMut(&mut G, WaitQueueWakeToken) -> WaitQueueRegistration<H>,
{
    let mut selected = false;
    loop {
        if deadline.is_some_and(|end| task_runtime::monotonic_now().reached(end)) {
            return if condition() {
                RegisteredWaitOutcome::Condition { selected }
            } else {
                RegisteredWaitOutcome::TimedOut
            };
        }
        match wait_once_registered(deadline, &condition, &mut acquire, &mut register)
            .expect("registered conditional wait must satisfy scheduler invariants")
        {
            WaitOutcome::Condition => return RegisteredWaitOutcome::Condition { selected },
            WaitOutcome::Notified => selected = true,
            WaitOutcome::OtherWake => {}
        }
    }
}

fn wait_once_registered<F, L, R, G, H>(
    deadline: Option<MonotonicDeadline>,
    condition: &F,
    acquire: &mut L,
    register: &mut R,
) -> Result<WaitOutcome, TaskError>
where
    F: Fn() -> bool,
    L: FnMut() -> G,
    R: FnMut(&mut G, WaitQueueWakeToken) -> WaitQueueRegistration<H>,
{
    let permit = acquire_blocking_permit()?;
    let wake = current_thread_handle()?.into_wake_handle();
    let mut waiter = Arc::new(WaiterWake::new(wake.thread_id(), 0, wake));
    let mut queue_guard = acquire();
    if condition() {
        drop(queue_guard);
        return Ok(WaitOutcome::Condition);
    }
    let park = match begin_current_park_with_permit(&permit)? {
        CurrentParkStart::Notified => {
            drop(queue_guard);
            return Ok(WaitOutcome::OtherWake);
        }
        CurrentParkStart::Prepared(park) => park,
    };
    Arc::get_mut(&mut waiter)
        .expect("private external registration")
        .claim = WaitWakeClaim::new(park.thread_id(), park.generation());
    let token = WaitQueueWakeToken { waiter };
    let registration = register(&mut queue_guard, token.clone());
    drop(queue_guard);
    let (registration, retry) = match registration {
        WaitQueueRegistration::Armed(registration) => (registration, false),
        WaitQueueRegistration::Retry(registration) => (registration, true),
    };

    let (removal, result) = if retry {
        let removal = token.waiter.deactivate();
        (removal, park.cancel())
    } else {
        let result = commit_wait_park(park, deadline);
        (token.waiter.deactivate(), result)
    };
    drop(registration);
    result?;
    Ok(match removal {
        WaiterRemoval::Delivered => WaitOutcome::Notified,
        WaiterRemoval::OtherWake => WaitOutcome::OtherWake,
    })
}

fn commit_wait_park(
    mut park: PreparedCurrentPark,
    deadline: Option<MonotonicDeadline>,
) -> Result<(), TaskError> {
    if let Some(end) = deadline
        && let Err(error) = park.arm_deadline(end)
    {
        return park.cancel().and(Err(error));
    }
    park.commit().map(|_| ())
}

struct ActiveWaitAttempt<'a> {
    active_wait_attempts: &'a AtomicUsize,
}

impl<'a> ActiveWaitAttempt<'a> {
    fn begin(active_wait_attempts: &'a AtomicUsize) -> Self {
        active_wait_attempts
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |attempts| {
                attempts.checked_add(1)
            })
            .unwrap_or_else(|_| panic!("wait-queue active-attempt count exhausted"));
        Self {
            active_wait_attempts,
        }
    }
}

impl Drop for ActiveWaitAttempt<'_> {
    fn drop(&mut self) {
        self.active_wait_attempts
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |attempts| {
                attempts.checked_sub(1)
            })
            .unwrap_or_else(|_| panic!("wait-queue active-attempt count underflow"));
    }
}

fn assert_task_context_notification() {
    assert!(
        !task_runtime::in_hard_irq(),
        "WaitQueue notification is task-context-only; use IrqWaitCell from hard IRQ"
    );
}

impl Default for WaitQueue {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
struct WaiterWake {
    wake: ThreadWakeHandle,
    claim: WaitWakeClaim,
}

impl WaiterWake {
    fn new(thread: ThreadId, park_generation: u64, wake: ThreadWakeHandle) -> Self {
        Self {
            wake,
            claim: WaitWakeClaim::new(thread, park_generation),
        }
    }

    fn try_select(self: &Arc<Self>) -> WaiterSelection {
        loop {
            match self.claim.state() {
                WaitWakeClaimState::Queued => {
                    if self.claim.select() {
                        return WaiterSelection::Selected(Arc::clone(self));
                    }
                }
                WaitWakeClaimState::Selected => return WaiterSelection::Retry,
                WaitWakeClaimState::Delivered
                | WaitWakeClaimState::Cancelled
                | WaitWakeClaimState::Inactive => return WaiterSelection::Stale,
            }
        }
    }

    fn requeue_after_unavailable(&self) -> bool {
        self.claim.requeue_cancelled()
    }

    fn deactivate(&self) -> WaiterRemoval {
        if self.claim.deactivate() {
            WaiterRemoval::Delivered
        } else {
            WaiterRemoval::OtherWake
        }
    }
}

enum WaiterSelection {
    Selected(Arc<WaiterWake>),
    Retry,
    Stale,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WaitOutcome {
    Condition,
    Notified,
    OtherWake,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WaiterRemoval {
    OtherWake,
    Delivered,
}

#[cfg(all(test, not(miri)))]
mod loom_tests {
    use loom::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        thread,
    };

    #[test]
    fn notification_generation_closes_the_predicate_enqueue_window() {
        loom::model(|| {
            const READY: usize = 1;
            const RETRY: usize = 2;
            const QUEUED: usize = 3;

            let notification_generation = Arc::new(AtomicUsize::new(0));
            let condition = Arc::new(AtomicBool::new(false));
            let waiter_queued = Arc::new(Mutex::new(false));
            let waiter_outcome = Arc::new(AtomicUsize::new(0));
            let waiter_woken = Arc::new(AtomicBool::new(false));

            let waiter = {
                let notification_generation = Arc::clone(&notification_generation);
                let condition = Arc::clone(&condition);
                let waiter_queued = Arc::clone(&waiter_queued);
                let waiter_outcome = Arc::clone(&waiter_outcome);
                thread::spawn(move || {
                    let observed = notification_generation.load(Ordering::Acquire);
                    if condition.load(Ordering::Acquire) {
                        waiter_outcome.store(READY, Ordering::Release);
                        return;
                    }

                    let mut queued = waiter_queued.lock().unwrap();
                    if notification_generation.load(Ordering::Acquire) != observed {
                        waiter_outcome.store(RETRY, Ordering::Release);
                    } else {
                        *queued = true;
                        waiter_outcome.store(QUEUED, Ordering::Release);
                    }
                })
            };
            let notifier = {
                let notification_generation = Arc::clone(&notification_generation);
                let condition = Arc::clone(&condition);
                let waiter_queued = Arc::clone(&waiter_queued);
                let waiter_woken = Arc::clone(&waiter_woken);
                thread::spawn(move || {
                    condition.store(true, Ordering::Release);
                    let mut queued = waiter_queued.lock().unwrap();
                    notification_generation.fetch_add(1, Ordering::Release);
                    if *queued {
                        *queued = false;
                        waiter_woken.store(true, Ordering::Release);
                    }
                })
            };

            waiter.join().unwrap();
            notifier.join().unwrap();
            assert!(condition.load(Ordering::Acquire));
            if waiter_outcome.load(Ordering::Acquire) == QUEUED {
                assert!(
                    waiter_woken.load(Ordering::Acquire),
                    "a waiter committed before notification must be selected"
                );
            }
        });
    }
}
