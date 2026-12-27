//! Time-related operations.

pub use ax_plat::time::{
    Duration, MICROS_PER_SEC, MILLIS_PER_SEC, NANOS_PER_MICROS, NANOS_PER_MILLIS, NANOS_PER_SEC,
    SchedulerClockError, SchedulerClockStability, TimeValue, WallTimeError, busy_wait,
    busy_wait_until, cancel_oneshot_timer, current_ticks, epochoffset_nanos, init_scheduler_clock,
    irq_num, monotonic_time, monotonic_time_nanos, nanos_to_ticks,
    oneshot_timer_requires_irq_quiesce, resume_oneshot_timer, scheduler_clock_hardirq_sample,
    scheduler_clock_source, scheduler_clock_stability, scheduler_clock_tick, set_oneshot_timer,
    set_wall_time, shutdown_scheduler_clock, ticks_to_nanos, wall_time, wall_time_nanos,
};

/// Initializes the wall-clock epoch offset from the current epoch time.
///
/// `epoch_time_nanos` is nanoseconds since the Unix epoch. The implementation
/// subtracts elapsed monotonic time to derive the boot offset and installs it
/// only once. Returns `true` if this call installed the offset and `false` if
/// it was already initialized or the host-test stub is active.
pub fn try_init_epoch_offset(epoch_time_nanos: u64) -> bool {
    #[cfg(any(test, feature = "host-test"))]
    {
        let _ = epoch_time_nanos;
        false
    }

    #[cfg(not(any(test, feature = "host-test")))]
    crate::platform::try_init_epoch_offset(epoch_time_nanos)
}
