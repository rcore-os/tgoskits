//! Shared `no_std` kernel utilities for typed IDs, memory descriptors, and cells.

#![no_std]

#[cfg(test)]
extern crate alloc;

/// Namespace for address-related kernel helper definitions.
pub mod address;
/// Typed newtype ID declarations, formatting, arithmetic, and alignment helpers.
pub mod id;
/// Physical memory descriptors, mapping policy, and page-table metadata.
pub mod memory;
mod staticcell;

pub use staticcell::StaticCell;
