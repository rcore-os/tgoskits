//! Pure timer sleeps have no condition queue or external registration.
use core::time::Duration;

use super::{CurrentParkStart, begin_current_park};
use crate::{runtime::task_runtime, thread::TaskError, time::MonotonicDeadline};

/// Sleeps for at least the requested duration.
#[track_caller]
pub fn sleep(duration: Duration) {
    sleep_until(task_runtime::monotonic_now().deadline_after(duration));
}

/// Sleeps until an absolute monotonic deadline.
#[track_caller]
pub fn sleep_until(deadline: MonotonicDeadline) {
    try_sleep_until(deadline).expect("timed sleep requires a valid park and timer");
}

/// Returns true if the first clock sample preceded the deadline, even if a
/// notification or preemption consumed the remaining interval before commit.
pub fn try_sleep_until(deadline: MonotonicDeadline) -> Result<bool, TaskError> {
    if task_runtime::monotonic_now().reached(deadline) {
        return Ok(false);
    }
    loop {
        if let CurrentParkStart::Prepared(mut park) = begin_current_park()? {
            if let Err(error) = park.arm_deadline(deadline) {
                park.cancel()?;
                return Err(error);
            }
            park.commit()?;
        }
        if task_runtime::monotonic_now().reached(deadline) {
            return Ok(true);
        }
    }
}
