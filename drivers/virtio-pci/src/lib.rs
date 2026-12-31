//! Modern PCI transport with an independently owned read-to-clear ISR register.

#![no_std]
extern crate alloc;

use alloc::{sync::Arc, vec::Vec};
use core::mem::size_of;

pub use mmio_api::{MapError, Mmio, MmioAddr};
pub use virtio_drivers::transport::pci::bus::{ConfigurationAccess, DeviceFunction};
use virtio_drivers::{
    PhysAddr,
    transport::{DeviceStatus, DeviceType, InterruptStatus, Transport, pci::bus::Command},
};
use zerocopy::{FromBytes, Immutable, IntoBytes};

/// Errors discovered before publishing any queue to the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// The requested function or a required capability is absent.
    #[error("unsupported VirtIO PCI function")]
    Unsupported,
    /// The platform has not quiesced interrupt delivery and bus mastering.
    #[error("VirtIO PCI function is not quiescent")]
    BadState,
    /// A capability or register did not satisfy the transport contract.
    #[error("invalid VirtIO PCI register or capability")]
    Device,
    /// The mapping provider could not allocate a window.
    #[error("cannot allocate VirtIO PCI mapping")]
    NoMemory,
    /// Another user owns a required mapping.
    #[error("VirtIO PCI mapping busy")]
    Busy,
}

const COMMON: u8 = 1;
const NOTIFY: u8 = 2;
const ISR: u8 = 3;
const DEVICE: u8 = 4;

#[derive(Clone, Copy)]
struct Capability {
    bar: usize,
    offset: u64,
    len: u64,
}

struct Region {
    mapping: Arc<Mmio>,
    offset: usize,
    len: usize,
}

impl Region {
    fn register<T>(&self, offset: usize) -> *mut T {
        assert!(offset <= self.len && self.len - offset >= size_of::<T>());
        // SAFETY: The checked offset and the register width are inside the mapped region.
        let ptr = unsafe { self.mapping.as_ptr().add(self.offset + offset).cast::<T>() };
        assert!(ptr.is_aligned());
        ptr
    }

    fn read_u8(&self, offset: usize) -> u8 {
        // SAFETY: This register is mapped for a byte-wide MMIO read.
        unsafe { self.register::<u8>(offset).read_volatile() }
    }

    fn read_u16(&self, offset: usize) -> u16 {
        // SAFETY: The register helper checks the width and alignment for MMIO.
        u16::from_le(unsafe { self.register::<u16>(offset).read_volatile() })
    }

    fn read_u32(&self, offset: usize) -> u32 {
        // SAFETY: The register helper checks the width and alignment for MMIO.
        u32::from_le(unsafe { self.register::<u32>(offset).read_volatile() })
    }

    fn write_u8(&mut self, offset: usize, value: u8) {
        // SAFETY: This register is mapped for a byte-wide MMIO write.
        unsafe { self.register::<u8>(offset).write_volatile(value) }
    }

    fn write_u16(&mut self, offset: usize, value: u16) {
        // SAFETY: The register helper checks the width and alignment for MMIO.
        unsafe { self.register::<u16>(offset).write_volatile(value.to_le()) }
    }

    fn write_u32(&mut self, offset: usize, value: u32) {
        // SAFETY: The register helper checks the width and alignment for MMIO.
        unsafe { self.register::<u32>(offset).write_volatile(value.to_le()) }
    }

    fn write_address(&mut self, offset: usize, value: PhysAddr) {
        self.write_u32(offset, value as u32);
        self.write_u32(offset + 4, (value >> 32) as u32);
    }
}

/// Sole reader of the read-to-clear status register on the INTx path.
pub struct PciIsr(Region);

impl PciIsr {
    /// Reads and acknowledges all current causes.
    pub fn ack(&mut self) -> InterruptStatus {
        let status = self.0.read_u8(0);
        // Order the read-to-clear before the handler checks used indices.
        mbarrier::mb();
        InterruptStatus::from_bits_retain(u32::from(status))
    }
}

