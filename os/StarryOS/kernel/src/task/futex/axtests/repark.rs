use alloc::{format, sync::Arc};
use core::{
    sync::atomic::{AtomicBool, Ordering as AtomicOrdering},
    time::Duration,
};

use ax_runtime::hal::time::{monotonic_time, wall_time};
use ax_std::os::arceos::task::thread::ThreadState;

use super::{
    super::{
        ClockDeadline, FutexAccessError, FutexContext, FutexKeyMode, FutexWaitError, ResolvedFutex,
        UserTaskRef, WaitObserver, WaitQueue, finish_infallible_wait,
    },
    fixture::{
        inject_pending_interrupt_without_park_notification, run_user_task_bounded,
        spawn_staged_user_task, wait_state_is_clean_and_reusable,
    },
};
use crate::{
    Errno,
    task::{sleep, yield_now},
};

const REPARK_TIMEOUT_WINDOW: Duration = Duration::from_millis(200);
const WORKER_STAGE_BUDGET: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
enum ReparkScenario {
    Interrupt,
    WakeAndInterrupt,
    LateWakeAndInterrupt,
    ExpiredDeadlineNotified(ClockDeadline),
    ExpiredDeadlineWakeWins(ClockDeadline),
}

struct ReparkObserver<W> {
    scenario: ReparkScenario,
    /// Optional monotonic nanosecond anchor recorded inside `condition()` (after
    /// `WaitQueue::wait_if_impl` has computed its internal deadline) so any
    /// preemption before `wait_if_impl` cannot cause the observer to fire early.
    condition_deadline_anchor_ns: Option<(Arc<core::sync::atomic::AtomicU64>, Duration)>,
    wake: W,
    before_repark_hits: usize,
    repark_prepared_hits: usize,
    before_interrupt_cancel_hits: usize,
    wake_selected_count: Option<usize>,
    prepared_event: Option<Arc<AtomicBool>>,
}

impl<W: FnMut() -> usize> ReparkObserver<W> {
    fn new(scenario: ReparkScenario, wake: W) -> Self {
        Self {
            scenario,
            condition_deadline_anchor_ns: None,
            wake,
            before_repark_hits: 0,
            repark_prepared_hits: 0,
            before_interrupt_cancel_hits: 0,
            wake_selected_count: None,
            prepared_event: None,
        }
    }

    fn with_prepared_event(
        scenario: ReparkScenario,
        wake: W,
        prepared_event: Arc<AtomicBool>,
    ) -> Self {
        let mut observer = Self::new(scenario, wake);
        observer.prepared_event = Some(prepared_event);
        observer
    }
}

fn wait_until_deadline_expired(
    deadline: ClockDeadline,
    anchor: Option<&(Arc<core::sync::atomic::AtomicU64>, Duration)>,
) {
    let effective = if let Some((anchor_ns, window)) = anchor {
        let recorded = Duration::from_nanos(anchor_ns.load(AtomicOrdering::Acquire));
        ClockDeadline::Monotonic(
            recorded
                .saturating_add(*window)
                .saturating_add(Duration::from_millis(1)),
        )
    } else {
        deadline
    };
    let guard_limit = monotonic_time().saturating_add(Duration::from_secs(2));
    while effective.lag().is_none() || deadline.lag().is_none() {
        assert!(
            monotonic_time() < guard_limit,
            "timed repark observer exceeded bounded wait for deadline expiration"
        );
        sleep(Duration::from_millis(2));
    }
}

