//! Lifecycle states published by the VM control owner.

pub mod status;

pub use status::{RunRetirement, StopReason, VmStatus};
