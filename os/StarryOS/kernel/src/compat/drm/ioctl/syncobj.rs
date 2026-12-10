//! Native syncobj ioctls sharing the session's owned handle table.

use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use drm_kapi::config::{EFAULT, EINVAL, ENODEV, ENOMEM, EOPNOTSUPP};
use kdrm_core::{
    drm_file_types::DrmFile, drm_ioctl_upstream::DRIVER_SYNCOBJ,
    drm_syncobj_upstream::{create_syncobj_handle, destroy_syncobj_handle},
};
use linux_drm_uapi::{
    uapi_drm_consts::{DRM_IOCTL_SYNCOBJ_CREATE, DRM_SYNCOBJ_CREATE_SIGNALED},
    uapi_drm_types::{DrmSyncobjCreate, DrmSyncobjDestroy},
};

const IOC_WRITE: u32 = 1 << 30;
const IOC_READ: u32 = 1 << 31;

/// Execute a DRM_IOWR syncobj create or destroy request, including its variable-size envelope.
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
    let kernel_size = if create {
        size_of::<DrmSyncobjCreate>()
    } else {
        size_of::<DrmSyncobjDestroy>()
    };
    let user_size = ((cmd >> 16) & 0x3fff) as usize;
    let in_size = if cmd & IOC_WRITE != 0 { user_size } else { 0 };
    let out_size = if cmd & IOC_READ != 0 { user_size } else { 0 };
    let size = kernel_size.max(in_size).max(out_size);

    // Short requests are zero-extended. Oversized in/out requests must echo
    // the tail as copied in, even though only the first two words are used.
    let mut stack = [0; 128];
    let mut heap = Vec::new();
    let payload = if size <= stack.len() {
        &mut stack[..size]
    } else {
        if heap.try_reserve_exact(size).is_err() {
            return -ENOMEM;
        }
        heap.resize(size, 0);
        &mut heap[..]
    };
    if in_size != 0 && !read(&mut payload[..in_size]) {
        return -EFAULT;
    }

    // Both requests are DRM_RENDER_ALLOW with no auth or master requirement.
    let result = if unplugged.load(Ordering::Acquire) {
        -ENODEV
    // SAFETY: The retained device's feature mask is fixed after registration.
    } else if unsafe { (*dev).driver_features } & DRIVER_SYNCOBJ == 0 {
        -EOPNOTSUPP
    } else {
        let [handle, flags_or_pad]: [u32; 2] =
            bytemuck::pod_read_unaligned(&payload[..kernel_size]);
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
    };

    // Linux attempts copyout even when the handler fails; a copyout fault
    // takes precedence over the handler result and does not undo publication or removal.
    if out_size != 0 && !write(&payload[..out_size]) {
        -EFAULT
    } else {
        result
    }
}
