//! Lifecycle states published by the VM control owner.

/// VM lifecycle states and stop-reason definitions.
pub mod status;

pub use status::{RunRetirement, StopReason, VmStatus};
