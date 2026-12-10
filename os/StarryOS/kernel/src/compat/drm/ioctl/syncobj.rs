//! Native syncobj ioctls sharing the session's existing handle table.

use alloc::vec::Vec;
use core::{ptr, sync::atomic::Ordering};

use drm_kapi::{
    config::{EFAULT, EINVAL, ENODEV, ENOMEM, EOPNOTSUPP},
    xarray::xa_erase,
};
use kdrm_core::{
    drm_file_types::DrmFile, drm_ioctl_upstream::DRIVER_SYNCOBJ,
    drm_syncobj_upstream::drm_syncobj_put,
};
use linux_drm_uapi::uapi_drm_types::DrmSyncobjDestroy;

const DESTROY_SIZE: usize = size_of::<DrmSyncobjDestroy>();
const IOC_WRITE: u32 = 1 << 30;
const IOC_READ: u32 = 1 << 31;

/// Execute the DRM_IOWR destroy request, including its variable-size envelope.
///
/// # Safety
/// A non-null `session` must be a live open DRM session with live minor and
/// device backpointers. `cmd` must have the type and number of SYNCOBJ_DESTROY.
pub(super) unsafe fn dispatch_destroy(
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

    let user_size = ((cmd >> 16) & 0x3fff) as usize;
    let in_size = if cmd & IOC_WRITE != 0 { user_size } else { 0 };
    let out_size = if cmd & IOC_READ != 0 { user_size } else { 0 };
    let size = DESTROY_SIZE.max(in_size).max(out_size);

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

    // SYNCOBJ_DESTROY is DRM_RENDER_ALLOW with no auth or master requirement.
    let result = if unplugged.load(Ordering::Acquire) {
        -ENODEV
    // SAFETY: The retained device's feature mask is fixed after registration.
    } else if unsafe { (*dev).driver_features } & DRIVER_SYNCOBJ == 0 {
        -EOPNOTSUPP
    } else {
        let [handle, pad]: [u32; 2] = bytemuck::pod_read_unaligned(&payload[..DESTROY_SIZE]);
        // SAFETY: The live session has an initialized syncobj XArray.
        unsafe { destroy_handle(session, DrmSyncobjDestroy { handle, pad }) }
    };

    // Linux attempts copyout even when the handler fails; a copyout fault
    // takes precedence over the handler result and does not undo destruction.
    if out_size != 0 && !write(&payload[..out_size]) {
        -EFAULT
    } else {
        result
    }
}

/// # Safety
/// `session` must be live and have an initialized syncobj XArray.
unsafe fn destroy_handle(session: *mut DrmFile, request: DrmSyncobjDestroy) -> i32 {
    if request.pad != 0 {
        return -EINVAL;
    }

    // SAFETY: xa_erase takes the live XArray's lock and transfers the table's
    // owned reference, if present.
    let object = unsafe {
        xa_erase(
            ptr::addr_of_mut!((*session).syncobj_xa),
            request.handle.into(),
        )
    };
    if object.is_null() {
        return -EINVAL;
    }
    // SAFETY: The erased entry holds one owned DrmSyncobj reference. Release
    // it after the table unlock; other handles, FDs and users keep their refs.
    unsafe { drm_syncobj_put(object.cast()) };
    0
}
