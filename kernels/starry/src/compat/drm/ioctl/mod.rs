//! Starry DRM ioctl dispatch for an open file session.

mod capabilities;
mod envelope;
mod gem;
mod lease;
mod property;
mod syncobj;
mod table;

use core::sync::atomic::Ordering;

use linux_drm_uapi::uapi_drm_types::{DrmClient, DrmSetClientName, DrmUnique};

use self::table::Handler;
use super::{Client, errno_from_linux, user_memory};
use crate::{
    StarryResult,
    compat::drm::{
        runtime::config::{EACCES, EFAULT, EINVAL, ENODEV, ENOTTY},
        session::{file_types::ClientName, lease::PendingLease},
    },
    task::UserTaskRef,
};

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
    #[cfg(feature = "panthor")]
    let panthor = super::device::is_panthor(&open.core);
    #[cfg(feature = "panthor")]
    let lookup = if panthor && (0x40..0xa0).contains(&(cmd as u8)) {
        table::panthor(cmd)
    } else {
        table::lookup(cmd)
    };
    #[cfg(not(feature = "panthor"))]
    let lookup = table::lookup(cmd);
    let Some(request) = lookup else {
        return -EINVAL;
    };
    envelope::with_ioctl_payload(cmd, request.cmd, read, write, |payload| {
        if unplugged.load(Ordering::Acquire) {
            return -ENODEV;
        }
        if !request.permits(current, open) {
            return -EACCES;
        }
        let render = open.core.driver_features() & super::display::mode_object::DRIVER_RENDER != 0;
        let version = if render {
            super::device::VERSION
        } else {
            super::device::SOFTWARE_VERSION
        };
        #[cfg(feature = "panthor")]
        let version = if panthor {
            super::panthor::VERSION
        } else {
            version
        };
        match request.handler {
            #[cfg(feature = "panthor")]
            Handler::Panthor => super::panthor::handle(current, open, request.cmd, payload)
                .map_or_else(|error| error, |()| 0),
            Handler::Version => version
                .query(current, payload)
                .map_or_else(|err| -err.into_raw(), |()| 0),
            Handler::Master => {
                master(current, open, request.cmd, payload).map_or_else(|error| error, |()| 0)
            }
            Handler::Unique => {
                // Starry exposes no bus ID for this virtual display. An empty
                // ID is a length-only reply and never touches the user pointer.
                let Ok(args) = record::<DrmUnique>(payload) else {
                    return -EINVAL;
                };
                args.unique_len = 0;
                0
            }
            Handler::SetVersion => {
                let Ok(args) = record(payload) else {
                    return -EINVAL;
                };
                version
                    .negotiate(args)
                    .map_or_else(|err| -err.into_raw(), |()| 0)
            }
            Handler::Property => property::handle(current, open, request.cmd, payload)
                .map_or_else(|error| error, |()| 0),
            Handler::Lease => lease::handle(current, open, request.cmd, payload, open_lessee)
                .map_or_else(|error| error, |()| 0),
            Handler::Client => {
                let Ok(client) = record::<DrmClient>(payload) else {
                    return -EINVAL;
                };
                // SAFETY: The open file retains the authentication flag.
                let authenticated = unsafe { &(*session).authenticated };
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
                let Ok(args) = record::<DrmSetClientName>(payload) else {
                    return -EINVAL;
                };
                let (len, address) = (args.name_len, args.name);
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
            Handler::Gem => {
                gem::handle(&open.core, request.cmd, payload).map_or_else(|error| error, |()| 0)
            }
            Handler::VirtGpu if !render => -ENOTTY,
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

fn master(current: &UserTaskRef, open: &Client, cmd: u32, payload: &mut [u8]) -> Result<(), i32> {
    use linux_drm_uapi::{
        uapi_drm_consts::{
            DRM_IOCTL_AUTH_MAGIC, DRM_IOCTL_DROP_MASTER, DRM_IOCTL_GET_MAGIC, DRM_IOCTL_SET_MASTER,
        },
        uapi_drm_types::DrmAuth,
    };
    let admin = || {
        current
            .as_thread()
            .cred()
            .has_cap(linux_raw_sys::general::CAP_SYS_ADMIN)
    };
    match cmd {
        DRM_IOCTL_GET_MAGIC => {
            let args = record::<DrmAuth>(payload)?;
            args.magic = 0;
            args.magic = open.core.magic()?;
            Ok(())
        }
        DRM_IOCTL_AUTH_MAGIC => open.core.authenticate(record::<DrmAuth>(payload)?.magic),
        DRM_IOCTL_SET_MASTER => open.core.set_master(admin()),
        DRM_IOCTL_DROP_MASTER => open.core.drop_master(admin()),
        _ => Err(-EINVAL),
    }
}
