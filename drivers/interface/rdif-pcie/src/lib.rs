//! PCIe host-controller and BAR address-allocation interfaces.

#![no_std]

extern crate alloc;

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::cell::UnsafeCell;

use pci_types::ConfigRegionAccess;
pub use pci_types::PciAddress;
pub use rdif_base::{DriverGeneric, KError};

pub mod addr_alloc;
mod bar_alloc;

pub use bar_alloc::SimpleBarAllocator;

/// A 32-bit PCI MMIO window available for BAR allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PciMem32 {
    /// Base address of the window.
    pub address: u32,
    /// Size of the window in bytes.
    pub size: u32,
}

/// A 64-bit PCI MMIO window available for BAR allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PciMem64 {
    /// Base address of the window.
    pub address: u64,
    /// Size of the window in bytes.
    pub size: u64,
}

/// One `iommu-map` entry from a PCI host bridge device tree node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciIommuMapEntry {
    /// First requester ID covered by this entry.
    pub rid_base: u32,
    /// Device-tree phandle of the IOMMU provider.
    pub iommu_phandle: u32,
    /// First IOMMU stream ID assigned to the requester range.
    pub stream_base: u32,
    /// Number of consecutive requester IDs in this entry.
    pub length: u32,
}

/// Firmware routing for a PCI requester ID. The phandle is resolved by the
/// platform device registry before a driver is allowed to enable bus mastering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciIommuTarget {
    /// Device-tree phandle of the IOMMU that owns the requester.
    pub iommu_phandle: u32,
    /// IOMMU stream ID derived for the requester.
    pub stream_id: u32,
}

/// Validation and routing errors for a firmware `iommu-map`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PciIommuMapError {
    /// An `iommu-map` entry has zero length.
    EmptyRange,
    /// A requester-ID or stream-ID range overflows its integer type.
    RangeOverflow,
    /// An entry's requester-ID range exceeds the 16-bit requester-ID space.
    InvalidRequesterIdRange,
    /// An entry's base requester ID has bits outside the map mask set.
    MaskedRequesterIdBase,
    /// More than one entry matches a requester ID.
    AmbiguousRoute,
}

/// PCI requester-to-IOMMU routing supplied by firmware.
#[derive(Clone, Debug)]
pub struct PciIommuMap {
    mask: u32,
    entries: Vec<PciIommuMapEntry>,
}

impl PciIommuMap {
    /// Validates and stores an `iommu-map` with the given requester-ID mask.
    ///
    /// Rejects entries with zero length, overflowing ranges, requester IDs above
    /// `u16::MAX`, or base requester IDs outside `mask`.
    pub fn new(mask: u32, entries: Vec<PciIommuMapEntry>) -> Result<Self, PciIommuMapError> {
        for entry in &entries {
            if entry.length == 0 {
                return Err(PciIommuMapError::EmptyRange);
            }
            if entry.rid_base.checked_add(entry.length - 1).is_none()
                || entry.stream_base.checked_add(entry.length - 1).is_none()
            {
                return Err(PciIommuMapError::RangeOverflow);
            }
            if entry.rid_base + entry.length - 1 > u16::MAX.into() {
                return Err(PciIommuMapError::InvalidRequesterIdRange);
            }
            if entry.rid_base & !mask != 0 {
                return Err(PciIommuMapError::MaskedRequesterIdBase);
            }
        }
        Ok(Self { mask, entries })
    }

    /// Applies the configured mask to `requester_id`, then resolves it to its
    /// IOMMU phandle and stream ID.
    ///
    /// Returns `Ok(None)` when no entry matches and
    /// [`PciIommuMapError::AmbiguousRoute`] when more than one entry matches.
    pub fn route(&self, requester_id: u16) -> Result<Option<PciIommuTarget>, PciIommuMapError> {
        let masked_id = u32::from(requester_id) & self.mask;
        let mut found = None;
        for entry in &self.entries {
            if masked_id >= entry.rid_base && masked_id - entry.rid_base < entry.length {
                if found.is_some() {
                    return Err(PciIommuMapError::AmbiguousRoute);
                }
                found = Some(PciIommuTarget {
                    iommu_phandle: entry.iommu_phandle,
                    stream_id: entry.stream_base + (masked_id - entry.rid_base),
                });
            }
        }
        Ok(found)
    }
}

impl rdif_base::DriverGeneric for PcieController {
    fn name(&self) -> &str {
        self.as_ref().name()
    }

    // fn raw_any(&self) -> Option<&dyn core::any::Any> {
    //     Some(self.chip.as_mut() as &dyn core::any::Any)
    // }
    // fn raw_any_mut(&mut self) -> Option<&mut dyn core::any::Any> {
    //     Some(self.chip.as_mut() as &mut dyn core::any::Any)
    // }
}

/// Low-level PCI configuration-space access implemented by a host controller.
pub trait Interface: DriverGeneric {
    /// Performs a PCI read at `address` with `offset`.
    ///
    /// # Safety
    ///
    /// `address` and `offset` must be valid for PCI reads.
    fn read(&mut self, address: PciAddress, offset: u16) -> u32;

    /// Performs a PCI write at `address` with `offset`.
    ///
    /// # Safety
    ///
    /// `address` and `offset` must be valid for PCI writes.
    fn write(&mut self, address: PciAddress, offset: u16, value: u32);
}

/// PCIe host controller wrapper with shared configuration-space access.
pub struct PcieController {
    chip: Arc<ChipRaw>,
    /// Optional BAR allocator configured with 32-bit and 64-bit MMIO windows.
    pub bar_allocator: Option<SimpleBarAllocator>,
    segment: u16,
    bus_start: u8,
    bus_end: u8,
    dma_coherent: bool,
    iommu_map: Option<PciIommuMap>,
}

