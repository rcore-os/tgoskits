use core::mem::{align_of, size_of};

use mmio_api::{MapError, Mmio, MmioAddr, MmioOp};
pub use rdif_pcie::PcieController;
use rdif_pcie::{DriverGeneric, Interface};

use crate::PciAddress;

mod layout;

pub use layout::ConfigSpaceLayout;

/// Generic PCIe host bridge configuration-space controller.
pub struct PcieGeneric {
    mmio: Mmio,
    window: ConfigWindow,
}

impl PcieGeneric {
    /// Maps an ECAM configuration aperture of `mmio_size` bytes.
    ///
    /// The base address must be 4-byte aligned, `mmio_size` must be at least
    /// four bytes, and the address range must not overflow. Returns
    /// [`MapError::Invalid`] for an invalid aperture or the backend mapping
    /// error if the MMIO mapping fails.
    pub fn new(
        mmio_base: impl Into<MmioAddr>,
        mmio_size: usize,
        mmio_op: &'static dyn MmioOp,
    ) -> Result<Self, MapError> {
        Self::new_with_layout(mmio_base, mmio_size, ConfigSpaceLayout::Ecam, mmio_op)
    }

    /// Maps a configuration aperture using its firmware-selected layout.
    pub fn new_with_layout(
        mmio_base: impl Into<MmioAddr>,
        mmio_size: usize,
        layout: ConfigSpaceLayout,
        mmio_op: &'static dyn MmioOp,
    ) -> Result<Self, MapError> {
        let mmio_base = mmio_base.into();
        if mmio_size < size_of::<u32>()
            || (layout == ConfigSpaceLayout::Loongson && mmio_size < layout.window_size(0))
            || !mmio_base.as_usize().is_multiple_of(align_of::<u32>())
            || mmio_base.as_usize().checked_add(mmio_size).is_none()
        {
            return Err(MapError::Invalid);
        }
        mmio_api::init(mmio_op);
        let mmio = mmio_api::ioremap(mmio_base, mmio_size)?;
        Ok(Self {
            mmio,
            window: ConfigWindow {
                layout,
                segment: None,
                bus_start: 0,
                bus_end: u8::MAX,
            },
        })
    }

    /// Restricts configuration accesses to the given PCI segment group.
    pub fn with_segment(mut self, segment: u16) -> Self {
        self.window.segment = Some(segment);
        self
    }

    /// Restricts configuration accesses to `bus_start..=bus_end` and translates
    /// them relative to `bus_start`.
    pub fn with_bus_range(mut self, bus_start: u8, bus_end: u8) -> Result<Self, MapError> {
        if bus_start > bus_end {
            return Err(MapError::Invalid);
        }
        self.window.bus_start = bus_start;
        self.window.bus_end = bus_end;
        Ok(self)
    }
}

impl DriverGeneric for PcieGeneric {
    fn name(&self) -> &str {
        "PciE Generic"
    }
}

impl Interface for PcieGeneric {
    fn read(&mut self, address: PciAddress, offset: u16) -> u32 {
        self.window
            .dword_offset(self.mmio.size(), address, offset)
            .map_or(u32::MAX, |offset| self.mmio.read(offset))
    }

    fn write(&mut self, address: PciAddress, offset: u16, value: u32) {
        if let Some(offset) = self.window.dword_offset(self.mmio.size(), address, offset) {
            self.mmio.write(offset, value);
        }
    }
}

struct ConfigWindow {
    layout: ConfigSpaceLayout,
    segment: Option<u16>,
    bus_start: u8,
    bus_end: u8,
}

impl ConfigWindow {
    fn dword_offset(&self, mmio_size: usize, address: PciAddress, register: u16) -> Option<usize> {
        if let Some(segment) = self.segment
            && address.segment() != segment
        {
            return None;
        }
        let bus = address.bus();
        if bus < self.bus_start || bus > self.bus_end {
            return None;
        }
        let local_bus = bus - self.bus_start;
        if self.layout == ConfigSpaceLayout::Loongson
            && self.layout.window_size(local_bus) > mmio_size
        {
            return None;
        }
        let local_address = PciAddress::new(
            address.segment(),
            local_bus,
            address.device(),
            address.function(),
        );
        let offset = self.layout.register_offset(local_address, register)?;
        (offset.is_multiple_of(align_of::<u32>())
            && offset.checked_add(size_of::<u32>())? <= mmio_size)
            .then_some(offset)
    }
}

#[cfg(test)]
mod tests {
    use super::{ConfigSpaceLayout, ConfigWindow, PciAddress};

    #[test]
    fn ecam_offset_subtracts_bus_start_and_checks_segment_and_bounds() {
        let window = ConfigWindow {
            layout: ConfigSpaceLayout::Ecam,
            segment: Some(2),
            bus_start: 0x10,
            bus_end: 0x1f,
        };
        let size = ConfigSpaceLayout::Ecam.window_size(0x1f - 0x10);

        assert_eq!(
            window.dword_offset(size, PciAddress::new(2, 0x10, 3, 0), 0),
            Some(0x1_8000)
        );
        assert_eq!(
            window.dword_offset(size, PciAddress::new(2, 0x1f, 0, 0), 0x104),
            Some(0xf0_0104)
        );
        assert_eq!(
            window.dword_offset(size, PciAddress::new(2, 0x0f, 0, 0), 0),
            None
        );
        assert_eq!(
            window.dword_offset(size, PciAddress::new(2, 0x20, 0, 0), 0),
            None
        );
        assert_eq!(
            window.dword_offset(size, PciAddress::new(0, 0x10, 0, 0), 0),
            None
        );
        assert_eq!(
            window.dword_offset(size, PciAddress::new(2, 0x10, 0, 0), 2),
            None
        );
        assert_eq!(
            window.dword_offset(0x10_0000, PciAddress::new(2, 0x11, 0, 0), 0),
            None
        );
    }

    #[test]
    fn loongson_offset_uses_local_bus_and_hides_root_port_functions() {
        let window = ConfigWindow {
            layout: ConfigSpaceLayout::Loongson,
            segment: Some(3),
            bus_start: 0x20,
            bus_end: 0x21,
        };
        let full_size = ConfigSpaceLayout::Loongson.window_size(0x21 - 0x20);
        let root_only_size = ConfigSpaceLayout::Loongson.window_size(0);

        assert_eq!(
            window.dword_offset(full_size, PciAddress::new(3, 0x20, 3, 0), 0),
            Some(0x1800)
        );
        assert_eq!(
            window.dword_offset(full_size, PciAddress::new(3, 0x21, 3, 0), 0x104),
            Some(0x1101_1804)
        );
        assert_eq!(
            window.dword_offset(full_size, PciAddress::new(3, 0x20, 9, 1), 0),
            None
        );
        assert!(
            window
                .dword_offset(full_size, PciAddress::new(3, 0x21, 9, 1), 0)
                .is_some()
        );
        assert_eq!(
            window.dword_offset(root_only_size, PciAddress::new(3, 0x21, 0, 0), 0),
            None
        );
        assert_eq!(
            window.dword_offset(full_size, PciAddress::new(3, 0x1f, 0, 0), 0),
            None
        );
        assert_eq!(
            window.dword_offset(full_size, PciAddress::new(0, 0x20, 0, 0), 0),
            None
        );
    }
}
