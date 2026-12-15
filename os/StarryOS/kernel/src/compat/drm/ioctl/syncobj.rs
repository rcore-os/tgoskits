//! Sync object ABI for one open DRM session.

mod file;
use alloc::{sync::Arc, vec::Vec};

use drm_kapi::config::{EFAULT, EINVAL, ENOMEM, EOPNOTSUPP};
use kdrm_core::{
    drm_file_types::DrmFile,
    drm_ioctl_upstream::{DRIVER_SYNCOBJ, DRIVER_SYNCOBJ_TIMELINE},
    drm_syncobj_upstream::{
        DrmSyncobj, EventSignal, create_syncobj_handle, destroy_syncobj_handle, lookup_syncobj,
        set_binary_state, signal_points, wait_syncobjs,
    },
};
use linux_drm_uapi::{
    uapi_drm_consts::{
        DRM_IOCTL_SYNCOBJ_CREATE, DRM_IOCTL_SYNCOBJ_DESTROY, DRM_IOCTL_SYNCOBJ_EVENTFD,
        DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE, DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD, DRM_IOCTL_SYNCOBJ_QUERY,
        DRM_IOCTL_SYNCOBJ_RESET, DRM_IOCTL_SYNCOBJ_SIGNAL, DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL,
        DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT, DRM_IOCTL_SYNCOBJ_TRANSFER, DRM_IOCTL_SYNCOBJ_WAIT,
        DRM_SYNCOBJ_CREATE_SIGNALED, DRM_SYNCOBJ_QUERY_FLAGS_LAST_SUBMITTED,
        DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL, DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE,
        DRM_SYNCOBJ_WAIT_FLAGS_WAIT_DEADLINE, DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT,
    },
    uapi_drm_types::{
        DrmSyncobjArray, DrmSyncobjCreate, DrmSyncobjDestroy, DrmSyncobjEventfd,
        DrmSyncobjTimelineArray, DrmSyncobjTimelineWait, DrmSyncobjTransfer, DrmSyncobjWait,
    },
};

use super::user_memory;
use crate::{
    file::{event::EventFd, get_file_like},
    task::UserTaskRef,
};

const MAX_SYNCOBJ_COUNT: usize = 1 << 16;

impl EventSignal for EventFd {
    fn signal(&self) {
        self.signal_kernel_saturating(1);
    }
}

/// The ioctl retains the open file for the entire dispatch. No user memory
/// guard or handle-table lock is held across a fence wait.
struct Session<'a> {
    current: &'a UserTaskRef,
    file: *mut DrmFile,
}

impl Session<'_> {
    fn lookup(&self, handle: u32) -> Result<Arc<DrmSyncobj>, i32> {
        // SAFETY: dispatch retains the session until the reference is acquired.
        unsafe { lookup_syncobj(self.file, handle) }
    }

    fn array<T: bytemuck::Pod + Default>(&self, address: u64, count: u32) -> Result<Vec<T>, i32> {
        let count = count as usize;
        if count == 0 || count > MAX_SYNCOBJ_COUNT {
            return Err(-EINVAL);
        }
        let mut values = Vec::new();
        values.try_reserve_exact(count).map_err(|_| -ENOMEM)?;
        values.resize(count, T::default());
        // A null points array selects the binary point for every handle.
        if address != 0 {
            let mm = self
                .current
                .as_thread()
                .proc_data
                .pin_aspace()
                .map_err(|_| -EFAULT)?;
            if !user_memory::read(&mm, address as usize, bytemuck::cast_slice_mut(&mut values)) {
                return Err(-EFAULT);
            }
        }
        Ok(values)
    }

    fn objects(&self, address: u64, count: u32) -> Result<Vec<Arc<DrmSyncobj>>, i32> {
        if address == 0 {
            return Err(-EINVAL);
        }
        self.resolve(self.array::<u32>(address, count)?)
    }

    fn resolve(&self, handles: Vec<u32>) -> Result<Vec<Arc<DrmSyncobj>>, i32> {
        let mut objects = Vec::new();
        objects
            .try_reserve_exact(handles.len())
            .map_err(|_| -ENOMEM)?;
        for handle in handles {
            objects.push(self.lookup(handle)?);
        }
        Ok(objects)
    }

    fn wait(&self, args: Wait<'_>) -> Result<(), i32> {
        let mut allowed = DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL
            | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT
            | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_DEADLINE;
        if args.points.is_some() {
            allowed |= DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE;
        }
        if args.flags & !allowed != 0 || args.pad != 0 {
            return Err(-EINVAL);
        }
        if args.count == 0 {
            return Ok(());
        }
        let objects = self.objects(args.handles, args.count)?;
        let points = self.array(args.points.unwrap_or(0), args.count)?;
        *args.first = wait_syncobjs(&objects, &points, args.flags, args.timeout, args.deadline)?;
        Ok(())
    }

    fn query(&self, args: &DrmSyncobjTimelineArray) -> Result<(), i32> {
        if args.flags & !DRM_SYNCOBJ_QUERY_FLAGS_LAST_SUBMITTED != 0 {
            return Err(-EINVAL);
        }
        let objects = self.objects(args.handles, args.count_handles)?;
        if args.points == 0 {
            return Err(-EFAULT);
        }
        let mm = self
            .current
            .as_thread()
            .proc_data
            .pin_aspace()
            .map_err(|_| -EFAULT)?;
        for (index, object) in objects.iter().enumerate() {
            let point = object.query_point(args.flags != 0);
            let address = (args.points as usize)
                .checked_add(index * size_of::<u64>())
                .ok_or(-EFAULT)?;
            if !user_memory::write(&mm, address, &point.to_ne_bytes()) {
                return Err(-EFAULT);
            }
        }
        Ok(())
    }

    fn eventfd(&self, args: &DrmSyncobjEventfd) -> Result<(), i32> {
        if args.flags & !DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE != 0 || args.pad != 0 {
            return Err(-EINVAL);
        }
        let object = self.lookup(args.handle)?;
        let file = get_file_like(args.fd).map_err(|_| -crate::Errno::EBADF.into_raw())?;
        let target = file.downcast_arc::<EventFd>().map_err(|_| -EINVAL)?;
        object.register_eventfd(target, args.point, args.flags != 0)
    }
}