impl PcieController {
    /// Creates a controller wrapping `chip` with no BAR windows, non-coherent
    /// DMA, and no IOMMU routing map.
    pub fn new(chip: impl Interface) -> Self {
        Self {
            chip: Arc::new(ChipRaw::new(chip)),
            bar_allocator: None,
            segment: 0,
            bus_start: 0,
            bus_end: u8::MAX,
            dma_coherent: false,
            iommu_map: None,
        }
    }

    /// Sets the PCI segment group owned by this controller.
    pub fn set_segment(&mut self, segment: u16) {
        self.segment = segment;
    }

    /// Returns the PCI segment group owned by this controller.
    pub fn segment(&self) -> u16 {
        self.segment
    }

    /// Sets the inclusive root-to-subordinate bus range owned by this controller.
    ///
    /// # Panics
    ///
    /// Panics if `bus_start > bus_end`.
    pub fn set_bus_range(&mut self, bus_start: u8, bus_end: u8) {
        assert!(bus_start <= bus_end, "PCI bus range start exceeds end");
        self.bus_start = bus_start;
        self.bus_end = bus_end;
    }

    /// Returns the inclusive `(bus_start, bus_end)` range owned by this controller.
    pub fn bus_range(&self) -> (u8, u8) {
        (self.bus_start, self.bus_end)
    }

    /// Sets whether DMA performed by this controller is cache-coherent.
    pub fn set_dma_coherent(&mut self, dma_coherent: bool) {
        self.dma_coherent = dma_coherent;
    }

    /// Returns whether DMA is treated as cache-coherent.
    pub fn dma_coherent(&self) -> bool {
        self.dma_coherent
    }

    /// Installs firmware-provided PCI requester-to-IOMMU routing.
    pub fn set_iommu_map(&mut self, map: PciIommuMap) {
        self.iommu_map = Some(map);
    }

    /// Returns the installed PCI requester-to-IOMMU routing map, if any.
    pub fn iommu_map(&self) -> Option<&PciIommuMap> {
        self.iommu_map.as_ref()
    }

    /// Borrows the wrapped controller as `T` when its concrete type is `T`.
    pub fn typed_ref<T: Interface>(&self) -> Option<&T> {
        self.raw_any()?.downcast_ref()
    }

    /// Borrows the wrapped controller as `T` mutably when its concrete type is
    /// `T`.
    pub fn typed_mut<T: Interface>(&mut self) -> Option<&mut T> {
        self.raw_any_mut()?.downcast_mut()
    }

    fn as_ref(&self) -> &dyn Interface {
        unsafe { &*self.chip.0.get() }.as_ref()
    }

    /// Returns a configuration-space handle bound to `address` and sharing this
    /// controller's backend.
    pub fn config_access(&mut self, address: PciAddress) -> ConfigAccess {
        ConfigAccess {
            address,
            chip: self.chip.clone(),
        }
    }

    /// Adds a 32-bit MMIO window for BAR allocation.
    ///
    /// # Panics
    ///
    /// Panics if the window has zero size, exceeds the address space, or cannot
    /// form a valid allocator range.
    pub fn set_mem32(&mut self, space: PciMem32, perfetchable: bool) {
        let al = self.bar_allocator.get_or_insert_default();
        al.set_mem32(space, perfetchable).unwrap();
    }

    /// Adds a 64-bit MMIO window for BAR allocation.
    ///
    /// # Panics
    ///
    /// Panics if the window has zero size, exceeds the address space, or cannot
    /// form a valid allocator range.
    pub fn set_mem64(&mut self, space: PciMem64, perfetchable: bool) {
        let al = self.bar_allocator.get_or_insert_default();
        al.set_mem64(space, perfetchable).unwrap();
    }
}

impl ConfigRegionAccess for PcieController {
    unsafe fn read(&self, address: PciAddress, offset: u16) -> u32 {
        unsafe { (*self.chip.0.get()).read(address, offset) }
    }

    unsafe fn write(&self, address: PciAddress, offset: u16, value: u32) {
        unsafe { (*self.chip.0.get()).write(address, offset, value) }
    }
}

/// Configuration-space access handle bound to one PCI address.
pub struct ConfigAccess {
    address: PciAddress,
    chip: Arc<ChipRaw>,
}

impl ConfigRegionAccess for ConfigAccess {
    unsafe fn read(&self, address: PciAddress, offset: u16) -> u32 {
        assert!(address == self.address);
        unsafe { (*self.chip.0.get()).read(self.address, offset) }
    }

    unsafe fn write(&self, address: PciAddress, offset: u16, value: u32) {
        assert!(address == self.address);
        unsafe { (*self.chip.0.get()).write(self.address, offset, value) }
    }
}

struct ChipRaw(UnsafeCell<Box<dyn Interface>>);

unsafe impl Send for ChipRaw {}
unsafe impl Sync for ChipRaw {}

impl ChipRaw {
    fn new(chip: impl Interface) -> Self {
        Self(UnsafeCell::new(Box::new(chip)))
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::{PciIommuMap, PciIommuMapEntry, PciIommuMapError};

    #[test]
    fn iommu_map_rejects_requester_base_ignored_by_mask() {
        let map = PciIommuMap::new(
            0xff,
            vec![PciIommuMapEntry {
                rid_base: 0x100,
                iommu_phandle: 1,
                stream_base: 0,
                length: 1,
            }],
        );
        assert!(matches!(map, Err(PciIommuMapError::MaskedRequesterIdBase)));
    }
}
