//! Linux lease records and nested user arrays for a DRM session.

use alloc::vec::Vec;

use drm_kapi::config::{EFAULT, EINVAL, ENOMEM, EOPNOTSUPP};
use kdrm_core::{
    drm_lease_upstream::{LeaseQuery, PendingLease},
    drm_mode_object_upstream::DRIVER_MODESET,
};
use linux_drm_uapi::{
    uapi_drm_consts::{
        DRM_IOCTL_MODE_CREATE_LEASE, DRM_IOCTL_MODE_GET_LEASE, DRM_IOCTL_MODE_LIST_LESSEES,
        DRM_IOCTL_MODE_REVOKE_LEASE,
    },
    uapi_drm_mode_types::{
        DrmModeCreateLease, DrmModeGetLease, DrmModeListLessees, DrmModeRevokeLease,
    },
};
use linux_raw_sys::general::{O_CLOEXEC, O_NONBLOCK};

use super::{Client, record, user_memory};
use crate::{StarryResult, task::UserTaskRef};

pub(super) fn handle(
    current: &UserTaskRef,
    open: &Client,
    cmd: u32,
    payload: &mut [u8],
    open_lessee: impl FnOnce(u32, PendingLease) -> StarryResult<i32>,
) -> Result<(), i32> {
    let require_modeset = || {
        (open.core.driver_features() & DRIVER_MODESET != 0)
            .then_some(())
            .ok_or(-EOPNOTSUPP)
    };
    let (query, count, pad, address) = match cmd {
        DRM_IOCTL_MODE_CREATE_LEASE => {
            require_modeset()?;
            let args = record::<DrmModeCreateLease>(payload)?;
            if args.flags & !(O_CLOEXEC | O_NONBLOCK) != 0 {
                return Err(-EINVAL);
            }
            let lease = open.core.prepare_lease(|| read_ids(current, args))?;
            let id = lease.id();
            let fd =
                open_lessee(args.flags, lease).map_err(|error| -error.linux_errno().into_raw())?;
            args.fd = fd as u32;
            args.lessee_id = id;
            return Ok(());
        }
        DRM_IOCTL_MODE_REVOKE_LEASE => {
            require_modeset()?;
            return open
                .core
                .revoke_lease(record::<DrmModeRevokeLease>(payload)?.lessee_id);
        }
        DRM_IOCTL_MODE_LIST_LESSEES => {
            let args = record::<DrmModeListLessees>(payload)?;
            (
                LeaseQuery::Lessees,
                &mut args.count_lessees,
                args.pad,
                args.lessees_ptr,
            )
        }
        DRM_IOCTL_MODE_GET_LEASE => {
            let args = record::<DrmModeGetLease>(payload)?;
            (
                LeaseQuery::Objects,
                &mut args.count_objects,
                args.pad,
                args.objects_ptr,
            )
        }
        _ => return Err(-EINVAL),
    };
    if pad != 0 {
        return Err(-EINVAL);
    }
    require_modeset()?;
    let (total, ids) = open.core.lease_ids(query, *count)?;
    if !ids.is_empty() {
        let mm = current
            .as_thread()
            .proc_data
            .pin_aspace()
            .map_err(|_| -EFAULT)?;
        // Linux preserves completed IDs on a later fault, but publishes the
        // new count only after the whole requested prefix has been copied.
        let mut cursor = address as usize;
        for id in ids {
            let end = cursor.checked_add(size_of::<u32>()).ok_or(-EFAULT)?;
            if !user_memory::write(&mm, cursor, &id.to_ne_bytes()) {
                return Err(-EFAULT);
            }
            cursor = end;
        }
    }
    *count = total;
    Ok(())
}

fn read_ids(current: &UserTaskRef, args: &DrmModeCreateLease) -> Result<Vec<u32>, i32> {
    let count = args.object_count as usize;
    let mut ids = Vec::new();
    if count != 0 {
        ids.try_reserve_exact(count).map_err(|_| -ENOMEM)?;
        ids.resize(count, 0);
        let mm = current
            .as_thread()
            .proc_data
            .pin_aspace()
            .map_err(|_| -EFAULT)?;
        if !user_memory::read(
            &mm,
            args.object_ids as usize,
            bytemuck::cast_slice_mut(&mut ids),
        ) {
            return Err(-EFAULT);
        }
    }
    Ok(ids)
}
