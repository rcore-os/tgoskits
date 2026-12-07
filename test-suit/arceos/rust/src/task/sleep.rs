use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use ax_std::{
    os::arceos::{task::thread::ThreadState, thread::builder},
    thread::{PeriodicDelayOutcome, sleep_periodic},
    time::Instant as MonotonicInstant,
};

pub fn run() -> crate::TestResult {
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
    // An extra relative sleep would finish no earlier than start_after + period.
    let finish_before = release_at + period * 2 / 5;
    let anchor = MonotonicInstant::now();
    let waiting_for_third = Arc::new(AtomicBool::new(false));
    let worker_stage = Arc::clone(&waiting_for_third);
    let worker = builder("periodic-sleep".into())
        .spawn(move || {
            let mut release = anchor;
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
                    PeriodicDelayOutcome::ReachedDeadline,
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
                PeriodicDelayOutcome::FutureDeadline,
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

    let mut saw_blocked = false;
    loop {
        let waiting = waiting_for_third.load(Ordering::Acquire);
        let state = worker.state();
        let elapsed = anchor.elapsed();
        saw_blocked |= waiting && state == ThreadState::Blocked && elapsed < release_at;
        if state == ThreadState::Exited {
            break;
        }
        assert!(
            saw_blocked || elapsed < release_at,
            "no periodic block by {release_at:?} since anchor: now={elapsed:?}, third={waiting}, \
             state={state:?}"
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
        saw_blocked,
        "periodic worker exited without an observed block before {release_at:?} since anchor"
    );
}
