//! Starry DRM ioctl dispatch for an open file session.

mod envelope;
mod syncobj;

use core::sync::atomic::Ordering;

use drm_kapi::config::{EINVAL, ENODEV, ENOTTY};
use kdrm_core::{
    drm_file_types::DrmFile,
    drm_ioctl_types::{DRM_RENDER_ALLOW, DrmIoctlFn},
    drm_ioctl_upstream::{DRM_IOCTLS, drm_ioctl_permit},
};
use linux_drm_uapi::uapi_drm_consts::{DRM_IOCTL_SYNCOBJ_CREATE, DRM_IOCTL_SYNCOBJ_DESTROY};

use super::{backend::virtgpu, errno_from_linux, user_memory};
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
    // SAFETY: The caller retains the open file, minor and device.
    let result = unsafe { dispatch(session, cmd, read, write) };
    if result < 0 {
        Err(errno_from_linux(result))
    } else {
        Ok(result as usize)
    }
}

enum Handler {
    Syncobj,
    Registered(DrmIoctlFn),
}

/// # Safety
/// A non-null session, its minor and its device must remain live through
/// both user copies and the registered callback.
unsafe fn dispatch(
    session: *mut DrmFile,
    cmd: u32,
    read: impl FnOnce(&mut [u8]) -> bool,
    write: impl FnOnce(&[u8]) -> bool,
) -> i32 {
    if session.is_null() {
        return -EINVAL;
    }
    // SAFETY: The open session owns both backpointers for this dispatch.
    let dev = unsafe { (*(*session).minor).dev };
    // SAFETY: Only borrow the atomic, which may change during user copies.
    let unplugged = unsafe { &(*dev).unplugged };
    if unplugged.load(Ordering::Acquire) {
        return -ENODEV;
    }
    if (cmd >> 8) & 0xff != u32::from(b'd') {
        return -ENOTTY;
    }
    let key = cmd & 0xffff;
    let (canonical, flags, handler) = if let Some(request) =
        [DRM_IOCTL_SYNCOBJ_CREATE, DRM_IOCTL_SYNCOBJ_DESTROY]
            .into_iter()
            .find(|request| request & 0xffff == key)
    {
        (request, DRM_RENDER_ALLOW, Handler::Syncobj)
    } else {
        let Some(desc) = virtgpu::IOCTLS
            .iter()
            .chain(DRM_IOCTLS)
            .find(|desc| desc.cmd & 0xffff == key)
        else {
            return -EINVAL;
        };
        (desc.cmd, desc.flags, Handler::Registered(desc.func))
    };
    envelope::with_ioctl_payload(cmd, canonical, read, write, |payload| {
        if unplugged.load(Ordering::Acquire) {
            return -ENODEV;
        }
        // SAFETY: The file is live through the permission check.
        let error = unsafe { drm_ioctl_permit(flags, session) };
        if error != 0 {
            return error;
        }
        // SAFETY: The descriptor supplies both the canonical size and handler.
        // The envelope provides aligned, initialized bytes for that size.
        unsafe {
            match handler {
                Handler::Syncobj => syncobj::handle(session, canonical, payload),
                Handler::Registered(func) => func(dev, payload.as_mut_ptr().cast(), session),
            }
        }
    })
}
