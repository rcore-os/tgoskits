//! Clock provider driver interface for enabling clocks and managing rates.

#![no_std]

extern crate alloc;

use alloc::{sync::Arc, vec::Vec};
use core::ops::Range;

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

impl ClockMmioWriteProtection {
    /// Returns the provider-window byte range this restriction covers.
    pub const fn range(&self) -> (usize, usize) {
        match *self {
            Self::Deny { offset, length } => (offset, length),
            Self::MaskedWrite32 { offset, .. } => (offset, 4),
        }
    }

    /// Returns `None` for a restriction that cannot describe a provider write.
    fn validated(self) -> Option<Self> {
        match self {
            Self::Deny { offset, length } => {
                if length == 0 {
                    return None;
                }
                Some(Self::Deny { offset, length })
            }
            Self::MaskedWrite32 {
                offset,
                value_mask,
                write_enable_mask,
            } => {
                if value_mask == 0
                    || write_enable_mask == 0
                    || value_mask & write_enable_mask != 0
                    || !offset.is_multiple_of(4)
                {
                    return None;
                }
                Some(Self::MaskedWrite32 {
                    offset,
                    value_mask,
                    write_enable_mask,
                })
            }
        }
    }

    /// Rebases this restriction into a window that starts `shift` bytes later.
    fn rebased(self, shift: usize) -> Option<Self> {
        match self {
            Self::Deny { offset, length } => Some(Self::Deny {
                offset: offset.checked_sub(shift)?,
                length,
            }),
            Self::MaskedWrite32 {
                offset,
                value_mask,
                write_enable_mask,
            } => {
                let offset = offset.checked_sub(shift)?;
                offset.is_multiple_of(4).then_some(Self::MaskedWrite32 {
                    offset,
                    value_mask,
                    write_enable_mask,
                })
            }
        }
    }
}

/// Width of one register access performed inside a provider-owned window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegisterWidth {
    /// One byte.
    Byte,
    /// Two bytes.
    Word,
    /// Four bytes.
    Dword,
    /// Eight bytes.
    Qword,
}

impl RegisterWidth {
    /// Returns the access size in bytes.
    pub const fn size(self) -> usize {
        match self {
            Self::Byte => 1,
            Self::Word => 2,
            Self::Dword => 4,
            Self::Qword => 8,
        }
    }
}

/// Outcome of applying the provider restrictions to one register write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FilteredWrite {
    /// Forward the value the provider restrictions left in place.
    Forward(u64),
    /// Deliver nothing to the provider.
    Suppress,
}

/// Applies the write restrictions of one assignment window to `value`.
///
/// A write overlapping a denied range is suppressed; a masked write keeps only
/// unprotected value bits and loses its write-enable bits; any other write that
/// overlaps a masked 32-bit register is suppressed because a partial register
/// write cannot be represented.
fn filter_write(
    protections: &[ClockMmioWriteProtection],
    offset: usize,
    width: RegisterWidth,
    mut value: u64,
) -> FilteredWrite {
    let width = width.size();
    let mut filtered_masked_write = false;
    for protection in protections {
        match *protection {
            ClockMmioWriteProtection::Deny {
                offset: protected,
                length,
            } => {
                if overlaps(offset, width, protected, length) {
                    return FilteredWrite::Suppress;
                }
            }
            ClockMmioWriteProtection::MaskedWrite32 {
                offset: protected,
                value_mask,
                write_enable_mask,
            } => {
                if !overlaps(offset, width, protected, 4) {
                    continue;
                }
                if offset != protected || width != 4 {
                    return FilteredWrite::Suppress;
                }
                value &= !u64::from(value_mask | write_enable_mask);
                filtered_masked_write = true;
            }
        }
    }

    if filtered_masked_write && value == 0 {
        FilteredWrite::Suppress
    } else {
        FilteredWrite::Forward(value)
    }
}

fn overlaps(first: usize, first_length: usize, second: usize, second_length: usize) -> bool {
    let Some(first_end) = first.checked_add(first_length) else {
        return true;
    };
    let Some(second_end) = second.checked_add(second_length) else {
        return true;
    };
    first < second_end && second < first_end
}

/// One provider register window whose extent and access stay with the provider.
///
/// Only the driver that mapped the window at probe time implements this, so the
/// base, the length and every register access come from the owner instead of
/// from a firmware or configuration description.
pub trait OwnedMmioWindow: Send + Sync {
    /// Returns the window base the provider mapped.
    fn base(&self) -> usize;

    /// Returns the window length the provider mapped.
    fn length(&self) -> usize;

    /// Reads one register inside the window under the provider's own protocol.
    fn read(&self, offset: usize, width: RegisterWidth) -> Result<u64, KError>;

    /// Writes one register inside the window under the provider's own protocol.
    fn write(&self, offset: usize, width: RegisterWidth, value: u64) -> Result<(), KError>;
}