impl<W: FnMut() -> usize> WaitObserver for ReparkObserver<W> {
    fn before_repark(&mut self, task: &UserTaskRef) {
        self.before_repark_hits += 1;
        if self.before_repark_hits > 1 {
            return;
        }
        match self.scenario {
            ReparkScenario::Interrupt | ReparkScenario::LateWakeAndInterrupt => {
                inject_pending_interrupt_without_park_notification(task);
            }
            ReparkScenario::WakeAndInterrupt => {
                self.wake_selected_count = Some((self.wake)());
                inject_pending_interrupt_without_park_notification(task);
            }
            ReparkScenario::ExpiredDeadlineNotified(deadline) => {
                wait_until_deadline_expired(deadline, self.condition_deadline_anchor_ns.as_ref());
                let _ = task.wake_handle().wake();
            }
            ReparkScenario::ExpiredDeadlineWakeWins(deadline) => {
                wait_until_deadline_expired(deadline, self.condition_deadline_anchor_ns.as_ref());
                self.wake_selected_count = Some((self.wake)());
            }
        }
    }

    fn repark_prepared(&mut self, _task: &UserTaskRef) {
        self.repark_prepared_hits += 1;
        if let Some(event) = self.prepared_event.as_ref() {
            event.store(true, AtomicOrdering::Release);
        }
    }

    fn before_interrupt_cancel(&mut self, _task: &UserTaskRef) {
        self.before_interrupt_cancel_hits += 1;
        if self.before_interrupt_cancel_hits == 1
            && matches!(self.scenario, ReparkScenario::LateWakeAndInterrupt)
        {
            self.wake_selected_count = Some((self.wake)());
        }
    }
}

struct WaitQueueReparkOutcome {
    result: Result<bool, Errno>,
    queue_empty: bool,
    interrupt_pending: bool,
    wait_state_clean: bool,
    before_repark_hits: usize,
    repark_prepared_hits: usize,
    before_interrupt_cancel_hits: usize,
    wake_selected_count: Option<usize>,
}

struct FutexReparkOutcome {
    result: Result<bool, FutexWaitError>,
    bucket_empty: bool,
    bucket_has_pending: bool,
    interrupt_pending: bool,
    wait_state_clean: bool,
    before_repark_hits: usize,
    repark_prepared_hits: usize,
    before_interrupt_cancel_hits: usize,
    wake_selected_count: Option<usize>,
}

fn run_wait_queue_repark_scenario(
    name: &str,
    timeout: Option<Duration>,
    make_scenario: impl FnOnce() -> ReparkScenario + Send + 'static,
) -> WaitQueueReparkOutcome {
    let worker = spawn_staged_user_task(name, move |task, entering| {
        let queue = WaitQueue::new();
        let scenario = make_scenario();
        let anchor = Arc::new(core::sync::atomic::AtomicU64::new(0));
        let mut observer = ReparkObserver::new(scenario, || queue.wake(1, u32::MAX));
        if let Some(win) = timeout {
            observer.condition_deadline_anchor_ns = Some((Arc::clone(&anchor), win));
        }
        let raw = queue.wait_if_impl(
            || task.clone(),
            u32::MAX,
            timeout,
            None,
            || {
                anchor.store(
                    u64::try_from(monotonic_time().as_nanos()).unwrap_or(u64::MAX),
                    AtomicOrdering::Release,
                );
                entering.store(true, AtomicOrdering::Release);
                Ok(true)
            },
            &mut observer,
        );
        let result = finish_infallible_wait(raw).map_err(|err| err.linux_errno());
        let before_repark_hits = observer.before_repark_hits;
        let repark_prepared_hits = observer.repark_prepared_hits;
        let before_interrupt_cancel_hits = observer.before_interrupt_cancel_hits;
        let wake_selected_count = observer.wake_selected_count;
        drop(observer);
        WaitQueueReparkOutcome {
            result,
            queue_empty: queue.inner.lock().queue.is_empty(),
            interrupt_pending: task.interrupted(),
            wait_state_clean: wait_state_is_clean_and_reusable(&task),
            before_repark_hits,
            repark_prepared_hits,
            before_interrupt_cancel_hits,
            wake_selected_count,
        }
    })
    .activate();

    assert!(
        worker.wait_first_blocked(WORKER_STAGE_BUDGET),
        "{name}: worker did not enter initial ThreadState::Blocked"
    );
    worker.wake_scheduler_only();
    worker.finish_bounded(
        WORKER_STAGE_BUDGET,
        name,
        || format!("wait_queue repark scenario `{name}`"),
        || {},
    )
}

