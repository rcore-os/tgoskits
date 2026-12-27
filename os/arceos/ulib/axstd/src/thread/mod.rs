//! Native threads.

mod multi;
use core::num::NonZero;

use ax_api::task as api;
pub use ax_api::task::{AxCpuMask, RtPriority, SchedulePolicy};
pub use multi::*;

pub use crate::time::periodic::{PeriodicSleepError, PeriodicSleepOutcome, sleep_periodic};

/// Changes the current thread's base priority without switching policies.
///
/// For FIFO and RoundRobin, higher values in `1..=99` take precedence.
/// For Fair, the value is a nice level in `-20..=19` (lower is more urgent).
/// A priority change can cause the calling thread to be preempted.
///
/// See [`ax_api::task::ax_set_current_priority`] for context and error semantics.
pub fn set_current_priority(prio: isize) -> crate::StdResult {
    Ok(api::ax_set_current_priority(prio)?)
}

/// Sets the scheduling policy and parameters of the current thread.
///
/// See [`ax_api::task::ax_set_current_policy`] for context and error semantics.
pub fn set_current_policy(policy: api::SchedulePolicy) -> crate::StdResult {
    Ok(api::ax_set_current_policy(policy)?)
}

/// Current thread gives up the CPU time voluntarily, and switches to another
/// ready thread.
#[track_caller]
pub fn yield_now() {
    api::ax_yield_now();
}

/// Exits the current thread.
#[track_caller]
pub fn exit(exit_code: i32) -> ! {
    api::ax_exit(exit_code);
}

/// Current thread is going to sleep for the given duration.
#[track_caller]
pub fn sleep(dur: core::time::Duration) {
    sleep_until(ax_api::time::ax_monotonic_time() + dur);
}

/// Current thread is going to sleep, it will be woken up at the given deadline.
/// The deadline is measured against the monotonic clock.
#[track_caller]
pub fn sleep_until(deadline: ax_api::time::AxTimeValue) {
    api::ax_sleep_until(deadline).expect("invalid sleep deadline or scheduler context");
}

/// Returns an estimate of the default amount of parallelism a program should use.
///
/// Here we directly return the number of available logical CPUs, representing
/// the theoretical maximum parallelism.
pub fn available_parallelism() -> crate::StdResult<NonZero<usize>> {
    NonZero::new(ax_api::sys::ax_get_cpu_num()).ok_or(crate::StdError::NoAvailableCpu)
}
