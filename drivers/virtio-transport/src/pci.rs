//! Modern VirtIO PCI transport using memory BARs and INTx.

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    ops::Range,
    sync::atomic::{Ordering, fence},
};

use mmio_api::{MapError, Mmio, MmioAddr};
use tock_registers::register_bitfields;

use crate::{
    Config, Device, DeviceType, Doorbell, Error, InterruptSource, InterruptStatus, Notify,
    QueueAddresses, Registers, Result, region::Region,
};

const VIRTIO_VENDOR: u16 = 0x1af4;

// Conventional PCI configuration space and capability IDs.
const COMMAND_STATUS: u16 = 0x04;
const CAP_PTR: u16 = 0x34;
const MSI_CAP: u8 = 0x05;
const VENDOR_CAP: u8 = 0x09;
const MSIX_CAP: u8 = 0x11;

// VirtIO vendor capability types.
const COMMON_CFG: u8 = 1;
const NOTIFY_CFG: u8 = 2;
const ISR_CFG: u8 = 3;
const DEVICE_CFG: u8 = 4;
const SHARED_MEMORY_CFG: u8 = 8;

// Each field is positioned in the aligned PCI config dword, not the
// enclosing 16-bit status or message control word.
register_bitfields![u32,
    CommandStatus [
        CapabilitiesPresent OFFSET(20) NUMBITS(1)
    ],
    MsiCapabilityHeader [
        Enable OFFSET(16) NUMBITS(1)
    ],
    MsixCapabilityHeader [
        Enable OFFSET(31) NUMBITS(1)
    ],
];

// Common configuration: feature negotiation and device state.
const DEVICE_FEATURE_SELECT: usize = 0;
const DEVICE_FEATURE: usize = 4;
const DRIVER_FEATURE_SELECT: usize = 8;
const DRIVER_FEATURE: usize = 12;
const DEVICE_STATUS: usize = 20;
const CONFIG_GENERATION: usize = 21;

// Common configuration: split virtqueue setup.
const NUM_QUEUES: usize = 18;
const QUEUE_SELECT: usize = 22;
const QUEUE_SIZE: usize = 24;
const QUEUE_ENABLE: usize = 28;
const QUEUE_NOTIFY_OFF: usize = 30;
const QUEUE_DESC: usize = 32;
const QUEUE_DRIVER: usize = 40;
const QUEUE_DEVICE: usize = 48;
const COMMON_LEN: u64 = (QUEUE_DEVICE + size_of::<u64>()) as u64;

/// Assigned memory BARs as (physical base, byte length), indexed by BAR number.
/// I/O, unused slots and the high half of a 64-bit BAR must be `None`.
pub type MemoryBars = [Option<(u64, u64)>; 6];

/// Classifies a VirtIO PCI identity; transitional IDs still require the
/// modern PCI capabilities to be used by this transport.
pub fn device_type(vendor: u16, device: u16, subsystem: u16) -> Option<DeviceType> {
    if vendor != VIRTIO_VENDOR {
        return None;
    }
    match device {
        0x1000..=0x103f => DeviceType::from_id(subsystem.into()),
        0x1040..=0x107f => DeviceType::from_id((device - 0x1040).into()),
        _ => None,
    }
}

/// Validated capabilities from one PCI function's conventional config space.
pub struct Capabilities {
    common: Capability,
    notify: Capability,
    isr: Capability,
    device: Option<Capability>,
    multiplier: u32,
    shared: Vec<(u8, Capability)>,
}

