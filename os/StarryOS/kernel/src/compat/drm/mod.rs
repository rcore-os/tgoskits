//! Linux DRM compatibility for Starry file sessions.

mod backend;
mod device;
mod ioctl;
mod mapping;
pub(crate) mod runtime;
pub(crate) mod user_memory;

pub(crate) use device::{DeviceOwner, device, prime_dma_address};
use drm_kapi::config::ERESTARTSYS;
pub(crate) use ioctl::ioctl;
pub(crate) use mapping::{mmap, mmap_gem_object};

use crate::{Errno, StarryError};

pub(crate) fn errno_from_linux(result: i32) -> StarryError {
    let errno = result.saturating_neg();
    if errno == ERESTARTSYS {
        // Starry's signal-return path turns the internal code into EINTR or
        // restarts the call according to the installed handler's SA_RESTART.
        StarryError::Interrupted
    } else {
        StarryError::from(Errno::new(errno))
    }
}

/// Initialize the shared DRM services and register the RDIF-backed device.
///
/// Call this after `ax_graphics::init_gpu()` and before publishing the Starry DRM
/// nodes. A machine without a registered VirtIO GPU remains usable and does
/// not publish a DRM device.
pub(crate) fn init_device() -> Result<(), i32> {
    // Do not initialize the DRM runtime service layer when no RDIF device can
    // publish a DRM node. ArceOS GPU discovery precedes Starry startup.
    if !ax_graphics::has_gpu()
        || !ax_graphics::has_display_controller()
        || ax_graphics::identity().is_none_or(|identity| identity.driver_name != "virtio_gpu")
    {
        return Ok(());
    }
    runtime::init()?;
    device::init()
}
