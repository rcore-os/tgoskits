use core::ffi::c_int;

use ax_runtime::task::thread::{TaskError, current::yield_current_cpu};

/// Relinquish the CPU, and switches to another task.
pub fn sys_sched_yield() -> c_int {
    if let Err(error) = yield_current_cpu() {
        return report_sched_yield_failure(error);
    }
    debug!("sys_sched_yield => Ok(0)");
    0
}

#[cold]
#[inline(never)]
fn report_sched_yield_failure(error: TaskError) -> c_int {
    syscall_body!(sys_sched_yield, {
        warn!("failed to yield current task: {error}");
        Err::<c_int, _>(crate::PosixError::EAGAIN)
    })
}

/// Get current thread ID.
pub fn sys_getpid() -> c_int {
    syscall_body!(sys_getpid, {
        let id = ax_runtime::task::thread::current::current_thread_id().map_err(|error| {
            warn!("failed to read current task identity: {error}");
            crate::PosixError::EAGAIN
        })?;
        Ok(id.as_u64() as c_int)
    })
}

/// Exit current task
#[track_caller]
pub fn sys_exit(exit_code: c_int) -> ! {
    debug!("sys_exit <= {exit_code}");
    ax_runtime::thread::exit_current(exit_code);
}
