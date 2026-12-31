//! Linux DRM compatibility for Starry file sessions.

mod backend;
mod device;
mod ioctl;
mod mapping;
#[cfg(feature = "panthor")]
pub(crate) mod panthor;
pub(crate) mod runtime;
mod syncobj;
pub(crate) mod user_memory;
mod version;

pub(crate) use device::{DeviceOwner, device, init_device};
pub(crate) use ioctl::ioctl;
pub(crate) use mapping::{mmap, mmap_gem_object};
pub(crate) use version::DriverVersion;

use crate::{
    Errno, StarryError,
    compat::drm::{runtime::config::ERESTARTSYS, session::file::OpenFile},
};

const DRIVER_SYNCOBJ: u32 = 1 << 5;
const DRIVER_SYNCOBJ_TIMELINE: u32 = 1 << 6;

/// One VFS open description owns its handles until final close. Release
/// references that can deliver callbacks before closing the device client.
pub(crate) struct Client {
    #[cfg(feature = "panthor")]
    panthor: panthor::Session,
    syncobjs: syncobj::SyncobjHandles,
    pub(crate) core: OpenFile,
}

impl Client {
    pub(crate) fn open(index: u32) -> Result<Self, i32> {
        Ok(Self {
            #[cfg(feature = "panthor")]
            panthor: panthor::Session::new(),
            syncobjs: Default::default(),
            core: OpenFile::open(index)?,
        })
    }
}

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
pub(crate) mod buffer;
pub(crate) mod display;
pub(crate) mod session;
pub(crate) mod sync;
#[cfg(all(test, not(axtest)))]
mod test_file_ops;
#[cfg(all(test, not(axtest)))]
mod test_support;