impl Capabilities {
    /// Reads capabilities using aligned PCI configuration dword accesses.
    /// The callback returns each dword as a host-order value.
    /// Rejects malformed lists and functions still using enabled MSI or MSI-X.
    pub fn read(mut read: impl FnMut(u16) -> u32) -> Result<Self> {
        let mut regions = [None; 4];
        let mut multiplier = 0;
        let mut shared = Vec::new();
        if !CommandStatus::CapabilitiesPresent.is_set(read(COMMAND_STATUS)) {
            return Err(Error::Unsupported);
        }
        let [mut next, ..] = read(CAP_PTR).to_le_bytes();
        let mut visited = 0u64;
        while next != 0 {
            let off = u16::from(next);
            if off < 0x40 || !off.is_multiple_of(4) || visited & (1 << (off / 4)) != 0 {
                return Err(Error::InvalidDevice);
            }
            visited |= 1 << (off / 4);
            let header = read(off);
            let [cap_id, link, len, kind] = header.to_le_bytes();
            next = link;
            match cap_id {
                MSI_CAP if MsiCapabilityHeader::Enable.is_set(header) => {
                    return Err(Error::Unsupported);
                }
                MSIX_CAP if MsixCapabilityHeader::Enable.is_set(header) => {
                    return Err(Error::Unsupported);
                }
                VENDOR_CAP => {}
                _ => continue,
            }

            let len = u16::from(len);
            match kind {
                COMMON_CFG | NOTIFY_CFG | ISR_CFG | DEVICE_CFG => {
                    let min_len = if kind == NOTIFY_CFG { 20 } else { 16 };
                    if len < min_len || off + len > 256 {
                        return Err(Error::InvalidDevice);
                    }
                    let slot = &mut regions[usize::from(kind - 1)];
                    if slot.is_none() {
                        let (_, cap) = read_capability(&mut read, off)?;
                        *slot = Some(cap);
                        if kind == NOTIFY_CFG {
                            multiplier = read(off + 16);
                        }
                    }
                }
                SHARED_MEMORY_CFG if len == 24 && off + len <= 256 => {
                    if let Ok((id, mut cap)) = read_capability(&mut read, off) {
                        cap.offset |= u64::from(read(off + 16)) << 32;
                        cap.len |= u64::from(read(off + 20)) << 32;
                        shared.push((id, cap));
                    }
                }
                _ => {}
            }
        }
        if multiplier != 0 && (multiplier < 2 || !multiplier.is_power_of_two()) {
            return Err(Error::InvalidDevice);
        }
        let [common, notify, isr, device] = regions;
        Ok(Self {
            common: common.ok_or(Error::Unsupported)?,
            notify: notify.ok_or(Error::Unsupported)?,
            isr: isr.ok_or(Error::Unsupported)?,
            device,
            multiplier,
            shared,
        })
    }

    /// Resolves a shared-memory capability without mapping it.
    pub fn shared_memory(&self, bars: &MemoryBars, id: u8) -> Option<(u64, u64)> {
        let control = self.resolve(bars).ok()?;
        self.shared
            .iter()
            .filter(|(shm_id, _)| *shm_id == id)
            .find_map(|(_, cap)| {
                let shm = cap.resolve(bars, 1, 1).ok()?;
                if control
                    .iter()
                    .flatten()
                    .any(|reg| overlaps(&shm.physical, &reg.physical))
                {
                    return None;
                }
                Some((shm.physical.start, cap.len))
            })
    }

    fn resolve(&self, bars: &MemoryBars) -> Result<[Option<Window>; 4]> {
        let windows = [
            Some(self.common.resolve(bars, COMMON_LEN, 4)?),
            Some(self.notify.resolve(bars, 2, 2)?),
            Some(self.isr.resolve(bars, 1, 1)?),
            self.device.map(|cap| cap.resolve(bars, 1, 4)).transpose()?,
        ];
        for (index, window) in windows.iter().enumerate() {
            if let Some(window) = window
                && windows[..index].iter().flatten().any(|other| {
                    overlaps(&other.physical, &window.physical)
                        || (other.bar != window.bar
                            && overlaps(&other.bar_range, &window.bar_range))
                })
            {
                return Err(Error::BadMapping);
            }
        }
        Ok(windows)
    }
}

