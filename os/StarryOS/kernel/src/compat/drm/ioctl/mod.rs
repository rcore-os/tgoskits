//! Starry DRM ioctl dispatch for an open file session.

mod capabilities;
mod envelope;
mod syncobj;
mod table;

use core::sync::atomic::Ordering;

use drm_kapi::config::{EFAULT, EINVAL, ENODEV, ENOTTY};
use kdrm_core::{
    drm_file_types::ClientName,
    drm_ioctl_upstream::drm_ioctl_permit,
    drm_lease_upstream::{PendingLease, prepare_lease},
};
use linux_drm_uapi::{
    uapi_drm_mode_types::DrmModeCreateLease,
    uapi_drm_types::{DrmClient, DrmSetClientName},
};

use self::table::Handler;
use super::{Client, errno_from_linux, user_memory};
use crate::{StarryResult, task::UserTaskRef};

/// Run an ioctl using the calling thread's actual process address space.
///
/// # Safety
/// `current` must be the executing task since legacy handlers also resolve
/// credentials and nested pointers through the calling thread.
pub(crate) unsafe fn ioctl(
    current: &UserTaskRef,
    open: &Client,
    cmd: u32,
    arg: usize,
    open_lessee: impl FnOnce(u32, PendingLease) -> StarryResult<i32>,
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
    let result = unsafe { dispatch(current, open, cmd, read, write, open_lessee) };
    if result < 0 {
        Err(errno_from_linux(result))
    } else {
        Ok(result as usize)
    }
}

/// # Safety
/// The supplied copy operations must use the current task's address space.
unsafe fn dispatch(
    current: &UserTaskRef,
    open: &Client,
    cmd: u32,
    read: impl FnOnce(&mut [u8]) -> bool,
    write: impl FnOnce(&[u8]) -> bool,
    open_lessee: impl FnOnce(u32, PendingLease) -> StarryResult<i32>,
) -> i32 {
    let session = open.core.as_ptr();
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
    let Some(request) = table::lookup(cmd) else {
        return -EINVAL;
    };
    envelope::with_ioctl_payload(cmd, request.cmd, read, write, |payload| {
        if unplugged.load(Ordering::Acquire) {
            return -ENODEV;
        }
        // SAFETY: The file is live through the permission check.
        let error = unsafe { drm_ioctl_permit(request.flags, session) };
        if error != 0 {
            return error;
        }
        match request.handler {
            Handler::Version => super::device::VERSION
                .query(current, payload)
                .map_or_else(|err| -err.into_raw(), |()| 0),
            Handler::CreateLease => {
                // SAFETY: The envelope supplies aligned, initialized integer
                // fields. The ioctl retains the lessor and its device.
                let args = unsafe { &mut *payload.as_mut_ptr().cast::<DrmModeCreateLease>() };
                // SAFETY: Nested object IDs are copied from the current task.
                let lease = match unsafe { prepare_lease(dev, session, args) } {
                    Ok(lease) => lease,
                    Err(error) => return error,
                };
                let id = lease.id();
                match open_lessee(args.flags, lease) {
                    Ok(fd) => {
                        args.fd = fd as u32;
                        args.lessee_id = id;
                        0
                    }
                    Err(error) => -error.linux_errno().into_raw(),
                }
            }
            Handler::Client => {
                // SAFETY: The canonical payload is aligned and initialized for
                // DrmClient (integer fields only). Borrow only the live atomic
                // authentication flag from the shared file.
                let (client, authenticated) = unsafe {
                    (
                        &mut *payload.as_mut_ptr().cast::<DrmClient>(),
                        &(*session).authenticated,
                    )
                };
                if client.idx != 0 {
                    return -EINVAL;
                }
                client.auth = i32::from(authenticated.load(Ordering::Relaxed));
                client.pid = u64::from(current.as_thread().user_tid().get());
                client.uid = 65_534; // Linux GET_CLIENT reports overflowuid.
                client.magic = 0;
                client.iocs = 0;
                0
            }
            Handler::Capabilities => {
                capabilities::handle(open, request.cmd, payload).map_or_else(|error| error, |()| 0)
            }
            Handler::SetClientName => {
                let [len, address]: [u64; 2] =
                    bytemuck::pod_read_unaligned(&payload[..size_of::<DrmSetClientName>()]);
                let mut bytes = [0; ClientName::CAPACITY];
                let Some(bytes) = bytes.get_mut(..len as usize) else {
                    return -EINVAL;
                };
                if !bytes.is_empty()
                    && !current
                        .as_thread()
                        .proc_data
                        .pin_aspace()
                        .is_ok_and(|mm| user_memory::read(&mm, address as usize, bytes))
                {
                    return -EFAULT;
                }
                // SAFETY: The ioctl retains the session. The user copy and
                // all possible faults precede publication under the name lock.
                let name = unsafe { &(*session).client_name };
                if name.replace(bytes) { 0 } else { -EINVAL }
            }
            Handler::Stats => {
                payload[..size_of::<linux_drm_uapi::uapi_drm_types::DrmStats>()].fill(0);
                0
            }
            Handler::Noop => 0,
            Handler::Invalid => -EINVAL,
            Handler::Syncobj => syncobj::handle(current, open, request.cmd, payload)
                .map_or_else(|error| error, |()| 0),
            Handler::VirtGpu => {
                super::backend::virtgpu::handle(current, open, request.cmd, payload)
                    .map_or_else(|error| error, |()| 0)
            }
            // SAFETY: The descriptor supplies the canonical size and callback.
            // The envelope provides aligned, initialized bytes for that size.
            Handler::Registered(func) => unsafe { func(dev, payload.as_mut_ptr().cast(), session) },
        }
    })
}

/// The envelope can contain a larger userspace record. Only borrow the
/// canonical prefix, leaving any extension unchanged on copyout.
pub(super) fn record<T: bytemuck::Pod>(payload: &mut [u8]) -> Result<&mut T, i32> {
    let prefix = payload.get_mut(..size_of::<T>()).ok_or(-EINVAL)?;
    bytemuck::try_from_bytes_mut(prefix).map_err(|_| -EINVAL)
}
