//! Linux-compatible process and thread signal-management primitives.
//!
//! The crate groups signal actions, pending-signal bookkeeping, and
//! architecture-specific signal-frame encoding behind a StarryOS-facing API.

#![no_std]
#![feature(allocator_ext)]

#[macro_use]
extern crate log;
extern crate alloc;
#[cfg(all(test, not(target_os = "none")))]
extern crate ax_runtime as _;

#[cfg(all(feature = "native-abi", target_arch = "x86_64"))]
pub use ax_cpu::registers::UserXstate;
#[cfg(feature = "native-abi")]
pub use ax_cpu::user::UserContext;
pub use starry_vm::{VmError, VmIo, VmResult};

#[cfg(test)]
mod allocation_audit;

/// Process- and thread-level signal-management interfaces.
pub mod api;
/// Architecture-specific signal-frame and floating-point state support.
#[cfg(feature = "native-abi")]
pub mod arch;

mod frame;
pub use frame::{RestoredSignalFrame, SignalFrameBackend, SignalHandlerFrame};

mod error;
pub use error::{SignalError, SignalResult};

mod action;
pub use action::*;

mod pending;
pub use pending::*;

mod types;
pub use types::*;
