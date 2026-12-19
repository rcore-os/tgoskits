//! Shared bootloader validation and control-plane primitives for TGOSKits.
//!
//! The crate contains platform-neutral HTTP boot job, ELF/EFI image, OTA state,
//! and target-contract logic shared by the loader frontends. Host-only ELF
//! inspection and flat-image helpers are available on Unix and Windows.

#![cfg_attr(not(any(windows, unix)), no_std)]

extern crate alloc;

#[cfg(any(windows, unix))]
pub mod elf_image;

pub mod boot_job;
pub mod efi_image;
pub mod elf;
#[cfg(any(test, all(target_arch = "riscv64", target_os = "uefi")))]
pub mod fdt_image;
pub mod http_control;
pub mod integrity;
pub mod ota;
pub mod serial_path;
pub mod smbios;
pub mod target;

#[cfg(any(windows, unix))]
pub use elf_image::{
    ElfImageReport, SegmentInfo, hex, inspect_elf, parse_hex_u64, validate_manifest_address,
    write_flat_binary_from_elf,
};
