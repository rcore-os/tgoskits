//! Portable DMA ownership, allocation, and mapping primitives for device
//! drivers.
//!
//! The crate separates coherent descriptor memory, device-address-contiguous
//! owned buffers, and temporary streaming mappings so drivers can express CPU
//! and device ownership transfers without depending on an OS-specific DMA
//! implementation.

#![no_std]
#![doc = include_str!("../README.md")]

extern crate alloc;

mod access;
mod address;
mod array;
mod capability;
mod common;
mod constraints;
mod dbox;
mod def;
#[cfg(all(feature = "host-test", not(target_os = "none")))]
#[doc(hidden)]
pub mod host;
mod mapping;
mod op;
mod owned;
#[cfg(feature = "pool")]
mod pool;
mod shared;
mod streaming;
#[cfg(feature = "pool")]
pub mod sync;

pub use access::{
    DmaAccessError, DmaAccessId, DmaAccessPool, DmaAccessRecord, DmaAccessState, DmaAccessStats,
    PreparedBatch, PublishedBatch, RetireBatchError,
};
pub use address::*;
pub use array::*;
pub use capability::{CacheSupport, DeviceDma};
use constraints::{check_dma_align, dma_alignment, narrower_limit};
pub use dbox::*;
pub use def::*;
pub use mapping::{
    BackingQuarantine, CpuAccessModel, CpuMemoryType, DmaCpuAccess, DmaMapping, DmaMappingBacking,
    DmaMemoryAccess,
};
pub use op::{CacheOps, DmaAllocation, DmaBinding, DmaCache, DmaOp, DmaStreaming};
pub use owned::*;
#[cfg(feature = "pool")]
pub use pool::*;
pub use shared::{ByteRange, DmaPhysRun, SharedBinding, SharedBindingProof, SharedPages};
pub use streaming::*;
