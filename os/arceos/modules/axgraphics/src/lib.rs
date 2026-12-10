//! OS-side graphics ownership. Device drivers do not depend on this crate.
#![no_std]

extern crate alloc;

mod fence;
mod registry;

pub use fence::{Fence, FenceFailure, FenceSignal, FenceWaitError};
pub use registry::{DeviceId, Registry};
