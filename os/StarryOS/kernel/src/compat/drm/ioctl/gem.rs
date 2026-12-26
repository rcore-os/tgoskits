//! GEM and PRIME requests operate on the calling file's handle table.
use linux_drm_uapi::{
    uapi_drm_consts::{
        DRM_IOCTL_GEM_CLOSE, DRM_IOCTL_GEM_FLINK, DRM_IOCTL_GEM_OPEN, DRM_IOCTL_MODE_CREATE_DUMB,
        DRM_IOCTL_MODE_DESTROY_DUMB, DRM_IOCTL_MODE_MAP_DUMB, DRM_IOCTL_PRIME_FD_TO_HANDLE,
        DRM_IOCTL_PRIME_HANDLE_TO_FD,
    },
    uapi_drm_mode_types::{DrmModeCreateDumb, DrmModeDestroyDumb, DrmModeMapDumb},
    uapi_drm_types::{DrmGemClose, DrmGemFlink, DrmGemOpen, DrmPrimeHandle},
};

use super::{super::backend::gem, record};
use crate::compat::drm::{runtime::config::EINVAL, session::file::OpenFile};

pub(super) fn handle(open: &OpenFile, cmd: u32, payload: &mut [u8]) -> Result<(), i32> {
    match cmd {
        DRM_IOCTL_MODE_CREATE_DUMB => {
            gem::dumb_create(open, record::<DrmModeCreateDumb>(payload)?)?
        }
        DRM_IOCTL_MODE_MAP_DUMB => {
            let args = record::<DrmModeMapDumb>(payload)?;
            args.offset = 0;
            args.offset = gem::map_offset(open, args.handle, -EINVAL)?;
        }
        DRM_IOCTL_MODE_DESTROY_DUMB => {
            open.close_handle(record::<DrmModeDestroyDumb>(payload)?.handle)?
        }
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
