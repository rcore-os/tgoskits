//! Intel E1000 Ethernet controller driver for RDIF-based kernels.
//!
//! The crate provides the [`e1000::E1000`] controller implementation and the
//! errors returned while mapping and initializing supported Intel devices.

#![no_std]

extern crate alloc;

/// E1000 controller initialization and RDIF queue support.
pub mod e1000;
/// Driver error types and result alias.
pub mod err;

/// E1000 controller type exposed at the crate root.
pub use e1000::E1000;
