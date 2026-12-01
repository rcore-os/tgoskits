//! User address space management and user-space memory access.

mod access;
mod aspace;
mod io;
mod layout;
mod loader;
mod shared_mapping;
mod stats;
mod vm_stat;

pub use self::{access::*, aspace::*, io::*, layout::*, loader::*, stats::*, vm_stat::*};

#[cfg(feature = "uaccess-lock-regression")]
mod uaccess_lock_regression;
pub(crate) use shared_mapping::OffsetMode;
pub use shared_mapping::SharedMapping;
#[cfg(all(test, not(axtest)))]
pub(crate) use shared_mapping::device_map_len;
#[cfg(all(test, not(axtest), feature = "rknpu"))]
pub(crate) use shared_mapping::page_capped_device_map_len;
#[cfg(feature = "uaccess-lock-regression")]
pub(crate) use uaccess_lock_regression::*;
