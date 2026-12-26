use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use ax_std::{
    os::arceos::{
        task::thread::{ThreadState, WakeResult},
        thread::builder,
    },
    thread::{PeriodicSleepError, PeriodicSleepOutcome, sleep_periodic},
    time::Instant as MonotonicInstant,
};

pub fn run() -> crate::TestResult {
    use ax_std::os::arceos::api::{task::ax_sleep_until, time::ax_monotonic_time};
    assert_eq!(ax_sleep_until(ax_monotonic_time()), Ok(false));
    assert!(ax_sleep_until(Duration::MAX).is_err());
    assert_eq!(
        ax_sleep_until(ax_monotonic_time() + Duration::from_millis(10)),
        Ok(true)
    );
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

fn test_periodic_sleep() {
    let period = Duration::from_millis(400);
    let start_after = period * 2 + period * 3 / 5;
    let release_at = period * 3;
    // Watchdog for an erroneous full relative sleep, not a scheduling latency guarantee.
    let finish_before = release_at + period * 2 / 5;
    let anchor = MonotonicInstant::now();
    let waiting_for_third = Arc::new(AtomicBool::new(false));
    let worker_stage = Arc::clone(&waiting_for_third);
    let worker = builder("periodic-sleep".into())
        .spawn(move || {
            let mut release = anchor;
            // The sum fits Instant, but the absolute release is outside the kernel time domain.
            assert_eq!(
                sleep_periodic(&mut release, Duration::from_nanos(u64::MAX)),
                Err(PeriodicSleepError::DeadlineOverflow)
            );
            assert_eq!(release - anchor, Duration::ZERO);
            thread::sleep(start_after.saturating_sub(anchor.elapsed()));
            let started = anchor.elapsed();
            assert!(
                (start_after..release_at).contains(&started),
                "periodic setup: started at {started:?} since anchor, expected \
                 {start_after:?}..{release_at:?}"
            );
            for step in 1..=2 {
                let outcome = sleep_periodic(&mut release, period).expect("valid missed release");
                let elapsed = anchor.elapsed();
                assert_eq!(
                    outcome,
                    PeriodicSleepOutcome::ReleaseReached,
                    "release {step} at {elapsed:?} since anchor"
                );
                assert_eq!(release - anchor, period * step, "phase of release {step}");
                assert!(
                    elapsed < release_at,
                    "missed release {step} returned at {elapsed:?}, after the observation window \
                     for {release_at:?}"
                );
            }

            // After this publication, only the third periodic call can block the worker.
            worker_stage.store(true, Ordering::Release);
            let outcome = sleep_periodic(&mut release, period).expect("valid future release");
            let returned = anchor.elapsed();
            assert_eq!(
                outcome,
                PeriodicSleepOutcome::BeforeRelease,
                "third release at {returned:?} since anchor"
            );
            assert_eq!(release - anchor, release_at, "phase of third release");
            assert!(
                (release_at..finish_before).contains(&returned),
                "periodic wait returned at {returned:?} since anchor, expected \
                 {release_at:?}..{finish_before:?}"
            );
        })
        .expect("periodic worker must start");

    let mut runtime_at_wake = None;
    let mut blocked_again = false;
    loop {
        let waiting = waiting_for_third.load(Ordering::Acquire);
        let state = worker.state();
        let elapsed = anchor.elapsed();
        if waiting && state == ThreadState::Blocked && !blocked_again && elapsed < release_at {
            let runtime = worker.runtime().unwrap().charged_runtime_ns();
            if let Some(before) = runtime_at_wake {
                // A remote wake can leave the old Blocked state visible until activation.
                blocked_again = runtime > before && worker.state() == ThreadState::Blocked;
            } else {
                runtime_at_wake = Some(runtime);
                assert_eq!(worker.wake_handle().wake(), WakeResult::Notified);
                assert!(anchor.elapsed() < release_at, "notification was not early");
            }
        }
        if state == ThreadState::Exited {
            break;
        }
        assert!(
            blocked_again || elapsed < release_at,
            "no second block before {release_at:?}: now={elapsed:?}, third={waiting}, \
             state={state:?}, runtime_at_wake={runtime_at_wake:?}"
        );
        assert!(
            elapsed < finish_before,
            "periodic worker did not finish before {finish_before:?} since anchor: \
             now={elapsed:?}, state={state:?}"
        );
        thread::yield_now();
    }
    assert_eq!(worker.join().expect("periodic worker must be reaped"), 0);
    assert!(
        blocked_again,
        "periodic worker did not block again after the early notification"
    );
}
