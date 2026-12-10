//! Linux DRM compatibility for Starry file sessions.

mod backend;
mod device;
mod mapping;
pub(crate) mod runtime;
pub(crate) mod user_memory;

pub(crate) use device::{DeviceOwner, device};
use drm_kapi::config::ERESTARTSYS;
use kdrm_core::{drm_file_types::DrmFile, drm_ioctl_upstream::dispatch_ioctl};
pub(crate) use mapping::{mmap, mmap_gem_object};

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

/// Initialize the shared DRM services and register the RDIF-backed device.
///
/// Call this after `ax_graphics::init_gpu()` and before publishing the Starry DRM
/// nodes. A machine without a registered VirtIO GPU remains usable and does
/// not publish a DRM device.
pub(crate) fn init_device() -> Result<(), i32> {
    // Do not initialize the DRM runtime service layer when no RDIF device can
    // publish a DRM node. ArceOS GPU discovery precedes Starry startup.
    if !ax_graphics::has_gpu()
        || !ax_graphics::has_display_controller()
        || ax_graphics::identity().is_none_or(|identity| identity.driver_name != "virtio_gpu")
    {
        return Ok(());
    }
    runtime::init()?;
    device::init()
}
