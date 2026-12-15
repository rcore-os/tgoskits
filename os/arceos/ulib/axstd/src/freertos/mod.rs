//! Task-context FreeRTOS V11.2.0 source ABI for the ArceOS single-core profile.

use core::time::Duration;

use ax_runtime::task::{runtime::task_runtime, time::MonotonicDeadline};

mod queue;
mod task;

type BaseType = isize;
type UBaseType = usize;
type TickType = u32;

const PD_FAIL: BaseType = 0;
const PD_PASS: BaseType = 1;
const TICK_NANOS: u64 = 1_000_000;

/// Converts a positive tick count once, relative to the current tick boundary.
fn tick_deadline(ticks: TickType) -> MonotonicDeadline {
    let now = task_runtime::monotonic_now();
    let remaining = u64::from(ticks) * TICK_NANOS - now.as_nanos() % TICK_NANOS;
    now.deadline_after(Duration::from_nanos(remaining))
}