fn run_futex_repark_scenario(
    name: &str,
    make_deadline_and_scenario: impl FnOnce() -> (Option<ClockDeadline>, ReparkScenario)
    + Send
    + 'static,
) -> FutexReparkOutcome {
    let worker = spawn_staged_user_task(name, move |task, entering| {
        let context = FutexContext::new(&task);
        let resolved = context.resolve(0x1000, FutexKeyMode::Private);
        let (deadline, scenario) = make_deadline_and_scenario();
        let mut observer = ReparkObserver::new(scenario, || resolved.wake(1, u32::MAX));
        let result = resolved.wait_nofault_until_impl(
            &task,
            u32::MAX,
            deadline,
            || {
                entering.store(true, AtomicOrdering::Release);
                Ok(true)
            },
            &mut observer,
        );
        let before_repark_hits = observer.before_repark_hits;
        let repark_prepared_hits = observer.repark_prepared_hits;
        let before_interrupt_cancel_hits = observer.before_interrupt_cancel_hits;
        let wake_selected_count = observer.wake_selected_count;
        drop(observer);
        let (_, bucket) = resolved.domain.domain().bucket(&resolved.key);
        FutexReparkOutcome {
            result,
            bucket_empty: bucket.waiters.lock().is_empty(),
            bucket_has_pending: bucket.has_pending_waiters(),
            interrupt_pending: task.interrupted(),
            wait_state_clean: wait_state_is_clean_and_reusable(&task),
            before_repark_hits,
            repark_prepared_hits,
            before_interrupt_cancel_hits,
            wake_selected_count,
        }
    })
    .activate();

    assert!(
        worker.wait_first_blocked(WORKER_STAGE_BUDGET),
        "{name}: worker did not enter initial ThreadState::Blocked"
    );
    worker.wake_scheduler_only();
    worker.finish_bounded(
        WORKER_STAGE_BUDGET,
        name,
        || format!("futex repark scenario `{name}`"),
        || {},
    )
}

#[axtest::axtest]
fn wait_queue_pending_interrupt_aborts_prepared_park() {
    let outcome = run_user_task_bounded("wq-prep-intr", WORKER_STAGE_BUDGET, |task, _| {
        inject_pending_interrupt_without_park_notification(&task);
        let queue = WaitQueue::new();
        let result = queue
            .wait_if(&task, u32::MAX, None, || true)
            .map_err(|err| err.linux_errno());
        (
            result,
            queue.inner.lock().queue.is_empty(),
            task.interrupted(),
            wait_state_is_clean_and_reusable(&task),
        )
    });
    assert_eq!(outcome.0, Err(Errno::EINTR));
    assert!(outcome.1);
    assert!(!outcome.2);
    assert!(outcome.3);
}

#[axtest::axtest]
fn futex_pending_interrupt_aborts_prepared_park() {
    let outcome = run_user_task_bounded("ftx-prep-intr", WORKER_STAGE_BUDGET, |task, _| {
        inject_pending_interrupt_without_park_notification(&task);
        let context = FutexContext::new(&task);
        let resolved = context.resolve(0x1000, FutexKeyMode::Private);
        let result = resolved.wait_nofault_until(&task, u32::MAX, None, || Ok(true));
        let (_, bucket) = resolved.domain.domain().bucket(&resolved.key);
        (
            result,
            bucket.waiters.lock().is_empty(),
            bucket.has_pending_waiters(),
            task.interrupted(),
            wait_state_is_clean_and_reusable(&task),
        )
    });
    assert_eq!(
        outcome.0,
        Err(FutexWaitError::Access(FutexAccessError::Operation(
            Errno::EINTR
        )))
    );
    assert!(outcome.1);
    assert!(!outcome.2);
    assert!(!outcome.3);
    assert!(outcome.4);
}

