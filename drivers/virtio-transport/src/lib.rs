//! Device-scoped VirtIO control, interrupt and queue notification endpoints.
//!
//! A frontend keeps the control endpoint, moves the interrupt source into its
//! IRQ action, and gives each split ring its own doorbell. Neither acknowledging
//! an interrupt nor kicking a queue borrows the device configuration registers.

#![no_std]

extern crate alloc;

use alloc::boxed::Box;

pub use dma_api::DmaAddr;
use virtio_spec::{DeviceStatus as Status, F, Id};

pub use self::registers::{
    Config, Doorbell, Interrupt, InterruptSource, InterruptStatus, Notify, QueueAddresses,
    Registers,
};

pub mod mmio;
pub mod pci;
mod region;
mod registers;

/// Size of a legacy guest page, in bytes, independent of the host page size.
pub const PAGE_SIZE: usize = 4096;
/// Modern device interface, required for non-legacy transports.
pub const VERSION_1: u64 = F::VERSION_1.bits().to_ne() as u64;
/// The device uses platform DMA translation and access restrictions.
pub const ACCESS_PLATFORM: u64 = F::ACCESS_PLATFORM.bits().to_ne() as u64;

/// The sole owner of device configuration, queue selection and reset.
///
/// The frontend owns the DMA allocations and must keep them alive until a
/// confirmed stop. Dropping this endpoint alone is **not** a stop operation.
pub struct Device {
    kind: DeviceType,
    legacy: bool,
    registers: Box<dyn Registers>,
    interrupt: Option<Interrupt>,
    phase: Phase,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase {
    Inactive,
    Stopped,
    Configuring,
    Running,
    ResetPending,
}

impl Device {
    /// Binds the control and interrupt endpoints of one function.
    ///
    /// # Safety
    /// Both endpoints must describe the same uniquely claimed function and
    /// retain its mappings. The backend must report a zero status after reset
    /// only when the device has stopped all DMA, and return doorbells that
    /// address only the prepared queue. No other owner may configure or reset
    /// this function or acknowledge its interrupts.
    pub unsafe fn new(
        kind: DeviceType,
        legacy: bool,
        registers: Box<dyn Registers>,
        interrupt: Interrupt,
    ) -> Self {
        Self {
            kind,
            legacy,
            registers,
            interrupt: Some(interrupt),
            phase: Phase::Inactive,
        }
    }

    /// Returns the device class identified at probe time.
    pub fn device_type(&self) -> DeviceType {
        self.kind
    }

    /// Whether queues must use the contiguous legacy MMIO layout.
    pub fn legacy(&self) -> bool {
        self.legacy
    }

    /// Transfers the destructive status reader once, independently of reset.
    pub fn take_interrupt(&mut self) -> Result<Interrupt> {
        self.interrupt.take().ok_or(Error::AlreadyUsed)
    }

    /// Interposes on control register accesses before handing the endpoint
    /// to a frontend. The interrupt source stays separate.
    ///
    /// # Safety
    /// The device must not have been configured or split. The new backend
    /// must preserve the ownership and stop guarantees of [`Self::new`].
    /// In particular it may delay, but never synthesize, proof of reset.
    pub unsafe fn map_registers(
        mut self,
        wrap: impl FnOnce(Box<dyn Registers>) -> Box<dyn Registers>,
    ) -> Self {
        self.registers = wrap(self.registers);
        self
    }

    /// Resets the function and negotiates a split-queue feature subset.
    ///
    /// `required` is a subset of the frontend's `supported` bits. Modern
    /// transports always require VERSION_1. Only a frontend that binds its DMA
    /// to the platform route may opt into ACCESS_PLATFORM.
    pub fn negotiate(&mut self, supported: u64, required: u64) -> Result<u64> {
        if !matches!(self.phase, Phase::Inactive | Phase::Stopped) {
            return Err(Error::AlreadyUsed);
        }
        if required & !supported != 0 {
            return Err(Error::InvalidParam);
        }
        self.reset()?;
        self.phase = Phase::Inactive;
        self.registers.set_status(Status::ACKNOWLEDGE.bits());
        self.add_status(Status::DRIVER);
        match self.accept_features(supported, required) {
            Ok(features) => {
                self.phase = Phase::Configuring;
                Ok(features)
            }
            Err(error) => {
                self.add_status(Status::FAILED);
                Err(error)
            }
        }
    }

