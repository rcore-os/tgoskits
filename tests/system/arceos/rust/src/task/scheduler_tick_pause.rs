use std::{
    hint::spin_loop,
    thread,
    time::{Duration, Instant},
};

use ax_runtime::diagnostics::{periodic_scheduler_tick_count, with_scheduler_tick_paused};
use ax_std::os::arceos::task::thread::ThreadBuilder;

const PROGRESS_TIMEOUT: Duration = Duration::from_secs(2);

fn periodic_ticks() -> u64 {
    periodic_scheduler_tick_count().expect("periodic tick counter must be enabled")
}

fn wait_for_periodic_tick(failure: &str) {
    let initial_ticks = periodic_ticks();
    let start = Instant::now();
    while periodic_ticks() == initial_ticks {
        assert!(start.elapsed() < PROGRESS_TIMEOUT, "{failure}");
        spin_loop();
    }
}

pub fn run() -> crate::TestResult {
    wait_for_periodic_tick("periodic tick was not running before the pause");
    with_scheduler_tick_paused(|| {
        let initial_ticks = periodic_ticks();
        let peer = ThreadBuilder::new("tick-pause-peer".into())
            .spawn(|| ax_std::thread::exit(17))
            .unwrap();
        assert_eq!(peer.join().unwrap(), 17);
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(25) {
            spin_loop();
        }
        assert_eq!(
            periodic_ticks(),
            initial_ticks,
            "peer exit canceled the owner's pause"
        );

        // The sleep deadline must still wake the owner after entering idle.
        thread::sleep(Duration::from_millis(25));
        assert_eq!(periodic_ticks(), initial_ticks);
    })
    .unwrap();
    wait_for_periodic_tick("periodic tick did not resume after the closure returned");

    let owner = ThreadBuilder::new("tick-pause-owner".into())
        .spawn(|| with_scheduler_tick_paused(|| ax_std::thread::exit(23)).unwrap())
        .unwrap();
    assert_eq!(owner.join().unwrap(), 23);
    // Busy-wait with IRQs enabled so this task directly observes a real
    // scheduler tick without arming a sleep timer or entering the scheduler.
    wait_for_periodic_tick("periodic tick did not resume after its owner exited");
    Ok(())
}
