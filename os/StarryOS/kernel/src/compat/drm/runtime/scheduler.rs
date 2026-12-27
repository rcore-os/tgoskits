//! Bind deferred DRM work to the native scheduler, including kernel threads.

use alloc::string::String;
use core::time::Duration;

use ax_task::{
    runtime::{RuntimeStatus, task_runtime},
    thread::{TaskError, ThreadBuilder, current},
};

use crate::compat::drm::runtime::{
    config::{EAGAIN, EINVAL, EIO, ENODEV, ENOMEM},
    worker::TaskEntry,
};

pub(crate) fn can_block_current() -> bool {
    current::validate_blocking_context().is_ok()
}

pub(crate) fn current_task_id() -> Option<u64> {
    if task_runtime::in_hard_irq() {
        None
    } else {
        current::current_thread_id().ok().map(|id| id.as_u64())
    }
}

fn task_error(error: TaskError) -> i32 {
    match error {
        TaskError::NotInitialized | TaskError::NoRunnableThread => -ENODEV,
        TaskError::UnsafeContext | TaskError::ThreadCapacity | TaskError::TimerCapacity => -EAGAIN,
        TaskError::InvalidConfiguration => -EINVAL,
        TaskError::RuntimeFailure(status) if status == RuntimeStatus::NoMemory as u32 => -ENOMEM,
        _ => {
            log::error!("DRM task runtime: {error}");
            -EIO
        }
    }
}

pub(crate) fn sleep_ns(nanos: u64) -> Result<(), i32> {
    current::validate_blocking_context().map_err(task_error)?;
    current::sleep(Duration::from_nanos(nanos));
    Ok(())
}

pub(crate) fn spawn(name: String, entry: TaskEntry) -> Result<(), i32> {
    current::validate_blocking_context().map_err(task_error)?;
    let builder = ThreadBuilder::new(name);
    let handle = builder.spawn(entry).map_err(task_error)?;
    // The scheduler retains the detached worker until exit.
    drop(handle);
    Ok(())
}
