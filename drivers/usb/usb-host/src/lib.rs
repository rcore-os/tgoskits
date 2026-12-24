//! USB host controller and device-management stack.
//!
//! The crate exposes controller construction, device probing and opening,
//! endpoint transfer handles, and backend-specific configuration types.

#![cfg_attr(not(feature = "umod"), no_std)]
extern crate alloc;
#[cfg(test)]
mod test_support;
#[macro_use]
extern crate log;
#[macro_use]
extern crate anyhow;

use core::ptr::NonNull;

pub use usb_if;

#[macro_use]
mod _macros;

pub(crate) mod backend;
/// High-level discovered devices, open device handles, and interface sessions.
pub mod device;
/// Host error aliases, wrappers, and xHCI completion-code conversion.
pub mod err;
mod host;

pub use host::*;

#[allow(unused_imports)]
#[cfg(kmod)]
pub use crate::backend::kmod::*;
pub use crate::backend::ty::{Event, ep::EndpointHandle};

define_int_type!(BusAddr, u64);

/// Non-null pointer to the beginning of a memory-mapped controller register window.
pub type Mmio = NonNull<u8>;