#[axtest::axtest]
fn wait_queue_repark_pending_interrupt_aborts_before_reblock() {
    let outcome = run_wait_queue_repark_scenario("wq-repark-intr", None, || {
        ReparkScenario::Interrupt
    });
    assert_eq!(outcome.result, Err(Errno::EINTR));
    assert!(outcome.queue_empty);
    assert!(!outcome.interrupt_pending);
    assert!(outcome.wait_state_clean);
    assert_eq!(outcome.before_repark_hits, 1);
    assert_eq!(outcome.repark_prepared_hits, 1);
    assert_eq!(outcome.before_interrupt_cancel_hits, 1);
}

#[axtest::axtest]
fn futex_repark_pending_interrupt_aborts_before_reblock() {
    let outcome =
        run_futex_repark_scenario("ftx-repark-intr", || (None, ReparkScenario::Interrupt));
    assert_eq!(
        outcome.result,
        Err(FutexWaitError::Access(FutexAccessError::Operation(
            Errno::EINTR
        )))
    );
    assert!(outcome.bucket_empty);
    assert!(!outcome.bucket_has_pending);
    assert!(!outcome.interrupt_pending);
    assert!(outcome.wait_state_clean);
    assert_eq!(outcome.before_repark_hits, 1);
    assert_eq!(outcome.repark_prepared_hits, 1);
    assert_eq!(outcome.before_interrupt_cancel_hits, 1);
}

#[axtest::axtest]
fn wait_queue_repark_wake_wins_over_pending_interrupt() {
    let outcome = run_wait_queue_repark_scenario("wq-repark-wake", None, || {
        ReparkScenario::WakeAndInterrupt
    });
    assert_eq!(outcome.result, Ok(true));
    assert_eq!(outcome.wake_selected_count, Some(1));
    assert!(outcome.queue_empty);
    assert!(outcome.interrupt_pending);
    assert!(outcome.wait_state_clean);
    assert_eq!(outcome.before_repark_hits, 1);
    assert_eq!(outcome.repark_prepared_hits, 1);
    assert_eq!(outcome.before_interrupt_cancel_hits, 0);
}

#[axtest::axtest]
fn futex_repark_wake_wins_over_pending_interrupt() {
    let outcome = run_futex_repark_scenario("ftx-repark-wake", || {
        (None, ReparkScenario::WakeAndInterrupt)
    });
    assert_eq!(outcome.result, Ok(true));
    assert_eq!(outcome.wake_selected_count, Some(1));
    assert!(outcome.bucket_empty);
    assert!(!outcome.bucket_has_pending);
    assert!(outcome.interrupt_pending);
    assert!(outcome.wait_state_clean);
    assert_eq!(outcome.before_repark_hits, 1);
    assert_eq!(outcome.repark_prepared_hits, 1);
    assert_eq!(outcome.before_interrupt_cancel_hits, 0);
}

#[axtest::axtest]
fn wait_queue_repark_late_wake_wins_over_pending_interrupt() {
    let outcome = run_wait_queue_repark_scenario("wq-late-wake", None, || {
        ReparkScenario::LateWakeAndInterrupt
    });
    assert_eq!(outcome.result, Ok(true));
    assert_eq!(outcome.wake_selected_count, Some(1));
    assert!(outcome.queue_empty);
    assert!(outcome.interrupt_pending);
    assert!(outcome.wait_state_clean);
    assert_eq!(outcome.before_repark_hits, 1);
    assert_eq!(outcome.repark_prepared_hits, 1);
    assert_eq!(outcome.before_interrupt_cancel_hits, 1);
}