    /// Validates a queue and creates its notification endpoint without
    /// publishing any device addresses.
    pub fn prepare_queue(&mut self, index: u16, size: u16) -> Result<Doorbell> {
        if self.phase != Phase::Configuring {
            return Err(Error::NotReady);
        }
        if !size.is_power_of_two() {
            return Err(Error::BadQueue);
        }
        self.registers.prepare_queue(index, size)
    }

    /// Publishes the split ring's device addresses.
    ///
    /// # Safety
    /// `index` and `size` must have been prepared on this device since its
    /// last negotiation, without an intervening reset or publication of that
    /// queue. All three addresses must name correctly aligned DMA regions
    /// of the negotiated layout, owned until the device has stopped access.
    pub unsafe fn enable_queue(&mut self, index: u16, size: u16, addresses: QueueAddresses) {
        // SAFETY: The caller retains the validated regions for this exact
        // queue, configuration and device until a confirmed stop.
        unsafe { self.registers.enable_queue(index, size, addresses) }
    }

    /// Makes the configured device live. On error the device may already
    /// have seen DRIVER_OK; the owner must still reset before releasing DMA.
    pub fn finish(&mut self) -> Result<()> {
        if self.phase != Phase::Configuring {
            return Err(Error::NotReady);
        }
        self.phase = Phase::Running;
        self.add_status(Status::DRIVER_OK);
        if !self.is_running() {
            return Err(Error::IoError);
        }
        Ok(())
    }

    /// Checks that the device still acknowledges the negotiated configuration.
    /// A spontaneous reset can clear DRIVER_OK without setting a fault bit.
    pub fn is_running(&self) -> bool {
        let mut required = Status::DRIVER_OK;
        if !self.legacy {
            required |= Status::FEATURES_OK;
        }
        self.phase == Phase::Running
            && self.registers.status()
                & (Status::FAILED | Status::DEVICE_NEEDS_RESET | required).bits()
                == required.bits()
    }

