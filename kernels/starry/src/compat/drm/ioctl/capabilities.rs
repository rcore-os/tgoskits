//! Device queries and per-open KMS negotiation.

use linux_drm_uapi::{
    uapi_drm_consts::*,
    uapi_drm_types::{DrmGetCap, DrmSetClientCap},
};

use super::{
    super::{DRIVER_SYNCOBJ, DRIVER_SYNCOBJ_TIMELINE},
    Client, record,
};
use crate::compat::drm::{
    display::{
        crtc::supports_flip_target,
        mode_object::{DRIVER_ATOMIC, DRIVER_CURSOR_HOTSPOT, DRIVER_MODESET},
    },
    runtime::config::{EINVAL, EOPNOTSUPP},
    session::file_types::ClientCapability,
};

pub(super) fn handle(open: &Client, cmd: u32, payload: &mut [u8]) -> Result<(), i32> {
    match cmd {
        DRM_IOCTL_GET_CAP => {
            let request = record::<DrmGetCap>(payload)?;
            // Linux clears the output even if the capability is unknown.
            request.value = 0;
            request.value = query(
                open,
                u32::try_from(request.capability).map_err(|_| -EINVAL)?,
            )?;
            Ok(())
        }
        DRM_IOCTL_SET_CLIENT_CAP => set(open, record(payload)?),
        _ => Err(-EINVAL),
    }
}

fn query(open: &Client, cap: u32) -> Result<u64, i32> {
    let features = open.core.driver_features();
    match cap {
        DRM_CAP_TIMESTAMP_MONOTONIC => return Ok(1),
        #[cfg(feature = "panthor")]
        DRM_CAP_PRIME if super::super::device::is_panthor(&open.core) => {
            return Ok(u64::from(DRM_PRIME_CAP_EXPORT));
        }
        DRM_CAP_PRIME
            if features & crate::compat::drm::display::mode_object::DRIVER_RENDER == 0 =>
        {
            return Ok(0);
        }
        DRM_CAP_PRIME => return Ok(u64::from(DRM_PRIME_CAP_IMPORT | DRM_PRIME_CAP_EXPORT)),
        DRM_CAP_SYNCOBJ => return Ok(u64::from(features & DRIVER_SYNCOBJ != 0)),
        DRM_CAP_SYNCOBJ_TIMELINE => return Ok(u64::from(features & DRIVER_SYNCOBJ_TIMELINE != 0)),
        _ if features & DRIVER_MODESET == 0 => return Err(-EOPNOTSUPP),
        _ => {}
    }
    // SAFETY: The open file pins the minor and device. Starry completes
    // registration of CRTCs, driver callbacks and mode limits before open
    // and keeps them fixed until the last client releases the device.
    unsafe {
        let dev = (*(*open.core.as_ptr()).minor).dev;
        let mode = &raw const (*dev).mode_config;
        Ok(match cap {
            DRM_CAP_DUMB_PREFERRED_DEPTH => (*mode).preferred_depth as u64,
            DRM_CAP_DUMB_PREFER_SHADOW => (*mode).prefer_shadow as u64,
            DRM_CAP_ASYNC_PAGE_FLIP => u64::from((*mode).async_page_flip),
            DRM_CAP_ATOMIC_ASYNC_PAGE_FLIP => {
                u64::from((*mode).async_page_flip && features & DRIVER_ATOMIC != 0)
            }
            DRM_CAP_PAGE_FLIP_TARGET => u64::from(supports_flip_target(dev)),
            // The Starry modesetting adapter always implements CREATE_DUMB.
            DRM_CAP_DUMB_BUFFER | DRM_CAP_VBLANK_HIGH_CRTC | DRM_CAP_CRTC_IN_VBLANK_EVENT => 1,
            DRM_CAP_CURSOR_WIDTH | DRM_CAP_CURSOR_HEIGHT => {
                let size = if cap == DRM_CAP_CURSOR_WIDTH {
                    (*mode).cursor_width
                } else {
                    (*mode).cursor_height
                };
                if size == 0 { 64 } else { u64::from(size) }
            }
            DRM_CAP_ADDFB2_MODIFIERS => u64::from(!(*mode).fb_modifiers_not_supported),
            _ => return Err(-EINVAL),
        })
    }
}

fn set(open: &Client, request: &DrmSetClientCap) -> Result<(), i32> {
    let features = open.core.driver_features();
    if features & DRIVER_MODESET == 0 {
        return Err(-EOPNOTSUPP);
    }
    let capability = match u32::try_from(request.capability).map_err(|_| -EINVAL)? {
        DRM_CLIENT_CAP_STEREO_3D => ClientCapability::Stereo,
        DRM_CLIENT_CAP_UNIVERSAL_PLANES => ClientCapability::UniversalPlanes,
        DRM_CLIENT_CAP_ATOMIC if features & DRIVER_ATOMIC == 0 => return Err(-EOPNOTSUPP),
        DRM_CLIENT_CAP_ATOMIC => ClientCapability::Atomic,
        DRM_CLIENT_CAP_ASPECT_RATIO => ClientCapability::AspectRatio,
        DRM_CLIENT_CAP_WRITEBACK_CONNECTORS => ClientCapability::Writeback,
        DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT if features & DRIVER_CURSOR_HOTSPOT == 0 => {
            return Err(-EOPNOTSUPP);
        }
        DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT => ClientCapability::CursorHotspot,
        _ => return Err(-EINVAL),
    };
    let max = if matches!(capability, ClientCapability::Atomic) {
        2
    } else {
        1
    };
    if request.value > max {
        return Err(-EINVAL);
    }
    // SAFETY: Only the atomically updated fields are borrowed from the retained file.
    let caps = unsafe { &(*open.core.as_ptr()).capabilities };
    caps.set(capability, request.value != 0)
}