#[axtest::axtest]
fn futex_repark_late_wake_wins_over_pending_interrupt() {
    let outcome = run_futex_repark_scenario("ftx-late-wake", || {
        (None, ReparkScenario::LateWakeAndInterrupt)
    });
    assert_eq!(outcome.result, Ok(true));
    assert_eq!(outcome.wake_selected_count, Some(1));
    assert!(outcome.bucket_empty);
    assert!(!outcome.bucket_has_pending);
    assert!(outcome.interrupt_pending);
    assert!(outcome.wait_state_clean);
    assert_eq!(outcome.before_repark_hits, 1);
    assert_eq!(outcome.repark_prepared_hits, 1);
    assert_eq!(outcome.before_interrupt_cancel_hits, 1);
}

#[axtest::axtest]
fn wait_queue_repark_interrupt_cancel_survives_contended_queue_lock() {
    let queue = Arc::new(WaitQueue::new());
    let repark_prepared_seen = Arc::new(AtomicBool::new(false));

    let queue_child = Arc::clone(&queue);
    let prepared_child = Arc::clone(&repark_prepared_seen);
    let worker = spawn_staged_user_task("wq-contend-cancel", move |task, entering| {
        let mut observer = ReparkObserver::with_prepared_event(
            ReparkScenario::Interrupt,
            || 0,
            prepared_child,
        );
        let raw = queue_child.wait_if_impl(
            || task.clone(),
            u32::MAX,
            None,
            None,
            || {
                entering.store(true, AtomicOrdering::Release);
                Ok(true)
            },
            &mut observer,
        );
        let result = finish_infallible_wait(raw).map_err(|err| err.linux_errno());
        let hits = (
            observer.before_repark_hits,
            observer.repark_prepared_hits,
            observer.before_interrupt_cancel_hits,
        );
        drop(observer);
        (
            result,
            queue_child.inner.lock().queue.is_empty(),
            task.interrupted(),
            wait_state_is_clean_and_reusable(&task),
            hits,
        )
    })
    .activate();

    assert!(
        worker.wait_first_blocked(WORKER_STAGE_BUDGET),
        "contended queue test worker did not reach initial ThreadState::Blocked"
    );

    // Hold the sleeping queue mutex across repark cancellation so cancel_waiter
    // must contend on the PI-mutex slow path after leaving Parking.
    let mut lock_guard = Some(queue.inner.lock());
    worker.wake_scheduler_only();

    let contend_deadline = monotonic_time().saturating_add(WORKER_STAGE_BUDGET);
    let mut contended_block_observed = false;
    let mut contend_spins: usize = 0;
    while monotonic_time() < contend_deadline {
        if worker.is_done_or_exited() {
            break;
        }
        if repark_prepared_seen.load(AtomicOrdering::Acquire)
            && worker.state() == ThreadState::Blocked
        {
            contended_block_observed = true;
            drop(lock_guard.take());
            break;
        }
        contend_spins = contend_spins.saturating_add(1);
        if contend_spins <= 64 || (contend_spins & 15) != 0 {
            yield_now();
        } else {
            sleep(Duration::from_millis(1));
        }
    }

    let prepared_flag = repark_prepared_seen.load(AtomicOrdering::Acquire);
    let outcome = worker.finish_bounded(
        WORKER_STAGE_BUDGET,
        "wq-contend-cancel",
        || {
            format!(
                "repark_prepared_seen={prepared_flag}, contended_block_observed={contended_block_observed}"
            )
        },
        || drop(lock_guard.take()),
    );

    assert!(
        contended_block_observed,
        "cancel_waiter did not enter contended ThreadState::Blocked after repark_prepared"
    );
    assert_eq!(outcome.0, Err(Errno::EINTR));
    assert!(outcome.1);
    assert!(!outcome.2);
    assert!(outcome.3);
    assert_eq!(outcome.4, (1, 1, 1));
}

