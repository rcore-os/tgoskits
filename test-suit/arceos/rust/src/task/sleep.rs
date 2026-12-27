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
    // Even on a fresh boot, leave enough clock history to backdate the periodic anchor.
    let deadline = (ax_monotonic_time() + PERIOD / 2).max(history());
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
    test_periodic_sleep();
    Ok(())
}

const PERIOD: Duration = Duration::from_millis(600);

fn history() -> Duration {
    PERIOD * 2 + PERIOD / 2
}

fn test_periodic_sleep() {
    let third_wait = Arc::new(OnceLock::new());
    let worker_wait = Arc::clone(&third_wait);
    let worker = builder("periodic-sleep".into())
        .spawn(move || {
            let started = MonotonicInstant::now();
            let anchor = started - history();
            let mut release = anchor;
            assert_eq!(
                sleep_periodic(&mut release, Duration::from_nanos(u64::MAX)),
                Err(PeriodicSleepError::DeadlineOverflow)
            );
            assert_eq!(release - anchor, Duration::ZERO);
            for step in 1..=2 {
                assert_eq!(
                    sleep_periodic(&mut release, PERIOD),
                    Ok(PeriodicSleepOutcome::ReleaseReached)
                );
                assert_eq!(release - anchor, PERIOD * step, "phase of release {step}");
            }

            // Only the third call can block after publication.
            assert!(worker_wait.set(started).is_ok());
            let outcome = sleep_periodic(&mut release, PERIOD);
            let elapsed = started.elapsed();
            assert_eq!(outcome, Ok(PeriodicSleepOutcome::BeforeRelease));
            assert_eq!(release - anchor, PERIOD * 3);
            // A fresh relative sleep would take at least one whole period.
            assert!(
                (PERIOD / 2..PERIOD).contains(&elapsed),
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
    let before = wait_for_block(&worker, started, None);
    assert_eq!(worker.wake_handle().wake(), WakeResult::Notified);
    wait_for_block(&worker, started, Some(before));
    assert_eq!(worker.join().expect("periodic worker must be reaped"), 0);
}

// A remote notification may still expose the original Blocked state. Require
// CPU progress since the notification and recheck the state after sampling.
fn wait_for_block(worker: &ThreadHandle, started: MonotonicInstant, after: Option<u64>) -> u64 {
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
                assert!(
                    started.elapsed() < PERIOD / 2,
                    "late block, after={after:?}"
                );
                return runtime;
            }
        }
        assert!(
            started.elapsed() < PERIOD / 2,
            "no block before release: state={state:?}, after={after:?}"
        );
        thread::yield_now();
    }
}
