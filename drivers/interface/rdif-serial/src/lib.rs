//! Portable UART capability boundary.
//!
//! This crate contains no software queues, task policy, IRQ registration, or
//! OS wakeups. Concrete drivers split into task-owned control, IRQ-owned event,
//! and emergency-only TX endpoints; the consuming runtime owns all buffering,
//! exclusion, and scheduling policy.

#![no_std]

mod raw;
mod types;

pub use self::{raw::*, types::*};

/// Errors reported while configuring or operating a UART.
#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigError {
    /// The requested baud rate is zero or cannot be represented by the controller.
    #[error("invalid baud rate")]
    InvalidBaudrate,
    /// The controller does not support the requested data-bit count.
    #[error("unsupported data bits")]
    UnsupportedDataBits,
    /// The controller does not support the requested stop-bit count.
    #[error("unsupported stop bits")]
    UnsupportedStopBits,
    /// The controller does not support the requested parity mode.
    #[error("unsupported parity")]
    UnsupportedParity,
    /// Register access failed and the hardware state may be uncertain.
    #[error("UART register access failed")]
    RegisterError,
    /// A UART operation exceeded its allowed completion time.
    #[error("UART operation timed out")]
    Timeout,
}

/// Number of data bits in a UART frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DataBits {
    /// Five data bits per frame.
    Five  = 5,
    /// Six data bits per frame.
    Six   = 6,
    /// Seven data bits per frame.
    Seven = 7,
    /// Eight data bits per frame.
    Eight = 8,
}

/// Number of stop bits appended to a UART frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum StopBits {
    /// One stop bit.
    One = 1,
    /// Two stop bits.
    Two = 2,
}

/// Parity generation and checking mode for a UART frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Parity {
    /// No parity bit is generated or checked.
    None,
    /// Even parity makes the total number of high bits, including parity, even.
    Even,
    /// Odd parity makes the total number of high bits, including parity, odd.
    Odd,
    /// The parity bit is always driven high (mark).
    Mark,
    /// The parity bit is always driven low (space).
    Space,
}

/// Partial UART line configuration; `None` fields leave the current setting
/// unchanged.
#[derive(Debug, Clone, Default)]
pub struct Config {
    /// Baud rate in bits per second, when it should be changed.
    pub baudrate: Option<u32>,
    /// Data bits per frame, when they should be changed.
    pub data_bits: Option<DataBits>,
    /// Stop-bit count, when it should be changed.
    pub stop_bits: Option<StopBits>,
    /// Parity mode, when it should be changed.
    pub parity: Option<Parity>,
}

impl Config {
    /// Creates an empty configuration that leaves every field unchanged.
    pub const fn new() -> Self {
        Self {
            baudrate: None,
            data_bits: None,
            stop_bits: None,
            parity: None,
        }
    }

    /// Sets `baudrate` in bits per second and returns the updated configuration.
    pub const fn baudrate(mut self, baudrate: u32) -> Self {
        self.baudrate = Some(baudrate);
        self
    }

    /// Sets the data-bit count and returns the updated configuration.
    pub const fn data_bits(mut self, data_bits: DataBits) -> Self {
        self.data_bits = Some(data_bits);
        self
    }

    /// Sets the stop-bit count and returns the updated configuration.
    pub const fn stop_bits(mut self, stop_bits: StopBits) -> Self {
        self.stop_bits = Some(stop_bits);
        self
    }

    /// Sets the parity mode and returns the updated configuration.
    pub const fn parity(mut self, parity: Parity) -> Self {
        self.parity = Some(parity);
        self
    }
}
