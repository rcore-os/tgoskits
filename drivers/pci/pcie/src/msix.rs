use core::{ops::Range, ptr::NonNull};

use pci_types::capability::MsixCapability;
pub use rdif_msi::MsiMessage;
use thiserror::Error;
use tock_registers::{interfaces::*, register_bitfields, register_structs, registers::*};

register_structs! {
    #[allow(non_snake_case)]
    MsixTableEntryRegs {
        (0x00 => MessageAddressLow: ReadWrite<u32>),
        (0x04 => MessageAddressHigh: ReadWrite<u32>),
        (0x08 => MessageData: ReadWrite<u32>),
        (0x0c => VectorControl: ReadWrite<u32, VectorControl::Register>),
        (0x10 => @END),
    }
}

register_bitfields! [
    u32,
    VectorControl [
        Mask OFFSET(0) NUMBITS(1) []
    ]
];

/// View over one 16-byte MSI-X table entry in mapped device memory.
#[derive(Clone, Copy)]
pub struct MsixTableEntry {
    regs: NonNull<MsixTableEntryRegs>,
}

impl MsixTableEntry {
    /// Creates an MSI-X table entry view over a mapped 16-byte table entry.
    ///
    /// # Safety
    ///
    /// `raw` must point to a valid, writable MSI-X table entry and remain valid
    /// for the lifetime of the returned view. The caller must ensure exclusive
    /// device configuration access while programming the entry.
    pub unsafe fn from_raw(raw: *mut u32) -> Self {
        Self {
            regs: NonNull::new(raw.cast()).expect("MSI-X table entry pointer must not be null"),
        }
    }

    /// Masks the vector and programs its message address and data.
    pub fn program_masked(&self, message: MsiMessage) {
        self.mask();
        self.regs().MessageAddressLow.set(message.address as u32);
        self.regs()
            .MessageAddressHigh
            .set((message.address >> 32) as u32);
        self.regs().MessageData.set(message.data);
    }

    /// Sets the vector mask bit so the entry cannot interrupt.
    pub fn mask(&self) {
        self.regs().VectorControl.modify(VectorControl::Mask::SET);
    }

    /// Clears the vector mask bit so the programmed message can interrupt.
    pub fn unmask(&self) {
        self.regs().VectorControl.modify(VectorControl::Mask::CLEAR);
    }

    /// Returns whether the vector mask bit is currently set.
    pub fn is_masked(&self) -> bool {
        self.regs().VectorControl.is_set(VectorControl::Mask)
    }

    fn regs(&self) -> &MsixTableEntryRegs {
        unsafe { self.regs.as_ref() }
    }
}

unsafe impl Send for MsixTableEntry {}

/// Decoded MSI-X capability locating the table and pending-bit array.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MsixTableInfo {
    /// BAR index containing the MSI-X table.
    pub bar: u8,
    /// Byte offset of the MSI-X table within that BAR.
    pub offset: usize,
    /// Number of vectors in the MSI-X table.
    pub entries: u16,
    /// BAR index containing the MSI-X pending-bit array.
    pub pba_bar: u8,
    /// Byte offset of the pending-bit array within its BAR.
    pub pba_offset: usize,
}

impl MsixTableInfo {
    /// Extracts table and PBA locations from a parsed MSI-X capability.
    pub fn from_capability(capability: &MsixCapability) -> Self {
        Self {
            bar: capability.table_bar(),
            offset: capability.table_offset() as usize,
            entries: capability.table_size(),
            pba_bar: capability.pba_bar(),
            pba_offset: capability.pba_offset() as usize,
        }
    }

    /// Returns the MSI-X table size in bytes (`entries * 16`).
    pub const fn byte_len(self) -> usize {
        self.entries as usize * core::mem::size_of::<MsixTableEntryRegs>()
    }

    /// Computes the table subrange within the containing BAR range.
    ///
    /// Returns [`MsixError::TableOutsideBar`] if the table offset, length, or
    /// end overflows or extends beyond `bar_range`.
    pub fn table_range(self, bar_range: Range<usize>) -> Result<Range<usize>, MsixError> {
        let start = bar_range
            .start
            .checked_add(self.offset)
            .ok_or(MsixError::TableOutsideBar)?;
        let end = start
            .checked_add(self.byte_len())
            .ok_or(MsixError::TableOutsideBar)?;
        if end > bar_range.end {
            return Err(MsixError::TableOutsideBar);
        }
        Ok(start..end)
    }
}

/// Mapped view over a complete MSI-X table.
pub struct MsixTableRegion {
    base: NonNull<u8>,
    entries: u16,
}

unsafe impl Send for MsixTableRegion {}

impl MsixTableRegion {
    /// Creates an MSI-X table view over a mapped MSI-X table range.
    ///
    /// # Safety
    ///
    /// `base` must point to the first MSI-X table entry of a writable mapped
    /// BAR range that contains `entries` complete table entries. The caller must
    /// keep the mapping alive and serialize configuration-time table writes.
    pub unsafe fn new(base: NonNull<u8>, entries: u16) -> Self {
        Self { base, entries }
    }

    /// Returns the number of vectors in this table.
    pub const fn entries(&self) -> u16 {
        self.entries
    }

    /// Returns a view over the table entry at `index`.
    ///
    /// Returns [`MsixError::InvalidVector`] if `index >= self.entries()`.
    pub fn entry(&self, index: u16) -> Result<MsixTableEntry, MsixError> {
        if index >= self.entries {
            return Err(MsixError::InvalidVector);
        }
        let offset = usize::from(index) * core::mem::size_of::<MsixTableEntryRegs>();
        let ptr = unsafe { self.base.as_ptr().add(offset) }.cast();
        Ok(unsafe { MsixTableEntry::from_raw(ptr) })
    }

    /// Programs vector `index` while leaving it masked.
    pub fn program_masked(&self, index: u16, message: MsiMessage) -> Result<(), MsixError> {
        self.entry(index)?.program_masked(message);
        Ok(())
    }

    /// Masks vector `index`, or returns [`MsixError::InvalidVector`].
    pub fn mask(&self, index: u16) -> Result<(), MsixError> {
        self.entry(index)?.mask();
        Ok(())
    }

    /// Unmasks vector `index`, or returns [`MsixError::InvalidVector`].
    pub fn unmask(&self, index: u16) -> Result<(), MsixError> {
        self.entry(index)?.unmask();
        Ok(())
    }
}

/// Errors while locating or programming an MSI-X table.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum MsixError {
    /// The endpoint does not expose an MSI-X capability.
    #[error("PCI endpoint has no MSI-X capability")]
    MissingCapability,
    /// The requested vector lies outside the MSI-X table.
    #[error("MSI-X vector index is outside the table")]
    InvalidVector,
    /// The MSI-X table BAR is absent or is not a memory BAR.
    #[error("MSI-X table BAR is not a memory BAR")]
    InvalidTableBar,
    /// The MSI-X table extends beyond the end of its BAR.
    #[error("MSI-X table extends outside its BAR")]
    TableOutsideBar,
}
