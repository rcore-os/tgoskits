//! Clock provider driver interface for enabling clocks and managing rates.

#![no_std]

extern crate alloc;

use alloc::vec::Vec;

use rdif_base::def_driver;
pub use rdif_base::{DriverGeneric, KError, custom_type};

custom_type!(
    #[doc = "Clock signal id"],
    ClockId, usize, "{:#x}");

/// One immutable MMIO write restriction required while a clock is host-owned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockMmioWriteProtection {
    /// Reject every write that overlaps the byte range.
    Deny {
        /// Byte offset of the restricted region within the MMIO window.
        offset: usize,
        /// Length of the restricted byte range in bytes.
        length: usize,
    },
    /// Remove protected value and write-enable bits from an aligned 32-bit write.
    MaskedWrite32 {
        /// Byte offset of the 32-bit register within the MMIO window.
        offset: usize,
        /// Bits carrying protected values that must not be changed by the write.
        value_mask: u32,
        /// Bits selecting which protected fields may be written.
        write_enable_mask: u32,
    },
}

/// Clock controller interface implemented by clock providers.
pub trait Interface: DriverGeneric {
    /// Performs provider-specific peripheral clock enablement needed before
    /// individual clocks are used.
    fn perper_enable(&mut self);

    /// Enables the clock identified by `id`.
    ///
    /// The default implementation treats enablement as a no-op; providers may
    /// return an error for unknown or unsupported clock IDs.
    fn enable(&mut self, _id: ClockId) -> Result<(), KError> {
        Ok(())
    }

    /// Returns the current frequency of clock `id` in hertz.
    ///
    /// Returns an error when `id` is unknown or its rate cannot be determined.
    fn get_rate(&self, id: ClockId) -> Result<u64, KError>;

    /// Requests that clock `id` run at `rate` hertz.
    ///
    /// Returns an error if the ID is unknown or the requested rate cannot be
    /// applied by the provider.
    fn set_rate(&mut self, id: ClockId, rate: u64) -> Result<(), KError>;

    /// Describes provider-MMIO writes that must be mediated while `id` remains
    /// owned by the host.
    ///
    /// `None` means this provider cannot safely expose its mutable register
    /// window to an assigned guest. An empty vector means the clock has no
    /// mutable provider state that needs mediation.
    fn assignment_mmio_write_protection(
        &self,
        _id: ClockId,
    ) -> Option<Vec<ClockMmioWriteProtection>> {
        None
    }
}

def_driver!(Clk, Interface);
