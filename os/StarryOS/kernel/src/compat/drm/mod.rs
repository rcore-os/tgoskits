//! Linux DRM compatibility for Starry file sessions.

pub(crate) mod user_memory;

use drm_kapi::config::ERESTARTSYS;
use kdrm_core::{drm_file_types::DrmFile, drm_ioctl_upstream::dispatch_ioctl};

use crate::{Errno, StarryError, StarryResult, task::UserTaskRef};

/// Run an ioctl using the calling thread's actual process address space.
///
/// # Safety
/// `session` must be null or the live DRM session borrowed from the open file
/// for this ioctl. `current` must be the executing user task, since the
/// existing DRM handlers also resolve credentials and nested pointers there.
pub(crate) unsafe fn ioctl(
    current: &UserTaskRef,
    session: *mut DrmFile,
    cmd: u32,
    arg: usize,
) -> StarryResult<usize> {
    let process = &current.as_thread().proc_data;
    // SAFETY: The caller retains the DRM session while the dispatcher runs.
    // Each nonempty copy pins the actual MM only for that copy; no MM guard
    // is held across the handler, which may fault on nested pointers or wait.
    let result = unsafe {
        dispatch_ioctl(
            session,
            cmd,
            |data| {
                process
                    .pin_aspace()
                    .is_ok_and(|mm| user_memory::read(&mm, arg, data))
            },
            |data| {
                process
                    .pin_aspace()
                    .is_ok_and(|mm| user_memory::write(&mm, arg, data))
            },
        )
    };
    if result < 0 {
        Err(errno_from_linux(result))
    } else {
        Ok(result as usize)
    }
}

pub(crate) fn errno_from_linux(result: i32) -> StarryError {
    let errno = result.saturating_neg();
    if errno == ERESTARTSYS {
        // Starry's signal-return path turns the internal code into EINTR or
        // restarts the call according to the installed handler's SA_RESTART.
        StarryError::Interrupted
    } else {
        StarryError::from(Errno::new(errno))
    }
}
