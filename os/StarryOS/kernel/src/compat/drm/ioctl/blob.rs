//! Property blob records and user copies for the calling process.

use drm_kapi::config::{EFAULT, EINVAL, EOPNOTSUPP};
use kdrm_core::drm_mode_object_upstream::DRIVER_MODESET;
use linux_drm_uapi::{
    uapi_drm_consts::{
        DRM_IOCTL_MODE_CREATEPROPBLOB, DRM_IOCTL_MODE_DESTROYPROPBLOB, DRM_IOCTL_MODE_GETPROPBLOB,
    },
    uapi_drm_mode_types::{DrmModeCreateBlob, DrmModeDestroyBlob, DrmModeGetBlob},
};

use super::{Client, record, user_memory};
use crate::task::UserTaskRef;

pub(super) fn handle(
    current: &UserTaskRef,
    open: &Client,
    cmd: u32,
    payload: &mut [u8],
) -> Result<(), i32> {
    if open.core.driver_features() & DRIVER_MODESET == 0 {
        return Err(-EOPNOTSUPP);
    }
    let pin = || {
        current
            .as_thread()
            .proc_data
            .pin_aspace()
            .map_err(|_| -EFAULT)
    };
    match cmd {
        DRM_IOCTL_MODE_CREATEPROPBLOB => {
            let args = record::<DrmModeCreateBlob>(payload)?;
            args.blob_id = open.core.create_blob(args.length as usize, |bytes| {
                user_memory::read(&pin()?, args.data as usize, bytes)
                    .then_some(())
                    .ok_or(-EFAULT)
            })?;
            Ok(())
        }
        DRM_IOCTL_MODE_GETPROPBLOB => {
            let args = record::<DrmModeGetBlob>(payload)?;
            open.core.read_blob(args.blob_id, |bytes| {
                // The Linux ABI only copies when the supplied length is exact.
                if args.length as usize == bytes.len()
                    && !user_memory::write(&pin()?, args.data as usize, bytes)
                {
                    return Err(-EFAULT);
                }
                args.length = bytes.len() as u32;
                Ok(())
            })?
        }
        DRM_IOCTL_MODE_DESTROYPROPBLOB => open
            .core
            .destroy_blob(record::<DrmModeDestroyBlob>(payload)?.blob_id),
        _ => Err(-EINVAL),
    }
}