    /// Stops the device. A timeout does not transfer DMA ownership back to
    /// the caller. The caller may retry confirmation after a timeout.
    pub fn reset(&mut self) -> Result<()> {
        self.request_reset();
        for _ in 0..RESET_READS {
            if self.reset_complete() {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(Error::ResetTimeout)
    }

    /// Starts a non-blocking stop. Repeated attempts do not restart an
    /// outstanding reset or extend its completion deadline.
    pub fn request_reset(&mut self) {
        if !matches!(self.phase, Phase::ResetPending | Phase::Stopped) {
            self.phase = Phase::ResetPending;
            self.registers.set_status(0);
        }
    }

    /// Checks once for the stop acknowledgement. A freshly probed function
    /// is not a stopped device until an explicit reset has been confirmed.
    pub fn reset_complete(&mut self) -> bool {
        if self.phase == Phase::ResetPending && self.registers.status() == 0 {
            self.phase = Phase::Stopped;
        }
        self.phase == Phase::Stopped
    }

    /// Reports a device fault without touching the interrupt source.
    pub fn needs_reset(&self) -> bool {
        self.registers.status() & (Status::FAILED | Status::DEVICE_NEEDS_RESET).bits() != 0
    }

    /// Reads one coherent configuration snapshot, retrying only when the
    /// device changes generation. `read` must not have side effects.
    pub fn read_consistent<T>(&self, mut read: impl FnMut(&Self) -> Result<T>) -> Result<T> {
        for _ in 0..CONFIG_ATTEMPTS {
            let before = self.registers.generation();
            let snapshot = read(self)?;
            if before == self.registers.generation() {
                return Ok(snapshot);
            }
        }
        Err(Error::NotReady)
    }

    /// Reads a byte at a device-specific configuration offset.
    pub fn read_u8(&self, offset: usize) -> Result<u8> {
        Ok(self.registers.read(offset, Config::U8)? as u8)
    }

    /// Reads a device-specific 16-bit register in host byte order.
    pub fn read_u16(&self, offset: usize) -> Result<u16> {
        Ok(self.registers.read(offset, Config::U16)? as u16)
    }

    /// Reads a device-specific 32-bit register in host byte order.
    pub fn read_u32(&self, offset: usize) -> Result<u32> {
        self.registers.read(offset, Config::U32)
    }

    /// Writes a byte at a device-specific configuration offset.
    pub fn write_u8(&mut self, offset: usize, value: u8) -> Result<()> {
        self.registers.write(offset, Config::U8, value.into())
    }

    /// Writes a device-specific 16-bit register in host byte order.
    pub fn write_u16(&mut self, offset: usize, value: u16) -> Result<()> {
        self.registers.write(offset, Config::U16, value.into())
    }

    /// Writes a device-specific 32-bit register in host byte order.
    pub fn write_u32(&mut self, offset: usize, value: u32) -> Result<()> {
        self.registers.write(offset, Config::U32, value)
    }

    fn accept_features(&mut self, supported: u64, required: u64) -> Result<u64> {
        let offered = self.registers.features();
        let mandatory = if self.legacy { 0 } else { VERSION_1 };
        let mask = if self.legacy {
            u64::from(u32::MAX)
        } else {
            u64::MAX
        };
        let accepted = offered & (supported | mandatory) & mask;
        if (required | mandatory | (offered & ACCESS_PLATFORM)) & !accepted != 0
            || accepted & UNSUPPORTED_LAYOUT != 0
        {
            return Err(Error::Unsupported);
        }
        self.registers.set_features(accepted);
        if !self.legacy {
            self.add_status(Status::FEATURES_OK);
            if self.registers.status() & Status::FEATURES_OK.bits() == 0 {
                return Err(Error::FeaturesRejected);
            }
        }
        if self.needs_reset() {
            return Err(Error::IoError);
        }
        Ok(accepted)
    }

    fn add_status(&mut self, flag: Status) {
        self.registers
            .set_status(self.registers.status() | flag.bits());
    }
}

const RESET_READS: usize = 1024;
const CONFIG_ATTEMPTS: usize = 64;
const UNSUPPORTED_LAYOUT: u64 =
    (F::RING_PACKED.bits().to_ne() | F::NOTIFICATION_DATA.bits().to_ne()) as u64;

/// Device classes with a frontend in this workspace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceType {
    Network,
    Block,
    EntropySource,
    GPU,
    Input,
    Socket,
    Sound,
}

impl DeviceType {
    /// Decodes an MMIO device ID or a normalized PCI device ID.
    pub fn from_id(id: u32) -> Option<Self> {
        Some(match Id::from(u8::try_from(id).ok()?) {
            Id::Net => Self::Network,
            Id::Block => Self::Block,
            Id::Rng => Self::EntropySource,
            Id::Gpu => Self::GPU,
            Id::Input => Self::Input,
            Id::Vsock => Self::Socket,
            Id::Sound => Self::Sound,
            _ => return None,
        })
    }
}

/// Failures at the device, queue and transport boundaries.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum Error {
    #[error("invalid VirtIO parameter")]
    InvalidParam,
    #[error("unsupported device capability")]
    Unsupported,
    #[error("endpoint already in use")]
    AlreadyUsed,
    #[error("device or queue not ready")]
    NotReady,
    #[error("no free queue descriptors")]
    QueueFull,
    #[error("invalid completion token")]
    WrongToken,
    #[error("DMA allocation or mapping failed")]
    DmaError,
    #[error("device I/O failed")]
    IoError,
    #[error("device configuration access outside window")]
    ConfigSpaceTooSmall,
    #[error("device configuration window missing")]
    ConfigSpaceMissing,
    #[error("device reset not confirmed")]
    ResetTimeout,
    #[error("device rejected negotiated features")]
    FeaturesRejected,
    #[error("no supported VirtIO function")]
    InvalidDevice,
    #[error("invalid queue geometry or index")]
    BadQueue,
    #[error("invalid VirtIO register mapping")]
    BadMapping,
}

/// Result of a device or queue operation.
pub type Result<T> = core::result::Result<T, Error>;