/// Provider answer for the shared register window of a group of clocks.
#[derive(Clone)]
pub enum SharedWindowGrant {
    /// The clocks have no mutable provider state, so no window is mediated.
    Unmediated,
    /// A narrowed owner window with the canonical union of write restrictions.
    Granted(
        /// The narrowed window the trap serves and filters.
        ClockMmioGrant,
    ),
}

/// Restricted register access for one shared clock provider window.
///
/// The grant is the only party that filters guest writes for the mediated
/// window: it holds the provider's own access path, the range a firmware
/// description located inside that window, and the union of the write
/// restrictions of every clock that needs the window. Offsets are expressed in
/// the narrowed window and translated to the provider window once.
#[derive(Clone)]
pub struct ClockMmioGrant {
    window: Arc<dyn OwnedMmioWindow>,
    base: usize,
    length: usize,
    owner_offset: usize,
    protections: Vec<ClockMmioWriteProtection>,
}

impl ClockMmioGrant {
    /// Narrows one provider window to the range an assigned guest may reach.
    ///
    /// `requested` is the range a firmware description located. The provider
    /// accepts it only inside its own mapping, so a description can locate the
    /// window but cannot widen the owner extent or add registers. Every
    /// restriction is rebased into the narrowed window exactly once. Returns
    /// `None` for a request outside the provider extent or with an empty or
    /// overflowing window, for a restriction that only partly covers the
    /// request, and for restrictions whose masks or alignment are illegal.
    pub fn narrowed(
        window: Arc<dyn OwnedMmioWindow>,
        requested: Range<usize>,
        protections: Vec<ClockMmioWriteProtection>,
    ) -> Option<Self> {
        let owner_base = window.base();
        let owner_length = window.length();
        let owner_end = owner_base
            .checked_add(owner_length)
            .filter(|_| owner_length != 0)?;
        if requested.start >= requested.end
            || requested.start < owner_base
            || requested.end > owner_end
        {
            return None;
        }

        // Restrictions are provider-window relative, so the narrowed range is
        // compared in the same frame before anything is rebased.
        let owner_offset = requested.start - owner_base;
        let narrowed_end = owner_offset.checked_add(requested.end - requested.start)?;
        let mut protections_rebased = Vec::with_capacity(protections.len());
        for protection in protections {
            let protection = protection.validated()?;
            let (offset, size) = protection.range();
            let end = offset.checked_add(size)?;
            if end <= owner_offset || offset >= narrowed_end {
                // Unreachable through the narrowed window.
                continue;
            }
            if offset < owner_offset || end > narrowed_end {
                return None;
            }
            protections_rebased.push(protection.rebased(owner_offset)?);
        }
        protections_rebased.sort_by_key(|protection| protection.range());
        protections_rebased.dedup();

        Some(Self {
            window,
            base: requested.start,
            length: requested.end - requested.start,
            owner_offset,
            protections: protections_rebased,
        })
    }

    /// Returns the narrowed window base the guest may reach.
    pub const fn base(&self) -> usize {
        self.base
    }

    /// Returns the narrowed window length the guest may reach.
    pub const fn length(&self) -> usize {
        self.length
    }

    /// Returns the canonical write restrictions of the narrowed window.
    pub fn protections(&self) -> &[ClockMmioWriteProtection] {
        &self.protections
    }

    /// Reads one register inside the narrowed window.
    pub fn read(&self, offset: usize, width: RegisterWidth) -> Result<u64, KError> {
        self.checked_offset(offset, width)?;
        self.window.read(self.owner_offset + offset, width)
    }

    /// Writes one register inside the narrowed window.
    ///
    /// This is the only guest-facing write of the mediated window: it enforces
    /// the window bounds, natural alignment and the provider write restrictions
    /// before the owner is asked to touch a register.
    pub fn write(&self, offset: usize, width: RegisterWidth, value: u64) -> Result<(), KError> {
        self.checked_offset(offset, width)?;
        match filter_write(&self.protections, offset, width, value) {
            FilteredWrite::Suppress => Ok(()),
            FilteredWrite::Forward(value) => {
                self.window.write(self.owner_offset + offset, width, value)
            }
        }
    }

    fn checked_offset(&self, offset: usize, width: RegisterWidth) -> Result<(), KError> {
        let size = width.size();
        let end = offset.checked_add(size).ok_or(KError::BadAddr(offset))?;
        if end > self.length || !offset.is_multiple_of(size) {
            return Err(KError::BadAddr(offset));
        }
        Ok(())
    }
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

    /// Returns the shared register window a trap may serve for `ids`.
    ///
    /// `requested` is the range a firmware description located. The provider
    /// answers with its own access path narrowed to that range, and `None`
    /// means the request cannot be mediated at all; the caller must not fall
    /// back to a described address.
    fn assignment_mmio_window(
        &self,
        _ids: &[ClockId],
        _requested: Range<usize>,
    ) -> Option<SharedWindowGrant> {
        None
    }
}

def_driver!(Clk, Interface);
