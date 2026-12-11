//! Native syncobj ioctls sharing the session's owned handle table.

use core::sync::atomic::Ordering;

use drm_kapi::config::{EINVAL, ENODEV, EOPNOTSUPP};
use kdrm_core::{
    drm_file_types::DrmFile,
    drm_ioctl_upstream::DRIVER_SYNCOBJ,
    drm_syncobj_upstream::{create_syncobj_handle, destroy_syncobj_handle},
};
use linux_drm_uapi::{
    uapi_drm_consts::{
        DRM_IOCTL_SYNCOBJ_CREATE, DRM_IOCTL_SYNCOBJ_DESTROY, DRM_SYNCOBJ_CREATE_SIGNALED,
    },
    uapi_drm_types::{DrmSyncobjCreate, DrmSyncobjDestroy},
};

use super::envelope::with_ioctl_payload;

/// Execute a DRM_IOWR syncobj create or destroy request through the shared payload envelope.
///
/// # Safety
/// A non-null `session` must be a live open DRM session with live minor and
/// device backpointers. `cmd` must have the type and number of SYNCOBJ_CREATE or SYNCOBJ_DESTROY.
pub(super) unsafe fn dispatch_handle_request(
    session: *mut DrmFile,
    cmd: u32,
    read: impl FnOnce(&mut [u8]) -> bool,
    write: impl FnOnce(&[u8]) -> bool,
) -> i32 {
    if session.is_null() {
        return -EINVAL;
    }
    // SAFETY: The caller retains the live session, minor and device.
    let dev = unsafe { (*(*session).minor).dev };
    // SAFETY: The retained device owns the atomic for the full dispatch.
    let unplugged = unsafe { &(*dev).unplugged };
    if unplugged.load(Ordering::Acquire) {
        return -ENODEV;
    }

    let create = cmd & 0xffff == DRM_IOCTL_SYNCOBJ_CREATE & 0xffff;
    // Both the payload size and the copy directions come from the command's
    // own definition; userspace only chooses how many of those bytes are used.
    let canonical_cmd = if create {
        DRM_IOCTL_SYNCOBJ_CREATE
    } else {
        DRM_IOCTL_SYNCOBJ_DESTROY
    };
    let struct_size = if create {
        size_of::<DrmSyncobjCreate>()
    } else {
        size_of::<DrmSyncobjDestroy>()
    };
    with_ioctl_payload(cmd, canonical_cmd, read, write, |payload| {
        // Linux rechecks the unplugged state after the faultable copy-in and
        // before any permission check or handler side effect.
        if unplugged.load(Ordering::Acquire) {
            return -ENODEV;
        }
        // SAFETY: The retained device's feature mask is fixed after registration.
        if unsafe { (*dev).driver_features } & DRIVER_SYNCOBJ == 0 {
            return -EOPNOTSUPP;
        }

        // Both requests are DRM_RENDER_ALLOW with no auth or master requirement.
        // The envelope sizes the payload from the canonical command, whose
        // encoded size is the UAPI struct size asserted in `linux-drm-uapi`.
        let [handle, flags_or_pad]: [u32; 2] =
            bytemuck::pod_read_unaligned(&payload[..struct_size]);
        if create {
            if flags_or_pad & !DRM_SYNCOBJ_CREATE_SIGNALED != 0 {
                -EINVAL
            } else {
                // SAFETY: The ioctl retains the open session through insertion.
                match unsafe {
                    create_syncobj_handle(session, flags_or_pad & DRM_SYNCOBJ_CREATE_SIGNALED != 0)
                } {
                    Ok(handle) => {
                        payload[..size_of::<u32>()].copy_from_slice(&handle.to_ne_bytes());
                        0
                    }
                    Err(error) => error,
                }
            }
        } else if flags_or_pad != 0 {
            -EINVAL
        } else {
            // SAFETY: The ioctl retains the session through removal and release.
            unsafe { destroy_syncobj_handle(session, handle) }.map_or_else(|error| error, |()| 0)
        }
    })
}
