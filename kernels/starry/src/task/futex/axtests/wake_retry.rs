//! CI-executed regression tests for the one-shot wake retry policy behind
//! `ax_wait_queue_wake` (review-6: previously an ax-api host test that the
//! std-test whitelist never ran).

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