fn read_capability(read: &mut impl FnMut(u16) -> u32, off: u16) -> Result<(u8, Capability)> {
    let [bar, id, ..] = read(off + 4).to_le_bytes();
    let bar = usize::from(bar);
    if bar >= 6 {
        return Err(Error::InvalidDevice);
    }
    Ok((
        id,
        Capability {
            bar,
            offset: read(off + 8).into(),
            len: read(off + 12).into(),
        },
    ))
}

#[derive(Clone, Copy)]
struct Capability {
    bar: usize,
    offset: u64,
    len: u64,
}

impl Capability {
    fn resolve(self, bars: &MemoryBars, min_len: u64, alignment: u64) -> Result<Window> {
        let (base, size) = bars[self.bar].ok_or(Error::BadMapping)?;
        if base == 0
            || !size.is_power_of_two()
            || !base.is_multiple_of(size)
            || self.len < min_len
            || !self.offset.is_multiple_of(alignment)
            || self
                .offset
                .checked_add(self.len)
                .is_none_or(|end| end > size)
        {
            return Err(Error::BadMapping);
        }
        let bar_end = base.checked_add(size).ok_or(Error::BadMapping)?;
        let start = base + self.offset;
        if !start.is_multiple_of(alignment) {
            return Err(Error::BadMapping);
        }
        Ok(Window {
            bar: self.bar,
            bar_range: base..bar_end,
            physical: start..start + self.len,
            alignment: alignment as usize,
        })
    }
}

struct Window {
    bar: usize,
    bar_range: Range<u64>,
    physical: Range<u64>,
    alignment: usize,
}

fn overlaps(a: &Range<u64>, b: &Range<u64>) -> bool {
    a.start < b.end && b.start < a.end
}

/// Creates an INTx transport from a matched function's assigned BARs.
///
/// The mapper is invoked once per used memory BAR. Configuration access and
/// PCI command/interrupt control remain with the bus adapter.
///
/// # Safety
///
/// `kind`, `caps` and `bars` must describe the same exclusively owned
/// function. The function must have memory decoding enabled and INTx masked,
/// MSI/MSI-X disabled, and no active DMA. The mapper must supply the actual
/// device memory. The device owner must arrange interrupt registration, DMA
/// ownership and reset before teardown.
pub unsafe fn probe(
    kind: DeviceType,
    caps: &Capabilities,
    bars: &MemoryBars,
    mut map: impl FnMut(MmioAddr, usize) -> core::result::Result<Mmio, MapError>,
) -> Result<Device> {
    let [common, notify, isr, device] = caps.resolve(bars)?;
    let mut mappings = Default::default();
    let common = map_window(common.ok_or(Error::BadMapping)?, &mut mappings, &mut map)?;
    let notify = map_window(notify.ok_or(Error::BadMapping)?, &mut mappings, &mut map)?;
    let isr = map_window(isr.ok_or(Error::BadMapping)?, &mut mappings, &mut map)?;
    let config = device
        .map(|w| map_window(w, &mut mappings, &mut map))
        .transpose()?;
    let registers = PciRegisters {
        common,
        notify,
        config,
        multiplier: caps.multiplier,
    };
    // SAFETY: Windows are checked and disjoint; only PciIrq owns the read-clear ISR.
    Ok(unsafe { Device::new(kind, false, Box::new(registers), Box::new(PciIrq(isr))) })
}

fn map_window(
    window: Window,
    mappings: &mut [Option<Arc<Mmio>>; 6],
    map: &mut impl FnMut(MmioAddr, usize) -> core::result::Result<Mmio, MapError>,
) -> Result<Region> {
    let start = usize::try_from(window.bar_range.start).map_err(|_| Error::BadMapping)?;
    let end = usize::try_from(window.bar_range.end).map_err(|_| Error::BadMapping)?;
    let size = end - start;
    if size > isize::MAX as usize {
        return Err(Error::BadMapping);
    }
    let slot = &mut mappings[window.bar];
    let mapping = if let Some(mapping) = slot {
        mapping.clone()
    } else {
        let mapping = map(start.into(), size).map_err(|_| Error::BadMapping)?;
        if mapping.phys_addr().as_usize() != start || mapping.size() < size {
            return Err(Error::BadMapping);
        }
        slot.insert(Arc::new(mapping)).clone()
    };
    let offset = (window.physical.start - window.bar_range.start) as usize;
    let len = (window.physical.end - window.physical.start) as usize;
    Region::new(mapping, offset, len, window.alignment)
}

