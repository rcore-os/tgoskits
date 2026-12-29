//! Linux-compatible process and thread signal-management primitives.
//!
//! This module groups signal actions, pending-signal bookkeeping, and
//! architecture-specific signal-frame encoding behind a Starry-facing API.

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
