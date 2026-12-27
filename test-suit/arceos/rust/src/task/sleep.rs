use std::{
    sync::{Arc, OnceLock},
    thread,
    time::{Duration, Instant},
};

use ax_std::{
    os::arceos::{
        task::thread::{ThreadHandle, ThreadState, WakeResult},
        thread::builder,
    },
    thread::{PeriodicSleepError, PeriodicSleepOutcome, sleep_periodic},
    time::Instant as MonotonicInstant,
};

pub fn run() -> crate::TestResult {
    use ax_std::os::arceos::api::{task::ax_sleep_until, time::ax_monotonic_time};
    assert_eq!(ax_sleep_until(ax_monotonic_time()), Ok(false));
    assert!(ax_sleep_until(Duration::MAX).is_err());
    let deadline = ax_monotonic_time() + Duration::from_millis(10);
    assert_eq!(ax_sleep_until(deadline), Ok(true));
    assert!(ax_monotonic_time() >= deadline);
    let requested = Duration::from_millis(100);
    let tolerance = Duration::from_millis(5);
    let started = Instant::now();
    thread::sleep(requested);
    assert!(
        started.elapsed() >= requested - tolerance,
        "std sleep returned before its requested duration"
    );
    test_periodic_sleep(requested - tolerance);
    Ok(())
}

fn test_periodic_sleep(history: Duration) {
    // Reuse the time already covered by std sleep. Two short missed periods
    // leave room for a longer wait on the same timeline without a setup sleep.
    let missed_period = Duration::from_millis(5);
    let period = Duration::from_millis(250);
    let remaining = period + missed_period * 2 - history;
    let third_wait = Arc::new(OnceLock::new());
    let worker_wait = Arc::clone(&third_wait);
    let worker = builder("periodic-sleep".into())
        .spawn(move || {
            let started = MonotonicInstant::now();
            let anchor = started - history;
            let mut release = anchor;
            assert_eq!(
                sleep_periodic(&mut release, Duration::from_nanos(u64::MAX)),
                Err(PeriodicSleepError::DeadlineOverflow)
            );
            assert_eq!(release - anchor, Duration::ZERO);
            for step in 1..=2 {
                assert_eq!(
                    sleep_periodic(&mut release, missed_period),
                    Ok(PeriodicSleepOutcome::ReleaseReached)
                );
                assert_eq!(
                    release - anchor,
                    missed_period * step,
                    "phase of release {step}"
                );
            }

            // Only the third call can block after publication.
            assert!(worker_wait.set(started).is_ok());
            let outcome = sleep_periodic(&mut release, period);
            let elapsed = started.elapsed();
            assert_eq!(outcome, Ok(PeriodicSleepOutcome::BeforeRelease));
            assert_eq!(release - started, remaining);
            // A fresh relative sleep would take at least one whole period.
            assert!(
                (remaining..period).contains(&elapsed),
                "third release after {elapsed:?}"
            );
        })
        .expect("periodic worker must start");

    let setup = Instant::now();
    let started = loop {
        if let Some(started) = third_wait.get() {
            break *started;
        }
        assert!(
            setup.elapsed() < Duration::from_secs(5),
            "periodic worker stalled before third wait"
        );
        thread::yield_now();
    };
    let before = wait_for_block(&worker, started, remaining, None);
    assert_eq!(worker.wake_handle().wake(), WakeResult::Notified);
    wait_for_block(&worker, started, remaining, Some(before));
    assert_eq!(worker.join().expect("periodic worker must be reaped"), 0);
}

// A remote notification may still expose the original Blocked state. Require
// CPU progress since the notification and recheck the state after sampling.
fn wait_for_block(
    worker: &ThreadHandle,
    started: MonotonicInstant,
    remaining: Duration,
    after: Option<u64>,
) -> u64 {
    loop {
        let state = worker.state();
        assert_ne!(
            state,
            ThreadState::Exited,
            "worker exited before block, after={after:?}"
        );
        if state == ThreadState::Blocked {
            let runtime = worker
                .runtime()
                .expect("periodic worker runtime")
                .charged_runtime_ns();
            if after.is_none_or(|before| runtime > before) && worker.state() == ThreadState::Blocked
            {
                assert!(started.elapsed() < remaining, "late block, after={after:?}");
                return runtime;
            }
        }
        assert!(
            started.elapsed() < remaining,
            "no block before release: state={state:?}, after={after:?}"
        );
        thread::yield_now();
    }
}