struct PciRegisters {
    common: Region,
    notify: Region,
    config: Option<Region>,
    multiplier: u32,
}

impl Registers for PciRegisters {
    fn status(&self) -> u8 {
        self.common.read_u8(DEVICE_STATUS)
    }

    fn set_status(&mut self, value: u8) {
        self.common.write_u8(DEVICE_STATUS, value);
    }

    fn features(&mut self) -> u64 {
        self.common.write_u32(DEVICE_FEATURE_SELECT, 0);
        let low = u64::from(self.common.read_u32(DEVICE_FEATURE));
        self.common.write_u32(DEVICE_FEATURE_SELECT, 1);
        low | (u64::from(self.common.read_u32(DEVICE_FEATURE)) << 32)
    }

    fn set_features(&mut self, value: u64) {
        self.common.write_u32(DRIVER_FEATURE_SELECT, 0);
        self.common.write_u32(DRIVER_FEATURE, value as u32);
        self.common.write_u32(DRIVER_FEATURE_SELECT, 1);
        self.common.write_u32(DRIVER_FEATURE, (value >> 32) as u32);
    }

    fn generation(&self) -> u32 {
        self.common.read_u8(CONFIG_GENERATION).into()
    }

    fn read(&self, offset: usize, width: Config) -> Result<u32> {
        self.config
            .as_ref()
            .ok_or(Error::ConfigSpaceMissing)?
            .read_config(offset, width)
    }

    fn write(&mut self, offset: usize, width: Config, value: u32) -> Result<()> {
        self.config
            .as_ref()
            .ok_or(Error::ConfigSpaceMissing)?
            .write_config(offset, width, value)
    }

    fn prepare_queue(&mut self, index: u16, size: u16) -> Result<Doorbell> {
        if index >= self.common.read_u16(NUM_QUEUES) {
            return Err(Error::BadQueue);
        }
        self.common.write_u16(QUEUE_SELECT, index);
        if self.common.read_u16(QUEUE_ENABLE) != 0 {
            return Err(Error::AlreadyUsed);
        }
        if !size.is_power_of_two() || size > self.common.read_u16(QUEUE_SIZE) {
            return Err(Error::BadQueue);
        }
        let off = u64::from(self.common.read_u16(QUEUE_NOTIFY_OFF)) * u64::from(self.multiplier);
        let off = usize::try_from(off).map_err(|_| Error::BadQueue)?;
        let notify = self.notify.slice(off, 2, 2).map_err(|_| Error::BadQueue)?;
        Ok(Box::new(PciDoorbell { notify, index }))
    }

    unsafe fn enable_queue(&mut self, index: u16, size: u16, addresses: QueueAddresses) {
        self.common.write_u16(QUEUE_SELECT, index);
        self.common.write_u16(QUEUE_SIZE, size);
        self.common.write_address(QUEUE_DESC, addresses.descriptors);
        self.common.write_address(QUEUE_DRIVER, addresses.driver);
        self.common.write_address(QUEUE_DEVICE, addresses.device);
        fence(Ordering::SeqCst);
        self.common.write_u16(QUEUE_ENABLE, 1);
    }
}

struct PciIrq(Region);

impl InterruptSource for PciIrq {
    fn ack(&mut self) -> InterruptStatus {
        InterruptStatus::from_bits_truncate(self.0.read_u8(0).into())
    }
}

struct PciDoorbell {
    notify: Region,
    index: u16,
}

impl Notify for PciDoorbell {
    fn notify(&self) {
        self.notify.write_u16(0, self.index);
    }
}

#[cfg(test)]
mod tests;
