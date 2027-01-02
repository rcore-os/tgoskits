//! Capabilities produced by a transport backend. Only setup selects a queue;
//! runtime operations cannot change the selector or read another queue's ISR.

use alloc::boxed::Box;

use crate::{DmaAddr, Result};

/// The configuration and queue setup registers of one function.
///
/// All values use host byte order. Backends must validate every offset and
/// access width before touching a mapped window. The frontend never needs
/// direct access to this interface.
pub trait Registers: Send + Sync {
    fn status(&self) -> u8;
    fn set_status(&mut self, value: u8);
    fn features(&mut self) -> u64;
    fn set_features(&mut self, value: u64);
    fn generation(&self) -> u32;
    fn read(&self, offset: usize, width: Config) -> Result<u32>;
    fn write(&mut self, offset: usize, width: Config, value: u32) -> Result<()>;

    /// Checks queue availability, geometry and notification addressing.
    /// No device-visible memory is published by this operation.
    fn prepare_queue(&mut self, index: u16, size: u16) -> Result<Doorbell>;

    /// Selects the prepared queue again and enables it.
    ///
    /// # Safety
    /// The index and size must match a successful preparation since the last
    /// reset. The caller must own the corresponding DMA regions and maintain
    /// their layout and lifetime until the device has stopped.
    unsafe fn enable_queue(&mut self, index: u16, size: u16, addresses: QueueAddresses);
}

/// A queue-specific notification register, independent of queue selection.
pub trait Notify: Send + Sync {
    /// Kicks the queue after the caller has ordered all descriptor writes.
    fn notify(&self);
}

/// A single consumer of the destructive interrupt status register.
pub trait InterruptSource: Send + Sync {
    /// Acknowledges pending sources without touching DMA or taking task locks.
    fn ack(&mut self) -> InterruptStatus;
}

/// A notification endpoint allocated once, when a queue is prepared.
pub type Doorbell = Box<dyn Notify>;
/// An interrupt endpoint moved into the registered interrupt action.
pub type Interrupt = Box<dyn InterruptSource>;

bitflags::bitflags! {
    /// A transport interrupt snapshot, not proof of a particular completion.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct InterruptStatus: u32 {
        const QUEUE_INTERRUPT = 1;
        const DEVICE_CONFIGURATION_INTERRUPT = 2;
    }
}

/// Device-visible addresses of the three areas of a split queue.
#[derive(Clone, Copy, Debug)]
pub struct QueueAddresses {
    pub descriptors: DmaAddr,
    pub driver: DmaAddr,
    pub device: DmaAddr,
}

/// Width of a single device configuration access.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Config {
    U8,
    U16,
    U32,
}

impl Config {
    /// Access size and natural alignment in bytes.
    pub const fn bytes(self) -> usize {
        match self {
            Self::U8 => 1,
            Self::U16 => 2,
            Self::U32 => 4,
        }
    }
}