#[axtest::axtest]
fn wait_queue_timed_repark_reports_etimedout_and_preserves_selected_wake() {
    let expired = run_wait_queue_repark_scenario(
        "wq-timed-expired",
        Some(REPARK_TIMEOUT_WINDOW),
        || {
            ReparkScenario::ExpiredDeadlineNotified(ClockDeadline::Monotonic(
                monotonic_time().saturating_add(REPARK_TIMEOUT_WINDOW),
            ))
        },
    );
    assert_eq!(expired.result, Err(Errno::ETIMEDOUT));
    assert!(expired.queue_empty);
    assert!(!expired.interrupt_pending);
    assert!(expired.wait_state_clean);
    assert_eq!(expired.before_repark_hits, 1);

    let woken = run_wait_queue_repark_scenario(
        "wq-timed-wake-wins",
        Some(REPARK_TIMEOUT_WINDOW),
        || {
            ReparkScenario::ExpiredDeadlineWakeWins(ClockDeadline::Monotonic(
                monotonic_time().saturating_add(REPARK_TIMEOUT_WINDOW),
            ))
        },
    );
    assert_eq!(woken.result, Ok(true));
    assert_eq!(woken.wake_selected_count, Some(1));
    assert!(woken.queue_empty);
    assert!(!woken.interrupt_pending);
    assert!(woken.wait_state_clean);
    assert_eq!(woken.before_repark_hits, 1);
}

#[axtest::axtest]
fn futex_monotonic_deadline_repark_reports_etimedout_and_preserves_selected_wake() {
    let expired = run_futex_repark_scenario("ftx-mono-expired", || {
        let deadline =
            ClockDeadline::Monotonic(monotonic_time().saturating_add(REPARK_TIMEOUT_WINDOW));
        (
            Some(deadline),
            ReparkScenario::ExpiredDeadlineNotified(deadline),
        )
    });
    assert_eq!(
        expired.result,
        Err(FutexWaitError::Access(FutexAccessError::Operation(
            Errno::ETIMEDOUT
        )))
    );
    assert!(expired.bucket_empty);
    assert!(!expired.bucket_has_pending);
    assert!(!expired.interrupt_pending);
    assert!(expired.wait_state_clean);
    assert_eq!(expired.before_repark_hits, 1);

    let woken = run_futex_repark_scenario("ftx-mono-wake-wins", || {
        let deadline =
            ClockDeadline::Monotonic(monotonic_time().saturating_add(REPARK_TIMEOUT_WINDOW));
        (
            Some(deadline),
            ReparkScenario::ExpiredDeadlineWakeWins(deadline),
        )
    });
    assert_eq!(woken.result, Ok(true));
    assert_eq!(woken.wake_selected_count, Some(1));
    assert!(woken.bucket_empty);
    assert!(!woken.bucket_has_pending);
    assert!(!woken.interrupt_pending);
    assert!(woken.wait_state_clean);
    assert_eq!(woken.before_repark_hits, 1);
}

#[axtest::axtest]
fn futex_realtime_deadline_repark_arbitrates_timeout_wake_and_interrupt() {
    let interrupted = run_futex_repark_scenario("ftx-rt-intr", || {
        let deadline = ClockDeadline::Realtime(wall_time().saturating_add(Duration::from_secs(5)));
        (Some(deadline), ReparkScenario::Interrupt)
    });
    assert_eq!(
        interrupted.result,
        Err(FutexWaitError::Access(FutexAccessError::Operation(
            Errno::EINTR
        )))
    );
    assert!(interrupted.bucket_empty);
    assert!(!interrupted.bucket_has_pending);
    assert!(!interrupted.interrupt_pending);
    assert!(interrupted.wait_state_clean);
    assert_eq!(interrupted.before_repark_hits, 1);
    assert_eq!(interrupted.repark_prepared_hits, 1);
    assert_eq!(interrupted.before_interrupt_cancel_hits, 1);

    let expired = run_futex_repark_scenario("ftx-rt-expired", || {
        let deadline = ClockDeadline::Realtime(wall_time().saturating_add(REPARK_TIMEOUT_WINDOW));
        (
            Some(deadline),
            ReparkScenario::ExpiredDeadlineNotified(deadline),
        )
    });
    assert_eq!(
        expired.result,
        Err(FutexWaitError::Access(FutexAccessError::Operation(
            Errno::ETIMEDOUT
        )))
    );
    assert!(expired.bucket_empty);
    assert!(!expired.bucket_has_pending);
    assert!(!expired.interrupt_pending);
    assert!(expired.wait_state_clean);
    assert_eq!(expired.before_repark_hits, 1);

    let woken = run_futex_repark_scenario("ftx-rt-wake-wins", || {
        let deadline = ClockDeadline::Realtime(wall_time().saturating_add(REPARK_TIMEOUT_WINDOW));
        (
            Some(deadline),
            ReparkScenario::ExpiredDeadlineWakeWins(deadline),
        )
    });
    assert_eq!(woken.result, Ok(true));
    assert_eq!(woken.wake_selected_count, Some(1));
    assert!(woken.bucket_empty);
    assert!(!woken.bucket_has_pending);
    assert!(!woken.interrupt_pending);
    assert!(woken.wait_state_clean);
    assert_eq!(woken.before_repark_hits, 1);
}

