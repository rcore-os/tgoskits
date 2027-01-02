//! VirtIO MMIO transport for version 1 (legacy) and version 2 (modern).

use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{Ordering, fence};

use mmio_api::Mmio;

use crate::{
    Config, Device, DeviceType, Doorbell, Error, InterruptSource, InterruptStatus, Notify,
    PAGE_SIZE, QueueAddresses, Registers, Result, region::Region,
};

// Transport identification.
const MAGIC: usize = 0x00;
const VERSION: usize = 0x04;
const DEVICE_ID: usize = 0x08;

// Feature negotiation and device state.
const DEVICE_FEATURES: usize = 0x10;
const DEVICE_FEATURES_SEL: usize = 0x14;
const DRIVER_FEATURES: usize = 0x20;
const DRIVER_FEATURES_SEL: usize = 0x24;
const STATUS: usize = 0x70;

// Queue selection and size, shared by both versions.
const QUEUE_SEL: usize = 0x30;
const QUEUE_NUM_MAX: usize = 0x34;
const QUEUE_NUM: usize = 0x38;

// Legacy queue layout.
const GUEST_PAGE_SIZE: usize = 0x28;
const QUEUE_ALIGN: usize = 0x3c;
const QUEUE_PFN: usize = 0x40;

// Modern queue layout.
const QUEUE_READY: usize = 0x44;
const QUEUE_DESC: usize = 0x80;
const QUEUE_DRIVER: usize = 0x90;
const QUEUE_DEVICE: usize = 0xa0;

// Independently owned doorbell and interrupt windows.
const QUEUE_NOTIFY: usize = 0x50;
const INTERRUPT_STATUS: usize = 0x60;
const INTERRUPT_ACK: usize = 0x64;
const INTERRUPT_LEN: usize = INTERRUPT_ACK - INTERRUPT_STATUS + size_of::<u32>();

// Device-specific configuration.
const CONFIG_GENERATION: usize = 0xfc;
const CONFIG_BASE: usize = 0x100;

/// Probes an owned VirtIO register mapping, without publishing any queues.
///
/// # Safety
///
/// The mapping must cover a device register window with suitable MMIO
/// attributes. The caller must own the device and ensure no other agent
/// drives its registers while any endpoint is live. The device owner must
/// arrange interrupt registration, DMA ownership and reset before teardown.
pub unsafe fn probe(mapping: Mmio) -> Result<Device> {
    let len = mapping.size();
    let window = Region::new(Arc::new(mapping), 0, len, 4)?;
    let control = window.slice(0, CONFIG_BASE, 4)?;
    if control.read_u32(MAGIC) != 0x7472_6976 {
        return Err(Error::InvalidDevice);
    }
    let legacy = match control.read_u32(VERSION) {
        1 => true,
        2 => false,
        _ => return Err(Error::Unsupported),
    };
    let kind = DeviceType::from_id(control.read_u32(DEVICE_ID)).ok_or(Error::InvalidDevice)?;
    let irq = window.slice(INTERRUPT_STATUS, INTERRUPT_LEN, 4)?;
    let notify = window.slice(QUEUE_NOTIFY, 4, 4)?;
    let config = if len > CONFIG_BASE {
        Some(window.slice(CONFIG_BASE, len - CONFIG_BASE, 4)?)
    } else {
        None
    };
    let registers = MmioRegisters {
        control,
        notify,
        config,
        legacy,
    };
    // SAFETY: The checked windows retain the caller's exclusive mapping.
    // Only the interrupt endpoint accesses the interrupt registers.
    Ok(unsafe { Device::new(kind, legacy, Box::new(registers), Box::new(MmioIrq(irq))) })
}

struct MmioRegisters {
    control: Region,
    notify: Region,
    config: Option<Region>,
    legacy: bool,
}

impl Registers for MmioRegisters {
    fn status(&self) -> u8 {
        self.control.read_u32(STATUS) as u8
    }

    fn set_status(&mut self, value: u8) {
        self.control.write_u32(STATUS, value.into());
    }

    fn features(&mut self) -> u64 {
        self.control.write_u32(DEVICE_FEATURES_SEL, 0);
        let low = u64::from(self.control.read_u32(DEVICE_FEATURES));
        if self.legacy {
            return low;
        }
        self.control.write_u32(DEVICE_FEATURES_SEL, 1);
        low | (u64::from(self.control.read_u32(DEVICE_FEATURES)) << 32)
    }

    fn set_features(&mut self, value: u64) {
        if self.legacy {
            self.control.write_u32(GUEST_PAGE_SIZE, PAGE_SIZE as u32);
        }
        self.control.write_u32(DRIVER_FEATURES_SEL, 0);
        self.control.write_u32(DRIVER_FEATURES, value as u32);
        if !self.legacy {
            self.control.write_u32(DRIVER_FEATURES_SEL, 1);
            self.control
                .write_u32(DRIVER_FEATURES, (value >> 32) as u32);
        }
    }

    fn generation(&self) -> u32 {
        if self.legacy {
            0
        } else {
            self.control.read_u32(CONFIG_GENERATION)
        }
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
        self.control.write_u32(QUEUE_SEL, index.into());
        let enabled = if self.legacy { QUEUE_PFN } else { QUEUE_READY };
        if self.control.read_u32(enabled) != 0 {
            return Err(Error::AlreadyUsed);
        }
        if !size.is_power_of_two() || u32::from(size) > self.control.read_u32(QUEUE_NUM_MAX) {
            return Err(Error::BadQueue);
        }
        Ok(Box::new(MmioDoorbell {
            notify: self.notify.clone(),
            index,
        }))
    }

    unsafe fn enable_queue(&mut self, index: u16, size: u16, addresses: QueueAddresses) {
        let pfn = self
            .legacy
            .then(|| legacy_pfn(addresses.descriptors.as_u64()));
        self.control.write_u32(QUEUE_SEL, index.into());
        self.control.write_u32(QUEUE_NUM, size.into());
        if let Some(pfn) = pfn {
            self.control.write_u32(QUEUE_ALIGN, PAGE_SIZE as u32);
            fence(Ordering::SeqCst);
            self.control.write_u32(QUEUE_PFN, pfn);
        } else {
            self.control
                .write_address(QUEUE_DESC, addresses.descriptors);
            self.control.write_address(QUEUE_DRIVER, addresses.driver);
            self.control.write_address(QUEUE_DEVICE, addresses.device);
            fence(Ordering::SeqCst);
            self.control.write_u32(QUEUE_READY, 1);
        }
    }
}

fn legacy_pfn(address: u64) -> u32 {
    let page = PAGE_SIZE as u64;
    // The caller has already checked the contiguous legacy layout and PFN.
    assert!(address != 0 && address.is_multiple_of(page));
    u32::try_from(address / page).expect("validated legacy queue PFN")
}

struct MmioIrq(Region);

impl InterruptSource for MmioIrq {
    fn ack(&mut self) -> InterruptStatus {
        let observed = InterruptStatus::from_bits_truncate(self.0.read_u32(0));
        if !observed.is_empty() {
            self.0
                .write_u32(INTERRUPT_ACK - INTERRUPT_STATUS, observed.bits());
        }
        observed
    }
}

struct MmioDoorbell {
    notify: Region,
    index: u16,
}

impl Notify for MmioDoorbell {
    fn notify(&self) {
        self.notify.write_u32(0, self.index.into());
    }
}

#[cfg(test)]
mod tests;
