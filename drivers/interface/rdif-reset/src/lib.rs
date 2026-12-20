//! Reset controller driver interface for asserting and releasing reset signals.

#![no_std]

extern crate alloc;

use rdif_base::def_driver;
pub use rdif_base::{DriverGeneric, custom_type};

custom_type!(
    #[doc = "Reset signal id"],
    ResetId, u64, "{:#x}");

impl ResetId {
    /// Creates a reset-signal identifier from its raw provider value.
    pub const fn new(value: u64) -> Self {
        Self(value)
    }
}

impl From<u32> for ResetId {
    fn from(value: u32) -> Self {
        Self(u64::from(value))
    }
}

impl From<usize> for ResetId {
    fn from(value: usize) -> Self {
        Self(value as u64)
    }
}

/// Errors reported by reset controllers.
#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetError {
    /// The requested reset ID is unknown to the controller.
    #[error("invalid reset id")]
    InvalidId,
    /// The controller does not implement the requested reset operation.
    #[error("unsupported reset operation")]
    Unsupported,
    /// The reset controller cannot accept the operation while busy.
    #[error("reset controller is busy")]
    Busy,
    /// The reset controller failed to complete the hardware operation.
    #[error("reset controller error")]
    Controller,
}

/// Reset controller interface for controlling provider reset lines.
pub trait Interface: DriverGeneric {
    /// Asserts (holds active) the reset signal identified by `id`.
    fn assert(&mut self, id: ResetId) -> Result<(), ResetError>;

    /// Deasserts (releases) the reset signal identified by `id`.
    fn deassert(&mut self, id: ResetId) -> Result<(), ResetError>;

    /// Asserts `id` and then deasserts it to produce a reset pulse.
    ///
    /// If assertion fails, the signal is not deasserted and the error is
    /// returned unchanged.
    fn reset(&mut self, id: ResetId) -> Result<(), ResetError> {
        self.assert(id)?;
        self.deassert(id)
    }
}

def_driver!(Reset, Interface);

#[cfg(test)]
mod tests {
    use super::*;

    struct RecordingReset {
        calls: alloc::vec::Vec<(&'static str, ResetId)>,
    }

    impl DriverGeneric for RecordingReset {
        fn name(&self) -> &str {
            "recording-reset"
        }
    }

    impl Interface for RecordingReset {
        fn assert(&mut self, id: ResetId) -> Result<(), ResetError> {
            self.calls.push(("assert", id));
            Ok(())
        }

        fn deassert(&mut self, id: ResetId) -> Result<(), ResetError> {
            self.calls.push(("deassert", id));
            Ok(())
        }
    }

    #[test]
    fn reset_pulses_assert_then_deassert() {
        let mut reset = RecordingReset {
            calls: alloc::vec::Vec::new(),
        };

        reset.reset(ResetId::new(3)).unwrap();

        assert_eq!(
            reset.calls,
            alloc::vec![("assert", ResetId::new(3)), ("deassert", ResetId::new(3))]
        );
    }
}
