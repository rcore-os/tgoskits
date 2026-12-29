#![no_std]
//! Portable Intel High Definition Audio controller and codec transport core.
//!
//! PCI enumeration and BAR mapping remain the platform adapter's responsibility.
//! The adapter transfers an owned mmio_api::Mmio into MappedHdaIo, supplies
//! a delay/time capability, and passes the device-scoped DMA capability to
//! Controller. Construction is hardware-active and may reset the controller,
//! enumerate codecs, and configure analog routes; it must be called only
//! after the owner has admitted the device and acquired its resources.

extern crate alloc;

mod bringup;
mod codec;
mod desc;
mod regs;

pub use bringup::Controller;
pub use codec::{Route, Widget};
pub use dma_api::{DeviceDma, DmaError};
pub use mmio_api::{Mmio, MmioRaw};
use thiserror::Error;

/// The Intel HDA PCI function admitted by the core.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HdaDevice {
    vendor_id: u16,
    device_id: u16,
}

impl HdaDevice {
    /// Intel PCI vendor identifier.
    pub const fn vendor_id(self) -> u16 {
        self.vendor_id
    }

    /// PCI device identifier.
    pub const fn device_id(self) -> u16 {
        self.device_id
    }
}

/// Admits an Intel High Definition Audio controller PCI function.
///
/// PCI class code must be multimedia/audio (04:03:00). A matching class from
/// another vendor is intentionally rejected because only Intel controller
/// behavior is implemented and reviewed in this crate.
pub const fn identify(
    vendor_id: u16,
    device_id: u16,
    class: u8,
    subclass: u8,
    programming_interface: u8,
) -> Option<HdaDevice> {
    if vendor_id != 0x8086 || class != 0x04 || subclass != 0x03 || programming_interface != 0 {
        return None;
    }
    Some(HdaDevice {
        vendor_id,
        device_id,
    })
}

/// Register access width supported by the HDA register block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegisterWidth {
    /// One-byte access.
    Byte,
    /// Two-byte access.
    Word,
    /// Four-byte access.
    Dword,
}

impl RegisterWidth {
    const fn bytes(self) -> usize {
        match self {
            Self::Byte => 1,
            Self::Word => 2,
            Self::Dword => 4,
        }
    }
}

/// Controller I/O and time capability.
///
/// Implementations must use device/MMIO access semantics, honor the supplied
/// access width, and keep all registers within the reported window. After
/// endpoint separation, register access and time reads can run concurrently.
/// The driver coordinates accesses to registers with side effects.
/// Reads, writes and time reads must be bounded and callable in hard IRQ context.
pub trait HdaIo {
    /// Length of the currently mapped register window.
    fn mapped_len(&self) -> usize;

    /// Reads one HDA register with its specified width.
    fn read(&self, offset: usize, width: RegisterWidth) -> u32;

    /// Writes one HDA register with its specified width.
    fn write(&self, offset: usize, width: RegisterWidth, value: u32);

    /// Delays for at least the requested duration.
    fn delay_us(&mut self, micros: u32);

    /// Monotonic elapsed time in nanoseconds.
    fn now_ns(&self) -> u64;

    /// Executes one bounded, nonblocking playback DMA commit in task context.
    ///
    /// A platform may suppress local preemption and ordinary interrupts for
    /// the callback. Device DMA, non-maskable events and host stalls can
    /// continue, so the driver still validates both ends of the DMA window.
    fn with_playback_dma_commit<T>(&self, commit: impl FnOnce() -> T) -> T {
        commit()
    }
}

/// Platform timing source required by HDA reset and PCM progress tracking.
pub trait Clock {
    /// Delays for at least the requested duration.
    fn delay_us(&mut self, micros: u32);
    /// Returns monotonic elapsed time in nanoseconds.
    fn now_ns(&self) -> u64;

    /// Runs the bounded commit with local preemption and ordinary IRQs masked.
    fn with_playback_dma_commit<T>(&self, commit: impl FnOnce() -> T) -> T;
}

/// HDA MMIO capability backed by the TGOSKits MMIO mapping API.
pub struct MappedHdaIo<C> {
    mmio: Mmio,
    clock: C,
}

impl<C> MappedHdaIo<C> {
    /// Transfers ownership of the already-mapped BAR into the HDA core.
    ///
    /// The mapping is retained for this object's lifetime and unmapped by
    /// mmio-api when it is dropped.
    pub const fn new(mmio: Mmio, clock: C) -> Self {
        Self { mmio, clock }
    }
}

impl<C: Clock> HdaIo for MappedHdaIo<C> {
    fn mapped_len(&self) -> usize {
        self.mmio.size()
    }

    fn read(&self, offset: usize, width: RegisterWidth) -> u32 {
        assert!(checked_register_range(self.mmio.size(), offset, width).is_ok());
        match width {
            RegisterWidth::Byte => u32::from(self.mmio.read::<u8>(offset)),
            RegisterWidth::Word => u32::from(self.mmio.read::<u16>(offset)),
            RegisterWidth::Dword => self.mmio.read::<u32>(offset),
        }
    }

    fn write(&self, offset: usize, width: RegisterWidth, value: u32) {
        assert!(checked_register_range(self.mmio.size(), offset, width).is_ok());
        match width {
            RegisterWidth::Byte => self.mmio.write(offset, value as u8),
            RegisterWidth::Word => self.mmio.write(offset, value as u16),
            RegisterWidth::Dword => self.mmio.write(offset, value),
        }
    }

    fn delay_us(&mut self, micros: u32) {
        self.clock.delay_us(micros);
    }

    fn now_ns(&self) -> u64 {
        self.clock.now_ns()
    }

    fn with_playback_dma_commit<T>(&self, commit: impl FnOnce() -> T) -> T {
        self.clock.with_playback_dma_commit(commit)
    }
}

fn checked_register_range(size: usize, offset: usize, width: RegisterWidth) -> Result {
    let Some(end) = offset.checked_add(width.bytes()) else {
        return Err(Error::RegisterRange);
    };
    if end > size || !offset.is_multiple_of(width.bytes()) {
        return Err(Error::RegisterRange);
    }
    Ok(())
}

/// Errors from controller setup and codec discovery.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum Error {
    /// The PCI function, controller capability, codec route, or PCM mode is unsupported.
    #[error("unsupported HDA device or capability")]
    Unsupported,
    /// Invalid arguments or malformed hardware-reported topology.
    #[error("invalid HDA input or register-reported topology")]
    InvalidParam,
    /// The MMIO window is too short or an access is out of range/misaligned.
    #[error("HDA register access is outside the mapped window")]
    RegisterRange,
    /// A register operation or hardware completion failed.
    #[error("HDA register or codec operation failed")]
    Io,
    /// The controller has entered a state where safe reuse is not proven.
    #[error("HDA controller state is no longer usable")]
    BadState,
    /// The DMA capability rejected an allocation or violated its constraints.
    #[error(transparent)]
    Dma(
        #[doc = "Underlying DMA capability or allocation error."]
        #[from]
        DmaError,
    ),
    /// A DMA address was not aligned or did not fit the HDA controller address width.
    #[error("HDA DMA allocation does not satisfy alignment or address-width constraints")]
    DmaAddress,
}

/// Result type for this controller core.
pub type Result<T = ()> = core::result::Result<T, Error>;

#[cfg(test)]
extern crate std;

#[cfg(test)]
mod tests;

#[cfg(feature = "rdif")]
mod rdif;

#[cfg(feature = "rdif")]
mod pcm;
