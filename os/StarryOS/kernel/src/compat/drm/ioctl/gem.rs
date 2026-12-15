//! GEM and PRIME requests operate on the calling file's handle table.
use drm_kapi::config::EINVAL;
use kdrm_core::drm_file_upstream::OpenFile;
use linux_drm_uapi::{
    uapi_drm_consts::{
        DRM_IOCTL_GEM_CLOSE, DRM_IOCTL_GEM_FLINK, DRM_IOCTL_GEM_OPEN, DRM_IOCTL_PRIME_FD_TO_HANDLE,
        DRM_IOCTL_PRIME_HANDLE_TO_FD,
    },
    uapi_drm_types::{DrmGemClose, DrmGemFlink, DrmGemOpen, DrmPrimeHandle},
};

use super::record;

pub(super) fn handle(open: &OpenFile, cmd: u32, payload: &mut [u8]) -> Result<(), i32> {
    match cmd {
        DRM_IOCTL_GEM_CLOSE => open.close_handle(record::<DrmGemClose>(payload)?.handle)?,
        DRM_IOCTL_GEM_FLINK => {
            let args = record::<DrmGemFlink>(payload)?;
            args.name = open.flink(args.handle)?;
        }
        DRM_IOCTL_GEM_OPEN => {
            let args = record::<DrmGemOpen>(payload)?;
            (args.handle, args.size) = open.open_name(args.name)?;
        }
        DRM_IOCTL_PRIME_HANDLE_TO_FD => {
            let args = record::<DrmPrimeHandle>(payload)?;
            args.fd = open.export_prime(args.handle, args.flags)?;
        }
        DRM_IOCTL_PRIME_FD_TO_HANDLE => {
            let args = record::<DrmPrimeHandle>(payload)?;
            args.handle = open.import_prime(args.fd)?;
        }
        _ => return Err(-EINVAL),
    }
    Ok(())
}