/// A validated queue notification register. Multiple queues may share a
/// doorbell, but the write contains the queue number and needs no selector.
#[derive(Clone)]
pub struct Doorbell {
    mapping: Arc<Mmio>,
    offset: usize,
    queue: u16,
}

impl Doorbell {
    /// Notifies exactly this queue without touching the common registers.
    pub fn notify(&self) {
        self.mapping.write(self.offset, self.queue.to_le());
    }
}

/// Modern VirtIO function. Configuration-space ownership stays with the bus.
/// A consumer may transfer the ISR or individual doorbells to distinct owners.
pub struct Pci {
    kind: DeviceType,
    common: Region,
    doorbells: Region,
    device: Region,
    isr: Option<PciIsr>,
    multiplier: usize,
    notifications: Vec<Doorbell>,
}

impl Pci {
    /// Maps and validates the capabilities of a network or sound function.
    /// BAR tuples contain the assigned physical base and byte count. This
    /// operation never resizes a BAR or enables DMA.
    ///
    /// # Safety
    /// The caller owns this PCI function and its queues until reset and
    /// completion of all accesses by the transport and any split endpoints.
    /// `config` and `bars` must identify this function, and `map` must provide
    /// device mappings for those ranges. Prevent relocation and external
    /// access to the mapped registers throughout their lifetime.
    pub unsafe fn new(
        kind: DeviceType,
        config: &impl ConfigurationAccess,
        bdf: DeviceFunction,
        bars: [Option<(u64, u64)>; 6],
        mut map: impl FnMut(MmioAddr, usize) -> Result<Mmio, MapError>,
    ) -> Result<Self, Error> {
        if !bdf.valid() {
            return Err(Error::Unsupported);
        }
        let min_device_len = match (kind, config.read_word(bdf, 0)) {
            (DeviceType::Network, 0x1000_1af4 | 0x1041_1af4) => 6,
            (DeviceType::Sound, 0x1059_1af4) => 12,
            _ => return Err(Error::Unsupported),
        };
        let mut regions = [None; 4];
        let mut multiplier = 0;
        let command = Command::from_bits_truncate(config.read_word(bdf, 4) as u16);
        if !command.contains(Command::MEMORY_SPACE | Command::INTERRUPT_DISABLE)
            || command.contains(Command::BUS_MASTER)
        {
            return Err(Error::BadState);
        }
        let mut next = config.read_word(bdf, 0x34) as u8;
        let mut visited = 0u64;
        while next != 0 {
            if next < 0x40 || !next.is_multiple_of(4) || visited & (1 << (next / 4)) != 0 {
                return Err(Error::Device);
            }
            visited |= 1 << (next / 4);
            let offset = next;
            let header = config.read_word(bdf, offset);
            next = (header >> 8) as u8;
            let capability_id = header as u8;
            if (capability_id == 0x11 && header & (1 << 31) != 0)
                || (capability_id == 0x05 && header & (1 << 16) != 0)
            {
                return Err(Error::BadState); // MSI-X or MSI enabled.
            }
            let ty = (header >> 24) as u8;
            if capability_id != 9 || !(COMMON..=DEVICE).contains(&ty) {
                continue;
            }
            let len = (header >> 16) as u8;
            let min_len = if ty == NOTIFY { 20 } else { 16 };
            if len < min_len || u16::from(offset) + u16::from(len) > 256 {
                return Err(Error::Device);
            }
            let slot = &mut regions[usize::from(ty - 1)];
            if slot.is_some() {
                continue;
            }
            let bar = config.read_word(bdf, offset + 4) as u8 as usize;
            if bar >= 6 {
                return Err(Error::Device);
            }
            *slot = Some(Capability {
                bar,
                offset: config.read_word(bdf, offset + 8).into(),
                len: config.read_word(bdf, offset + 12).into(),
            });
            if ty == NOTIFY {
                multiplier = config.read_word(bdf, offset + 16) as usize;
            }
        }
        if !multiplier.is_multiple_of(2) {
            return Err(Error::Device);
        }
        let mut addresses = [(0, 0); 4];
        let mut mappings: [Option<Arc<Mmio>>; 6] = Default::default();
        let mut region = |index: usize, min_len, alignment| {
            let cap = regions[index].ok_or(Error::Unsupported)?;
            let (base, size) = bars[cap.bar].ok_or(Error::Device)?;
            if base == 0
                || cap.len < min_len
                || cap.offset.checked_add(cap.len).is_none_or(|end| end > size)
            {
                return Err(Error::Device);
            }
            let start = base.checked_add(cap.offset).ok_or(Error::Device)?;
            let end = start.checked_add(cap.len).ok_or(Error::Device)?;
            if start % alignment != 0
                || addresses[..index]
                    .iter()
                    .any(|&(other_start, other_end)| start < other_end && other_start < end)
            {
                return Err(Error::Device);
            }
            addresses[index] = (start, end);
            if mappings[cap.bar].is_none() {
                let addr = usize::try_from(base).map_err(|_| Error::Device)?;
                let size = usize::try_from(size).map_err(|_| Error::Device)?;
                if size > isize::MAX as usize || addr.checked_add(size).is_none() {
                    return Err(Error::Device);
                }
                let mapping = map(addr.into(), size).map_err(|error| match error {
                    MapError::NoMemory => Error::NoMemory,
                    MapError::Busy => Error::Busy,
                    MapError::Invalid => Error::Device,
                })?;
                if mapping.phys_addr().as_usize() != addr || mapping.size() < size {
                    return Err(Error::Device);
                }
                mappings[cap.bar] = Some(Arc::new(mapping));
            }
            let mapping = Arc::clone(mappings[cap.bar].as_ref().ok_or(Error::Device)?);
            let offset = cap.offset as usize;
            if !(mapping.as_ptr() as usize)
                .wrapping_add(offset)
                .is_multiple_of(alignment as usize)
            {
                return Err(Error::Device);
            }
            Ok(Region {
                mapping,
                offset,
                len: cap.len as usize,
            })
        };
        let common = region(usize::from(COMMON - 1), 56, 4)?;
        let doorbells = region(usize::from(NOTIFY - 1), 2, 2)?;
        let isr = region(usize::from(ISR - 1), 1, 1)?;
        let device = region(usize::from(DEVICE - 1), min_device_len, 4)?;
        Ok(Self {
            kind,
            common,
            doorbells,
            device,
            isr: Some(PciIsr(isr)),
            multiplier,
            notifications: Vec::new(),
        })
    }

