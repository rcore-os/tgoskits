use core::{fmt, num::NonZeroU16};

use crate::command::Command;

/// SD/SDIO/MMC bus width.
///
/// This is a closed protocol set. Keeping it exhaustive makes every host
/// choose the exact hardware encoding instead of silently guessing for an
/// unknown width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusWidth {
    /// One data line, used for initialization and low-speed fallback.
    Bit1,
    /// Four data lines (`DAT[3:0]`).
    Bit4,
    /// Eight data lines (`DAT[7:0]`), available on eMMC hosts.
    Bit8,
}

/// Named card clock modes used by SD/MMC protocol state machines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ClockSpeed {
    /// Low-frequency identification clock, normally 400 kHz.
    Identification,
    /// Standard/default speed clock, up to 25 MHz.
    Default,
    /// High-speed SD/MMC clock, up to 50 MHz.
    HighSpeed,
    /// UHS-I SDR12 mode at up to 25 MHz.
    Sdr12,
    /// UHS-I SDR25 mode at up to 50 MHz.
    Sdr25,
    /// UHS-I SDR50 mode at up to 100 MHz.
    Sdr50,
    /// UHS-I SDR104 mode at up to 208 MHz.
    Sdr104,
    /// UHS-I DDR50 mode with a 50 MHz clock and dual-edge data.
    Ddr50,
    /// eMMC HS200 mode at up to 200 MHz.
    Hs200,
}

/// Concrete clock frequency request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ClockHz(pub u32);

/// Bus signaling voltage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SignalVoltage {
    /// 3.3 V signaling.
    V330,
    /// 1.8 V signaling.
    V180,
    /// 1.2 V signaling.
    V120,
}

/// Non-data bus operation that may itself need asynchronous completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BusOp {
    /// Resets the complete command and data path.
    ResetAll,
    /// Resets only the command line state.
    ResetCommandLine,
    /// Resets only the data line state.
    ResetDataLine,
    /// Enables card power.
    PowerOn,
    /// Removes card power.
    PowerOff,
    /// Selects a named SD/MMC speed mode.
    SetClock(ClockSpeed),
    /// Requests an explicit bus clock frequency.
    SetClockHz(ClockHz),
    /// Selects the number of active data lines.
    SetBusWidth(BusWidth),
    /// Changes the signaling rail/controller without the SD CMD11 handshake.
    /// MMC HS200 uses this operation; VCC (card power) must remain unchanged.
    SetSignalVoltage(SignalVoltage),
    /// Completes an SD CMD11 switch to 1.8 V, including DAT[3:0] low/high checks.
    /// The protocol owner must have completed CMD11 before submitting this.
    SwitchSdVoltage,
    /// Runs the host tuning sequence for the supplied tuning command.
    ExecuteTuning {
        /// Tuning command to issue, such as CMD19 or CMD21.
        command: Command,
        /// Tuning block size in bytes.
        block_size: NonZeroU16,
    },
}

/// Host/bus-layer error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// Another transaction or bus operation is active.
    Busy,
    /// A hardware or protocol wait timed out.
    Timeout,
    /// A command, response, or data CRC check failed.
    Crc,
    /// No card is present in the slot.
    NoCard,
    /// The host does not support the requested operation.
    Unsupported,
    /// An argument, range, or size is invalid.
    InvalidArgument,
    /// A buffer or address does not meet the required alignment.
    Misaligned,
    /// The bus reported a transfer or signaling error.
    Bus,
    /// The host controller or its integration failed.
    Controller,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Busy => "host bus is busy",
            Self::Timeout => "host bus timeout",
            Self::Crc => "host bus CRC error",
            Self::NoCard => "no card present",
            Self::Unsupported => "operation is not supported",
            Self::InvalidArgument => "invalid host bus argument",
            Self::Misaligned => "misaligned host bus buffer",
            Self::Bus => "host bus error",
            Self::Controller => "host controller error",
        };
        f.write_str(s)
    }
}

impl core::error::Error for Error {}
