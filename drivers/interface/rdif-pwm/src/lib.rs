//! Pulse-width modulation controller driver interface.

#![no_std]

extern crate alloc;

use rdif_base::def_driver;
pub use rdif_base::{DriverGeneric, KError};

/// Output polarity of a PWM signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PwmPolarity {
    /// Active-high output: the signal is high during the duty interval.
    Normal,
    /// Active-low output: the signal is low during the duty interval.
    Inversed,
}

/// Complete hardware configuration for one PWM channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PwmState {
    /// Total signal period in nanoseconds.
    pub period_ns: u64,
    /// Active duration within each period in nanoseconds.
    pub duty_ns: u64,
    /// Whether the channel is actively driving an output.
    pub enabled: bool,
    /// Output polarity of the signal.
    pub polarity: PwmPolarity,
}

impl PwmState {
    /// Creates a state with [`PwmPolarity::Normal`] for the given timing and
    /// enablement values.
    pub const fn normal(period_ns: u64, duty_ns: u64, enabled: bool) -> Self {
        Self {
            period_ns,
            duty_ns,
            enabled,
            polarity: PwmPolarity::Normal,
        }
    }
}

/// Errors reported while validating or applying PWM state.
#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum PwmError {
    /// The requested channel index is outside the controller's range.
    #[error("invalid PWM channel")]
    InvalidChannel,
    /// The requested period is outside the range representable by the controller.
    #[error("invalid PWM period")]
    InvalidPeriod,
    /// The duty cycle exceeds the period or cannot be represented by the controller.
    #[error("invalid PWM duty cycle")]
    InvalidDuty,
    /// The controller does not support the requested output polarity.
    #[error("unsupported PWM polarity")]
    UnsupportedPolarity,
    /// The controller's MMIO mapping is too small or lacks 32-bit alignment.
    #[error("invalid PWM register mapping")]
    InvalidMapping,
    /// The controller's input clock is missing or represents zero hertz.
    #[error("PWM clock is unavailable or invalid")]
    Clock,
}

/// PWM controller interface for querying channels and applying channel state.
pub trait Interface: DriverGeneric {
    /// Returns the number of independent PWM channels exposed by the controller.
    fn channel_count(&self) -> usize;

    /// Read the actual, quantized hardware state, not the last requested state.
    fn get_state(&mut self, channel: usize) -> Result<PwmState, PwmError>;

    /// Apply a complete state. Disabled requests ignore waveform parameters.
    /// Validation failures must leave the hardware unchanged.
    fn apply(&mut self, channel: usize, state: PwmState) -> Result<(), PwmError>;

    /// Disables `channel` with a zero-length, normal-polarity state.
    fn disable(&mut self, channel: usize) -> Result<(), PwmError> {
        self.apply(channel, PwmState::normal(0, 0, false))
    }
}

def_driver!(Pwm, Interface);
