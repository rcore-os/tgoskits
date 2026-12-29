//! UEFI firmware access, payload protocols and handoff support for boot code.

#![no_std]

#[cfg(any(test, all(feature = "alloc", target_os = "uefi")))]
extern crate alloc;

mod boot_services;
pub mod console;
pub mod entry;
pub mod files;
mod memory_map;
pub mod payload;
/// PE/COFF image constants used by the EFI stub and image loaders.
pub mod pe;
#[cfg(any(test, all(feature = "alloc", target_os = "uefi")))]
pub mod publish;
#[cfg(target_arch = "riscv64")]
pub mod riscv64;
pub mod runtime;
pub mod tables;

pub use boot_services::{ExitBootServicesError, FirmwareBootContext, Protocol};
pub use memory_map::{MemoryMapBuffer, RawBootMemoryMap};
pub use runtime::FirmwareRuntimeContext;
pub use tables::FirmwareTables;
