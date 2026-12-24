//! USB interface types shared by host controllers and device drivers.
//!
//! This crate provides parsed USB descriptors, endpoint and transfer models,
//! standard control request definitions, and host-side hub metadata.

#![no_std]

extern crate alloc;

/// USB descriptors and their class, language, and string representations.
pub mod descriptor;
/// Endpoint addressing, transfer requests, and completion status types.
pub mod endpoint;
/// Error types returned by USB host and transfer operations.
pub mod err;
/// Host-side control setup and hub protocol types.
pub mod host;
/// USB transfer direction, request type, and standard request codes.
pub mod transfer;

/// Operating role selected for a USB dual-role controller.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DrMode {
    /// Operate the controller as a USB host.
    #[default]
    Host,
    /// Operate the controller as a USB peripheral or device.
    Peripheral,
    /// Allow the controller to operate in either host or peripheral role.
    Otg,
}

pub use host::hub::Speed;
