//! Power-domain controller driver interface.

#![no_std]

extern crate alloc;

use rdif_base::def_driver;
pub use rdif_base::{DriverGeneric, custom_type};

custom_type!(
    #[doc = "Power domain id"],
    PowerDomainId, u64, "{:#x}");

impl PowerDomainId {
    /// Creates a power-domain identifier from its raw provider value.
    pub const fn new(value: u64) -> Self {
        Self(value)
    }
}

impl From<u32> for PowerDomainId {
    fn from(value: u32) -> Self {
        Self(u64::from(value))
    }
}

impl From<usize> for PowerDomainId {
    fn from(value: usize) -> Self {
        Self(value as u64)
    }
}

/// Errors reported by power-domain controllers.
#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerError {
    /// The requested power-domain ID is unknown to the controller.
    #[error("invalid power domain id")]
    InvalidId,
    /// The controller does not implement the requested power operation.
    #[error("unsupported power operation")]
    Unsupported,
    /// The power controller cannot accept the operation while busy.
    #[error("power controller is busy")]
    Busy,
    /// The power controller failed to complete the hardware operation.
    #[error("power controller error")]
    Controller,
}

/// Power-domain controller interface for turning provider domains on and off.
pub trait Interface: DriverGeneric {
    /// Powers on the domain identified by `id`.
    fn power_on(&mut self, id: PowerDomainId) -> Result<(), PowerError>;

    /// Powers off the domain identified by `id`.
    fn power_off(&mut self, id: PowerDomainId) -> Result<(), PowerError>;

    /// Reports whether the domain identified by `id` is powered on.
    ///
    /// The default implementation returns [`PowerError::Unsupported`] for
    /// controllers that cannot query power state.
    fn is_powered(&self, _id: PowerDomainId) -> Result<bool, PowerError> {
        Err(PowerError::Unsupported)
    }
}

def_driver!(Power, Interface);