    /// Moves the ISR to the interrupt owner. Subsequent transport acknowledgements
    /// have no source and return an empty mask.
    pub fn take_isr(&mut self) -> Option<PciIsr> {
        self.isr.take()
    }

    /// Resolves the queue selector once, before the queue is handed off.
    pub fn doorbell(&mut self, queue: u16) -> Option<Doorbell> {
        if queue >= self.common.read_u16(18) {
            return None;
        }
        self.common.write_u16(22, queue);
        let offset = usize::from(self.common.read_u16(30)).checked_mul(self.multiplier)?;
        if !offset.is_multiple_of(2) || offset > self.doorbells.len - 2 {
            return None;
        }
        Some(Doorbell {
            mapping: self.doorbells.mapping.clone(),
            offset: self.doorbells.offset + offset,
            queue,
        })
    }

    /// Maps an inactive queue to a masked MSI-X table entry. A device can
    /// reject a write by reading back NO_VECTOR, even with a large enough table.
    pub fn set_queue_vector(&mut self, queue: u16, vector: u16) -> Result<(), Error> {
        if queue >= self.common.read_u16(18) || vector > 0x7ff {
            return Err(Error::Device);
        }
        self.common.write_u16(22, queue);
        if self.common.read_u16(28) != 0 {
            return Err(Error::BadState);
        }
        self.common.write_u16(26, vector);
        if self.common.read_u16(26) != vector {
            return Err(Error::Device);
        }
        Ok(())
    }
}

