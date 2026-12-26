use std::{
    thread,
    time::{Duration, Instant},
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
    Ok(())
}
