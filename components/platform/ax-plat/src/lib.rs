//! Hardware contracts consumed by TGOSKits kernels and implemented by platforms.

#![no_std]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]

extern crate alloc;
#[cfg(all(feature = "host-test", not(target_os = "none")))]
extern crate self as ax_plat;
#[cfg(all(feature = "host-test", not(target_os = "none")))]
extern crate std;
#[cfg(all(feature = "host-test", not(target_os = "none")))]
mod host;

pub mod arch;
pub mod boot;
pub mod console;
pub mod cpu;
pub mod init;
pub mod irq;
pub mod mem;
pub mod platform;
pub mod power;
pub mod time;

mod assembly;

pub use assembly::{ExportedPlatform, Platform};
pub use ax_plat_macros::export;
pub use trait_ffi::{
    def_extern_trait, impl_extern_trait, impl_extern_trait as impl_plat_interface,
};

#[doc(hidden)]
pub mod __private {
    pub use ax_plat_macros::{primary_cpu, secondary_cpu};
}
