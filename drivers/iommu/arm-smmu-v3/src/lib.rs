#![no_std]
//! ARM SMMUv3 controller core for coherent, 4 KiB-granule stage-1 translation.
//!
//! The crate manages command and event queues plus stream-table and page-table
//! memory supplied through [`PhysicalMemory`].

extern crate alloc;

mod hardware;
mod memory;

pub use hardware::{Smmu, SmmuFault};
pub use memory::{PhysicalMemory, PhysicalRegion};