impl Transport for Pci {
    fn device_type(&self) -> DeviceType {
        self.kind
    }

    fn read_device_features(&mut self) -> u64 {
        self.common.write_u32(0, 0);
        let low = u64::from(self.common.read_u32(4));
        self.common.write_u32(0, 1);
        low | (u64::from(self.common.read_u32(4)) << 32)
    }

    fn write_driver_features(&mut self, features: u64) {
        self.common.write_u32(8, 0);
        self.common.write_u32(12, features as u32);
        self.common.write_u32(8, 1);
        self.common.write_u32(12, (features >> 32) as u32);
    }

    fn max_queue_size(&mut self, queue: u16) -> u32 {
        if self.notifications.iter().any(|bell| bell.queue == queue) {
            self.common.write_u16(22, queue);
        } else {
            let Some(bell) = self.doorbell(queue) else {
                return 0;
            };
            self.notifications.push(bell);
        }
        self.common.read_u16(24).into()
    }

    fn notify(&mut self, queue: u16) {
        // Caching only validated queues keeps both the sound fast path
        // and the control queue independent of the common selector.
        if let Some(doorbell) = self.notifications.iter().find(|bell| bell.queue == queue) {
            doorbell.notify();
        }
    }

    fn get_status(&self) -> DeviceStatus {
        DeviceStatus::from_bits_retain(self.common.read_u8(20).into())
    }

    fn set_status(&mut self, status: DeviceStatus) {
        self.common.write_u8(20, status.bits() as u8);
        if status.is_empty() {
            self.notifications.clear();
        }
    }

    fn set_guest_page_size(&mut self, _: u32) {}
    fn requires_legacy_layout(&self) -> bool {
        false
    }

    fn queue_set(
        &mut self,
        queue: u16,
        size: u32,
        descriptors: PhysAddr,
        driver: PhysAddr,
        device: PhysAddr,
    ) {
        self.common.write_u16(22, queue);
        self.common.write_u16(24, size as u16);
        self.common.write_address(32, descriptors);
        self.common.write_address(40, driver);
        self.common.write_address(48, device);
        self.common.write_u16(28, 1);
    }

    fn queue_unset(&mut self, _: u16) {}

    fn queue_used(&mut self, queue: u16) -> bool {
        self.common.write_u16(22, queue);
        self.common.read_u16(28) != 0
    }

    fn ack_interrupt(&mut self) -> InterruptStatus {
        self.isr
            .as_mut()
            .map_or_else(InterruptStatus::empty, PciIsr::ack)
    }

    fn read_config_generation(&self) -> u32 {
        self.common.read_u8(21).into()
    }

    fn read_config_space<T: FromBytes + IntoBytes>(
        &self,
        offset: usize,
    ) -> virtio_drivers::Result<T> {
        let len = size_of::<T>();
        if offset > self.device.len || len > self.device.len - offset {
            return Err(virtio_drivers::Error::InvalidParam);
        }
        let invalid = |_| virtio_drivers::Error::InvalidParam;
        match len {
            4 if offset.is_multiple_of(4) => {
                T::read_from_bytes(&self.device.read_u32(offset).to_le_bytes()).map_err(invalid)
            }
            2 if offset.is_multiple_of(2) => {
                T::read_from_bytes(&self.device.read_u16(offset).to_le_bytes()).map_err(invalid)
            }
            1 => T::read_from_bytes(&[self.device.read_u8(offset)]).map_err(invalid),
            6 if self.kind == DeviceType::Network && offset == 0 => {
                let mac: [u8; 6] = core::array::from_fn(|i| self.device.read_u8(i));
                T::read_from_bytes(&mac).map_err(invalid)
            }
            _ => Err(virtio_drivers::Error::InvalidParam),
        }
    }

    fn write_config_space<T: IntoBytes + Immutable>(
        &mut self,
        _: usize,
        _: T,
    ) -> virtio_drivers::Result<()> {
        Err(virtio_drivers::Error::InvalidParam)
    }
}
