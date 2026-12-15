//! Linux DRM compatibility for Starry file sessions.

mod backend;
mod device;
mod ioctl;
mod mapping;
pub(crate) mod runtime;
pub(crate) mod user_memory;
mod version;

pub(crate) use device::{DeviceOwner, device, init_device, prime_dma_segments};
use drm_kapi::config::ERESTARTSYS;
pub(crate) use ioctl::ioctl;
pub(crate) use mapping::{mmap, mmap_gem_object};
pub(crate) use version::DriverVersion;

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
