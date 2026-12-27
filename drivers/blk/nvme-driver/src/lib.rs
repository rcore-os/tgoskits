#![no_std]
//! Polled NVMe controller and block-device driver core.
//!
//! The driver performs all queue and controller initialization through
//! register polling and uses the caller-provided DMA capability for queue
//! storage.

extern crate alloc;

mod block;
mod command;
pub mod err;
mod nvme;
mod queue;
mod registers;

use core::{alloc::Layout, ptr::NonNull};

pub use block::{NvmeBlockDriver, NvmeIntxSource};
pub use nvme::{Config, Namespace, Nvme};

/// Host and device descriptions of a contiguous DMA allocation.
#[derive(Clone, Copy)]
pub struct DMAMem {
    /// Non-null CPU-visible virtual address of the allocation.
    pub virt: NonNull<u8>,
    /// Device-visible physical or bus address of the allocation.
    pub phys: u64,
    /// Size and alignment of the allocation.
    pub layout: Layout,
}