/// The envelope can contain a larger userspace record. Only borrow the
/// canonical prefix, leaving any extension unchanged on copyout.
fn record<T: bytemuck::Pod>(payload: &mut [u8]) -> Result<&mut T, i32> {
    let prefix = payload.get_mut(..size_of::<T>()).ok_or(-EINVAL)?;
    bytemuck::try_from_bytes_mut(prefix).map_err(|_| -EINVAL)
}

struct Wait<'a> {
    handles: u64,
    points: Option<u64>,
    count: u32,
    timeout: i64,
    deadline: u64,
    flags: u32,
    pad: u32,
    first: &'a mut u32,
}

/// # Safety
/// The caller keeps the session live and passes the canonical command and
/// its aligned, initialized, zero-extended payload after checking access.
pub(super) unsafe fn handle(
    current: &UserTaskRef,
    file: *mut DrmFile,
    cmd: u32,
    payload: &mut [u8],
) -> Result<(), i32> {
    // SAFETY: The open session retains the device and its immutable features.
    let features = unsafe { (*(*(*file).minor).dev).driver_features };
    let required = match cmd {
        DRM_IOCTL_SYNCOBJ_CREATE
        | DRM_IOCTL_SYNCOBJ_DESTROY
        | DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD
        | DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE
        | DRM_IOCTL_SYNCOBJ_WAIT
        | DRM_IOCTL_SYNCOBJ_RESET
        | DRM_IOCTL_SYNCOBJ_SIGNAL => DRIVER_SYNCOBJ,
        _ => DRIVER_SYNCOBJ_TIMELINE,
    };
    if features & required == 0 {
        return Err(-EOPNOTSUPP);
    }
    let session = Session { current, file };
    match cmd {
        DRM_IOCTL_SYNCOBJ_CREATE => {
            let args = record::<DrmSyncobjCreate>(payload)?;
            if args.flags & !DRM_SYNCOBJ_CREATE_SIGNALED != 0 {
                return Err(-EINVAL);
            }
            // SAFETY: dispatch retains the file through insertion.
            args.handle = unsafe { create_syncobj_handle(file, args.flags != 0)? };
            Ok(())
        }
        DRM_IOCTL_SYNCOBJ_DESTROY => {
            let args = record::<DrmSyncobjDestroy>(payload)?;
            if args.pad != 0 {
                return Err(-EINVAL);
            }
            // SAFETY: dispatch retains the file through removal.
            unsafe { destroy_syncobj_handle(file, args.handle) }
        }
        DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD => session.export(record(payload)?),
        DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE => session.import(record(payload)?),
        DRM_IOCTL_SYNCOBJ_EVENTFD => session.eventfd(record(payload)?),
        DRM_IOCTL_SYNCOBJ_QUERY => session.query(record(payload)?),
        DRM_IOCTL_SYNCOBJ_RESET | DRM_IOCTL_SYNCOBJ_SIGNAL => {
            let args = record::<DrmSyncobjArray>(payload)?;
            if args.pad != 0 {
                return Err(-EINVAL);
            }
            let objects = session.objects(args.handles, args.count_handles)?;
            set_binary_state(&objects, cmd == DRM_IOCTL_SYNCOBJ_SIGNAL)
        }
        DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL => {
            let args = record::<DrmSyncobjTimelineArray>(payload)?;
            if args.flags != 0 {
                return Err(-EINVAL);
            }
            if args.handles == 0 {
                return Err(-EINVAL);
            }
            // Linux copies both arrays before looking up any handle.
            let handles = session.array(args.handles, args.count_handles)?;
            let points = session.array(args.points, args.count_handles)?;
            signal_points(&session.resolve(handles)?, &points)
        }
        DRM_IOCTL_SYNCOBJ_TRANSFER => {
            let args = record::<DrmSyncobjTransfer>(payload)?;
            if args.pad != 0 || args.flags & !DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT != 0 {
                return Err(-EINVAL);
            }
            let dst = session.lookup(args.dst_handle)?;
            let src = session.lookup(args.src_handle)?;
            dst.transfer_from(&src, args.src_point, args.dst_point, args.flags != 0)
        }
        DRM_IOCTL_SYNCOBJ_WAIT => {
            let args = record::<DrmSyncobjWait>(payload)?;
            session.wait(Wait {
                handles: args.handles,
                points: None,
                count: args.count_handles,
                timeout: args.timeout_nsec,
                deadline: args.deadline_nsec,
                flags: args.flags,
                pad: args.pad,
                first: &mut args.first_signaled,
            })
        }
        DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT => {
            let args = record::<DrmSyncobjTimelineWait>(payload)?;
            session.wait(Wait {
                handles: args.handles,
                points: Some(args.points),
                count: args.count_handles,
                timeout: args.timeout_nsec,
                deadline: args.deadline_nsec,
                flags: args.flags,
                pad: args.pad,
                first: &mut args.first_signaled,
            })
        }
        _ => Err(-EINVAL),
    }
}