/// Move the published waiter while it is running, then choose the winner at
/// the last point before cancellation. Neither hook holds a bucket lock.
struct RequeueBeforeCancel<'a> {
    source: &'a ResolvedFutex<'a>,
    target: &'a ResolvedFutex<'a>,
    wake_first: bool,
    moved: Option<usize>,
    selected: Option<usize>,
}

impl WaitObserver for RequeueBeforeCancel<'_> {
    fn before_repark(&mut self, task: &UserTaskRef) {
        self.moved = self
            .source
            .requeue_to(self.target, 0, u32::MAX, 1, || Ok(true))
            .expect("unconditional requeue");
        inject_pending_interrupt_without_park_notification(task);
    }

    fn before_interrupt_cancel(&mut self, _task: &UserTaskRef) {
        if self.wake_first {
            self.selected = Some(self.target.wake(1, u32::MAX));
        }
    }
}

#[axtest::axtest]
fn futex_requeue_interrupt_and_target_wake_arbitrate_before_cleanup() {
    for wake_first in [false, true] {
        let name = "ftx-requeue";
        let worker = spawn_staged_user_task(name, move |task, entering| {
            let context = FutexContext::new(&task);
            let source = context.resolve(0x1000, FutexKeyMode::Private);
            let domain = source.domain.domain();
            let (index, from) = domain.bucket(&source.key);
            let target = (0x2000..0x3000)
                .step_by(4)
                .map(|address| context.resolve(address, FutexKeyMode::Private))
                .find(|target| domain.bucket(&target.key).0 != index)
                .expect("distinct target bucket");
            let (_, to) = domain.bucket(&target.key);
            let mut observer = RequeueBeforeCancel {
                source: &source,
                target: &target,
                wake_first,
                moved: None,
                selected: None,
            };
            let result = source.wait_nofault_until_impl(
                &task,
                u32::MAX,
                None,
                || {
                    entering.store(true, AtomicOrdering::Release);
                    Ok(true)
                },
                &mut observer,
            );
            // A subsequent wake could discard a stale waiter and hide a leak.
            for bucket in [from, to] {
                assert!(bucket.waiters.lock().is_empty());
                assert!(!bucket.has_pending_waiters());
            }
            assert!(wait_state_is_clean_and_reusable(&task));
            (result, observer.moved, observer.selected)
        })
        .activate();
        assert!(worker.wait_first_blocked(WORKER_STAGE_BUDGET));
        worker.wake_scheduler_only();
        let (result, moved, selected) = worker.finish_bounded(
            WORKER_STAGE_BUDGET,
            name,
            || format!("requeued futex wake_first={wake_first}"),
            || {},
        );
        assert_eq!(moved, Some(1));
        assert_eq!(selected, wake_first.then_some(1));
        if wake_first {
            assert_eq!(result, Ok(true));
        } else {
            assert_eq!(
                result,
                Err(FutexWaitError::Access(FutexAccessError::Operation(
                    Errno::EINTR
                )))
            );
        }
    }
}
