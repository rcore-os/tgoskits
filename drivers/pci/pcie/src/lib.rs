#![no_std]
//! Portable PCIe configuration-space access and bus enumeration support.
//!
//! This crate wraps ECAM, Loongson, and controller-specific configuration
//! layouts while exposing endpoint capabilities and MSI-X table helpers.

extern crate alloc;

extern crate log;

mod bar_alloc;
mod chip;
pub mod err;
mod msix;
mod root;
mod types;

pub use bar_alloc::*;
pub use chip::{ConfigSpaceLayout, PcieGeneric};
pub use mmio_api::{MapError, Mmio, MmioAddr, MmioOp};
pub use msix::{MsiMessage, MsixError, MsixTableEntry, MsixTableInfo, MsixTableRegion};
pub use rdif_pcie::{Interface as Controller, PciMem32, PciMem64, PcieController};
pub use root::{
    EnumeratedEndpoint, PciFunction, PciIntxRoute, enumerate_by_controller,
    enumerate_by_controller_skipping, enumerate_by_controller_with_info,
    enumerate_observing_functions,
};
pub use types::*;
