// SPDX-License-Identifier: MIT
//! Pending signals for blocking DRM operations.
use core::ffi::c_void;

#[cfg(all(test, not(axtest)))]
pub(crate) use crate::compat::drm::test_support::no_pending_host_signal as signal_pending_state;
#[cfg(any(not(test), axtest))]
pub(crate) use crate::pseudofs::dev::drm_file::starry_signal_pending_state as signal_pending_state;

/// # Safety
/// The token identifies a live task.
pub unsafe fn signal_pending(task: *mut c_void) -> bool {
    // SAFETY: Propagates the caller's guarantee that `task` is a live opaque task identity accepted
    // by the installed signal provider to `signal_pending_state`.
    unsafe {
        signal_pending_state(
            crate::compat::drm::runtime::wait::TASK_INTERRUPTIBLE as i32,
            task,
        )
    }
}

/// Check the current task using its opaque scheduler identity. The host callback
/// must treat the pointer-shaped token as an integer identity, never dereference it.
pub fn signal_pending_current() -> bool {
    let Some(task) = crate::compat::drm::runtime::worker::current_task_id()
        .and_then(|task| usize::try_from(task).ok())
        .filter(|task| *task != 0)
    else {
        return false;
    };
    let task_ptr = task as *mut c_void;
    // SAFETY: `task_ptr` is derived from the non-zero integer ID of the currently executing task,
    // which is valid and live for the duration of this call and matches the opaque token contract.
    unsafe { signal_pending(task_ptr) }
}
