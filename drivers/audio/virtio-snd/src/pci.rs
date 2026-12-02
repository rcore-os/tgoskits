//! Modern PCI transport with an independently owned read-to-clear ISR register.

use alloc::sync::Arc;
use core::mem::size_of;

use mmio_api::{MapError, Mmio, MmioAddr};
use rdif_audio::Error;
use virtio_drivers::{
    PhysAddr,
    transport::{
        DeviceStatus, DeviceType, InterruptStatus, Transport,
        pci::bus::{Command, PciRoot},
    },
};
use zerocopy::{FromBytes, Immutable, IntoBytes};

use crate::{ConfigurationAccess, DeviceFunction, transport::InterruptSource};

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

pub(crate) struct PciIsr(Region);

impl InterruptSource for PciIsr {
    fn ack(&mut self) -> InterruptStatus {
        InterruptStatus::from_bits_retain(u32::from(self.0.read_u8(0)))
    }
}

pub(crate) struct Pci<C: ConfigurationAccess> {
    config: PciRoot<C>,
    bdf: DeviceFunction,
    common: Region,
    doorbells: Region,
    device: Region,
    _isr_mapping: Arc<Mmio>,
    multiplier: usize,
    notify_offsets: [usize; 4],
}

impl<C: ConfigurationAccess> Pci<C> {
    pub(crate) fn new(
        config: C,
        bdf: DeviceFunction,
        bars: [Option<(u64, u64)>; 6],
        mut map: impl FnMut(MmioAddr, usize) -> Result<Mmio, MapError>,
    ) -> Result<(Self, PciIsr), Error> {
        if !bdf.valid() || config.read_word(bdf, 0) != 0x1059_1af4 {
            return Err(Error::Unsupported);
        }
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
            if capability_id == 0x11 && header & (1 << 31) != 0 {
                return Err(Error::BadState); // MSI-X enabled.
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
        let device = region(usize::from(DEVICE - 1), 12, 4)?;
        let isr_mapping = Arc::clone(&isr.mapping);
        Ok((
            Self {
                config: PciRoot::new(config),
                bdf,
                common,
                doorbells,
                device,
                _isr_mapping: isr_mapping,
                multiplier,
                notify_offsets: [0; 4],
            },
            PciIsr(isr),
        ))
    }

    pub(crate) fn set_intx_mask(&mut self, masked: bool) -> Result<(), Error> {
        let (_, mut command) = self.config.get_status_command(self.bdf);
        command.set(Command::INTERRUPT_DISABLE, masked);
        self.config.set_command(self.bdf, command);
        let (_, command) = self.config.get_status_command(self.bdf);
        if command.contains(Command::INTERRUPT_DISABLE) != masked {
            return Err(Error::Device);
        }
        Ok(())
    }

    pub(crate) fn enable_bus_master(&mut self) -> Result<(), Error> {
        let (_, command) = self.config.get_status_command(self.bdf);
        self.config
            .set_command(self.bdf, command | Command::BUS_MASTER);
        let (_, command) = self.config.get_status_command(self.bdf);
        if !command.contains(Command::BUS_MASTER) {
            return Err(Error::Device);
        }
        Ok(())
    }
}

impl<C: ConfigurationAccess> Transport for Pci<C> {
    fn device_type(&self) -> DeviceType {
        DeviceType::Sound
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
        if queue >= self.common.read_u16(18) {
            return 0;
        }
        self.common.write_u16(22, queue);
        let Some(offset) = usize::from(self.common.read_u16(30)).checked_mul(self.multiplier)
        else {
            return 0;
        };
        if offset % 2 != 0 || offset > self.doorbells.len - 2 {
            return 0;
        }
        self.notify_offsets[usize::from(queue)] = offset;
        self.common.read_u16(24).into()
    }

    fn notify(&mut self, queue: u16) {
        self.doorbells
            .write_u16(self.notify_offsets[usize::from(queue)], queue);
    }

    fn get_status(&self) -> DeviceStatus {
        DeviceStatus::from_bits_retain(self.common.read_u8(20).into())
    }

    fn set_status(&mut self, status: DeviceStatus) {
        self.common.write_u8(20, status.bits() as u8);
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
        self.common.write_u16(26, u16::MAX); // No MSI-X vector on the INTx path.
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
        unreachable!("the separate IRQ endpoint owns the PCI ISR register")
    }

    fn read_config_generation(&self) -> u32 {
        self.common.read_u8(21).into()
    }

    fn read_config_space<T: FromBytes + IntoBytes>(
        &self,
        offset: usize,
    ) -> virtio_drivers::Result<T> {
        if size_of::<T>() != 4 || offset % 4 != 0 || offset > self.device.len - 4 {
            return Err(virtio_drivers::Error::InvalidParam);
        }
        T::read_from_bytes(&self.device.read_u32(offset).to_le_bytes())
            .map_err(|_| virtio_drivers::Error::InvalidParam)
    }

    fn write_config_space<T: IntoBytes + Immutable>(
        &mut self,
        _: usize,
        _: T,
    ) -> virtio_drivers::Result<()> {
        Err(virtio_drivers::Error::InvalidParam)
    }
}
