#![no_std]
//! Rockchip IOMMU v2 controller core for 4 KiB two-level translation.
//!
//! The crate manages Rockchip v2 register banks, 32-bit IOVA to 40-bit physical
//! page tables, explicit non-coherent table cache synchronization, bounded
//! hardware polling, and task-context fault snapshots. Memory allocation, cache
//! maintenance, and OS locking are supplied by the caller.

extern crate alloc;

mod hardware;
mod memory;

pub use hardware::{
    BankStatus, IOVA_WINDOW, MapPagesOutcome, PAGE_SIZE, PageTableCandidate, RockchipIommu,
    allocate_page_table, verify_banks_bypassed,
};
pub use memory::{PhysicalMemory, PhysicalRegion};
