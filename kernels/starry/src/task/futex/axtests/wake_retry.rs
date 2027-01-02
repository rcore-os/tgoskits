//! CI-executed regression tests for the one-shot wake retry policy behind
//! `ax_wait_queue_wake` (review-6: previously an ax-api host test that the
//! std-test whitelist never ran).

use alloc::vec::Vec;
use ax_runtime::task::sync::{MAX_REQUEUED_WAKE_RETRIES, NotifyOneOutcome, wake_from};

#[axtest::axtest]
fn wake_from_retries_requeued_outcomes_until_delivery() {
    // Script R,R,D,R,D for count=2: both deliveries land, the requeued
    // waiters are retried, and exactly one retry yields.
    let mut calls = 0usize;
    let mut yields = 0usize;
    let woken = wake_from(
        2,
        || {
            let outcome = match calls {
                0 | 1 | 3 => NotifyOneOutcome::RequeuedUnavailable,
                _ => NotifyOneOutcome::Delivered,
            };
            calls += 1;
            outcome
        },
        || yields += 1,
    );
    assert_eq!(woken, 2);
    assert_eq!(calls, 5);
    assert_eq!(yields, 1);
}

#[axtest::axtest]
fn wake_from_bounds_retries_on_persistent_requeue() {
    // A permanently unplaceable waiter must terminate the loop at the retry
    // bound instead of spinning forever; the notifier panics past the bound
    // so removing the bound turns this test red without hanging the suite.
    let mut calls = 0usize;
    let woken = wake_from(
        2,
        || {
            calls += 1;
            if calls > MAX_REQUEUED_WAKE_RETRIES as usize + 1 {
                panic!("wake_from exceeded MAX_REQUEUED_WAKE_RETRIES");
            }
            NotifyOneOutcome::RequeuedUnavailable
        },
        || {},
    );
    assert_eq!(woken, 0);
    assert_eq!(calls, MAX_REQUEUED_WAKE_RETRIES as usize + 1);
}

#[axtest::axtest]
fn ax_wait_queue_wake_retries_unavailable_deliveries() {
    // review-7 discriminating regression for the one-shot wiring in
    // ax_wait_queue_wake: a real queue whose first deliveries fail with
    // RequeuedUnavailable must be retried until one lands. Reverting the
    // wiring to the notify_one() bool-folding loop returns 0 here (red):
    // that form folds RequeuedUnavailable into `false` and stops, stranding
    // the parked waiter.
    use super::fixture::spawn_staged_user_task;
    use alloc::sync::Arc;
    use ax_std::os::arceos::api::task::{
        AxWaitQueueHandle, ax_wait_queue_wait, ax_wait_queue_wake,
    };
    use ax_std::os::arceos::sync::fail_next_wake_deliveries;
    use core::{
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };


    let wq = Arc::new(AxWaitQueueHandle::new());
    let completed = Arc::new(AtomicBool::new(false));
    let worker_wq = Arc::clone(&wq);
    let worker_completed = Arc::clone(&completed);
    let worker = spawn_staged_user_task("wake-retry-real-queue-waiter", move |_task, entering| {
        entering.store(true, Ordering::Release);
        let deadline_won = ax_wait_queue_wait(&worker_wq, None);
        worker_completed.store(true, Ordering::Release);
        deadline_won
    })
    .activate();
    assert!(
        worker.wait_first_blocked(Duration::from_secs(2)),
        "waiter must park on the real queue before the wake"
    );

    fail_next_wake_deliveries(2);
    let woken1 = ax_wait_queue_wake(&wq, 1);
    let woken2 = ax_wait_queue_wake(&wq, u32::MAX);
    assert_eq!(
        woken1, 1,
        "the one-shot wake must retry RequeuedUnavailable deliveries"
    );
    assert!(
        !worker.finish_bounded(Duration::from_secs(2), "wake-retry-real-queue", move || {
            alloc::format!("woken1={woken1} woken2={woken2} waiter must run after the delivered wake")
        }, || {}),
        "the wake must win over the deadline"
    );
    assert!(completed.load(Ordering::Acquire));
}


