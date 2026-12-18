//! Common low-level types shared by TGOSKits Rust driver interfaces.

#![no_std]

#[cfg(test)]
extern crate alloc;

#[macro_use]
mod _macro;

/// Interrupt identifiers, trigger modes, and ACPI GSI routing types.
pub mod irq;

/// Kernel error
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum KError {
    /// A generic I/O operation failed.
    #[error("IO error")]
    Io,
    /// Memory allocation failed.
    #[error("No memory")]
    NoMem,
    /// The operation made no progress and may be retried.
    #[error("Try Again")]
    Again,
    /// The resource is currently busy.
    #[error("Busy")]
    Busy,
    /// An address argument is invalid.
    #[error("Bad Address: {0:#x}")]
    BadAddr(#[doc = "The invalid address."] usize),
    /// An argument is invalid; `name` identifies the argument.
    #[error("Invalid Argument `{name}`")]
    InvalidArg {
        /// Name of the invalid argument.
        name: &'static str,
    },
    /// A driver-specific error with a static description.
    #[error("Unknown: {0}")]
    Unknown(#[doc = "Static description of the driver-specific error."] &'static str),
}

custom_type!(
    #[doc="CPU hardware ID"],
    CpuId, usize, "{:#x}");
