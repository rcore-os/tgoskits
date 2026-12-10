//! Starry DRM ioctl dispatch for an open file session.

mod syncobj;

use kdrm_core::{drm_file_types::DrmFile, drm_ioctl_upstream::dispatch_ioctl};
use linux_drm_uapi::uapi_drm_consts::DRM_IOCTL_SYNCOBJ_DESTROY;

use super::{errno_from_linux, user_memory};
use crate::{StarryResult, task::UserTaskRef};

/// Run an ioctl using the calling thread's actual process address space.
///
/// # Safety
/// `session` must be null or the live DRM session borrowed from the open file
/// for this ioctl, with live device and minor backpointers. `current` must be
/// the executing user task, since legacy handlers also resolve credentials
/// and nested pointers there.
pub(crate) unsafe fn ioctl(
    current: &UserTaskRef,
    session: *mut DrmFile,
    cmd: u32,
    arg: usize,
) -> StarryResult<usize> {
    let process = &current.as_thread().proc_data;
    // Each copy pins the actual MM only for that copy; no MM guard crosses dispatch.
    let read = |data: &mut [u8]| {
        process
            .pin_aspace()
            .is_ok_and(|mm| user_memory::read(&mm, arg, data))
    };
    let write = |data: &[u8]| {
        process
            .pin_aspace()
            .is_ok_and(|mm| user_memory::write(&mm, arg, data))
    };
    // Match the DRM type and request number, independent of the encoded
    // payload size and direction bits.
    let result = if cmd & 0xffff == DRM_IOCTL_SYNCOBJ_DESTROY & 0xffff {
        // SAFETY: The caller retains the session, minor and device through dispatch.
        unsafe { syncobj::dispatch_destroy(session, cmd, read, write) }
    } else {
        // SAFETY: The caller retains the session and its registered driver
        // through dispatch and is the executing task for legacy handlers.
        unsafe { dispatch_ioctl(session, cmd, read, write) }
    };
    if result < 0 {
        Err(errno_from_linux(result))
    } else {
        Ok(result as usize)
    }
}