#[axtest::axtest]
fn wake_all_returns_after_one_round_despite_reentry() {
    // review-8 real-queue check for the broadcast frontier behind
    // ax_wait_queue_wake(u32::MAX): woken tasks immediately re-wait (a later
    // sequence), and the call must still return with exactly its call-start
    // scope. The pop(None) form keeps selecting the re-entering waiters: it
    // either never returns or reports more wakes than registered waiters,
    // both of which turn this test red.
    use super::fixture::spawn_staged_user_task;
    use alloc::{sync::Arc, vec::Vec};
    use ax_std::os::arceos::api::task::{
        AxWaitQueueHandle, ax_wait_queue_wait, ax_wait_queue_wake, ax_yield_now,
    };
    use core::{
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        time::Duration,
    };

    const WORKERS: usize = 6;
    let wq = Arc::new(AxWaitQueueHandle::new());
    let stop = Arc::new(AtomicBool::new(false));
    let wakes = Arc::new(AtomicUsize::new(0));
    let mut workers = Vec::new();
    for index in 0..WORKERS {
        let worker_wq = Arc::clone(&wq);
        let worker_stop = Arc::clone(&stop);
        let worker_wakes = Arc::clone(&wakes);
        let worker = spawn_staged_user_task(
            &alloc::format!("wake-reentry-{index}"),
            move |_task, entering| {
                entering.store(true, Ordering::Release);
                loop {
                    ax_wait_queue_wait(&worker_wq, None);
                    worker_wakes.fetch_add(1, Ordering::AcqRel);
                    if worker_stop.load(Ordering::Acquire) {
                        break;
                    }
                }
                false
            },
        )
        .activate();
        workers.push(worker);
    }
    for (index, worker) in workers.iter().enumerate() {
        assert!(
            worker.wait_first_blocked(Duration::from_secs(2)),
            "reentry waiter {index} must park before the wake-all"
        );
    }
    let woken = ax_wait_queue_wake(&wq, u32::MAX);
    assert_eq!(
        woken, WORKERS,
        "the wake-all call must return exactly its call-start scope despite re-entry"
    );
    // The wake-all only makes the workers runnable: sample their shared
    // count after they have actually run (bounded yield-poll). An immediate
    // read races the scheduler; an over-delivering sweep overshoots and
    // still turns this check red.
    for _ in 0..1_000 {
        if wakes.load(Ordering::Acquire) == WORKERS {
            break;
        }
        ax_yield_now();
    }
    assert_eq!(wakes.load(Ordering::Acquire), WORKERS);
    stop.store(true, Ordering::Release);
    // Every parked waiter is covered by a release pass, and a running waiter
    // observes the stop flag instead of parking again, so no worker strands.
    for _ in 0..(WORKERS * 4) {
        ax_wait_queue_wake(&wq, u32::MAX);
    }
    for (index, worker) in workers.into_iter().enumerate() {
        assert!(
            !worker.finish_bounded(
                Duration::from_secs(2),
                "wake-reentry",
                move || alloc::format!("reentry worker {index} must exit after the stop flag"),
                || {},
            ),
            "the re-entry loop must stop by the stop flag, not the deadline"
        );
    }
}

#[axtest::axtest]
fn wake_count_limit_is_honored_on_a_real_queue() {
    // review-8 real-queue check for finite counting: ax_wait_queue_wake(2)
    // wakes exactly two of three parked waiters and leaves the third queued
    // for the next call.
    use super::fixture::spawn_staged_user_task;
    use alloc::sync::Arc;
    use ax_std::os::arceos::api::task::{AxWaitQueueHandle, ax_wait_queue_wait, ax_wait_queue_wake};
    use core::time::Duration;

    let wq = Arc::new(AxWaitQueueHandle::new());
    let mut workers = Vec::new();
    for index in 0..3 {
        let worker_wq = Arc::clone(&wq);
        let worker = spawn_staged_user_task(
            &alloc::format!("wake-limit-{index}"),
            move |_task, entering| {
                entering.store(true, core::sync::atomic::Ordering::Release);
                ax_wait_queue_wait(&worker_wq, None)
            },
        )
        .activate();
        workers.push(worker);
    }
    for (index, worker) in workers.iter().enumerate() {
        assert!(
            worker.wait_first_blocked(Duration::from_secs(2)),
            "limit waiter {index} must park before the wake"
        );
    }
    let woken1 = ax_wait_queue_wake(&wq, 2);
    assert_eq!(woken1, 2, "the finite wake must stop at its count");
    let woken2 = ax_wait_queue_wake(&wq, 1);
    assert_eq!(woken2, 1, "the remaining waiter is woken by the next call");
    for (index, worker) in workers.into_iter().enumerate() {
        assert!(
            !worker.finish_bounded(
                Duration::from_secs(2),
                "wake-limit",
                move || alloc::format!("limit waiter {index} must run after its wake"),
                || {},
            ),
            "the wake must win over the deadline"
        );
    }
}

#[axtest::axtest]
fn unplaceable_waiter_recovers_on_a_later_wake() {
    // review-8 real-queue check for the retry bound: deliveries failing
    // beyond MAX_REQUEUED_WAKE_RETRIES leave the waiter queued, and a later
    // wake still delivers it. Folding RequeuedUnavailable into Empty (the
    // pre-review-5 form) or detaching the waiter on the failed requeue turns
    // this test red.
    use super::fixture::spawn_staged_user_task;
    use alloc::sync::Arc;
    use ax_std::os::arceos::api::task::{AxWaitQueueHandle, ax_wait_queue_wait, ax_wait_queue_wake};
    use ax_std::os::arceos::sync::{MAX_REQUEUED_WAKE_RETRIES, fail_next_wake_deliveries};
    use core::time::Duration;

    let wq = Arc::new(AxWaitQueueHandle::new());
    let worker_wq = Arc::clone(&wq);
    let worker = spawn_staged_user_task("wake-unplaceable", move |_task, entering| {
        entering.store(true, core::sync::atomic::Ordering::Release);
        ax_wait_queue_wait(&worker_wq, None)
    })
    .activate();
    assert!(
        worker.wait_first_blocked(Duration::from_secs(2)),
        "the waiter must park before the injected failures"
    );
    fail_next_wake_deliveries(MAX_REQUEUED_WAKE_RETRIES + 1);
    let woken1 = ax_wait_queue_wake(&wq, 1);
    assert_eq!(
        woken1, 0,
        "deliveries failing beyond the retry bound leave the waiter queued"
    );
    let woken2 = ax_wait_queue_wake(&wq, 1);
    assert_eq!(
        woken2, 1,
        "the still-queued waiter is delivered by a later wake"
    );
    assert!(
        !worker.finish_bounded(
            Duration::from_secs(2),
            "wake-unplaceable",
            || alloc::format!("woken1={woken1} woken2={woken2} the waiter must recover"),
            || {},
        ),
        "the recovery wake must win over the deadline"
    );
}
