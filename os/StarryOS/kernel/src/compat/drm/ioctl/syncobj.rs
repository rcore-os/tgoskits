//! Native syncobj ioctls sharing the session's owned handle table.

use drm_kapi::config::{EINVAL, EOPNOTSUPP};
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

/// # Safety
/// The caller keeps the session live and passes the canonical command and
/// its initialized, zero-extended payload after checking access.
pub(super) unsafe fn handle(session: *mut DrmFile, cmd: u32, payload: &mut [u8]) -> i32 {
    // SAFETY: The open session retains the device and its immutable features.
    if unsafe { (*(*(*session).minor).dev).driver_features } & DRIVER_SYNCOBJ == 0 {
        return -EOPNOTSUPP;
    }
    let create = cmd == DRM_IOCTL_SYNCOBJ_CREATE;
    let struct_size = if create {
        size_of::<DrmSyncobjCreate>()
    } else {
        debug_assert_eq!(cmd, DRM_IOCTL_SYNCOBJ_DESTROY);
        size_of::<DrmSyncobjDestroy>()
    };
    let [handle, flags_or_pad]: [u32; 2] = bytemuck::pod_read_unaligned(&payload[..struct_size]);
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
}
