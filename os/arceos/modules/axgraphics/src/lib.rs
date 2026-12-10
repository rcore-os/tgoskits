//! OS-side graphics ownership. Device drivers do not depend on this crate.
#![no_std]

extern crate alloc;

mod registry;

pub use registry::{DeviceId, Registry};
