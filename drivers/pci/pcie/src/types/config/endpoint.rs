use alloc::{format, vec::Vec};
use core::{
    fmt::{self, Debug, Display},
    ops::{Deref, DerefMut, Range},
};

use pci_types::{
    Bar, BarWriteError, CommandRegister, EndpointHeader, capability::PciCapability,
    device_type::DeviceType,
};
use rdif_pcie::{ConfigAccess, SimpleBarAllocator};

use crate::{MsixError, MsixTableInfo};

/// PCI endpoint configuration-space view with BAR and capability access.
pub struct Endpoint {
    base: super::PciHeaderBase,
    header: EndpointHeader,
}

impl Endpoint {
    pub(crate) fn new(
        base: super::PciHeaderBase,
        bar_allocator: Option<&mut SimpleBarAllocator>,
    ) -> Self {
        let header = EndpointHeader::from_header(base.header(), &base.root)
            .expect("EndpointHeader::from_header failed");
        let mut s = Self { base, header };
        if let Some(alloc) = bar_allocator {
            s.realloc_bar(alloc).unwrap();
        }
        s
    }

    /// Classifies the endpoint from its PCI base and subclass codes.
    pub fn device_type(&self) -> DeviceType {
        let class_info = self.base.revision_and_class();
        DeviceType::from((class_info.base_class, class_info.sub_class))
    }

    /// Returns the decoded BAR in `slot`, if that slot is populated.
    ///
    /// Panics if `slot >= 6`.
    pub fn bar(&self, slot: u8) -> Option<Bar> {
        let bars = self.bars();
        assert!(slot < 6, "BAR index out of range");
        bars[slot as usize]
    }

    /// Returns the memory-mapped address range of BAR `slot`.
    ///
    /// Returns `None` when the slot is absent or holds an I/O BAR.
    pub fn bar_mmio(&self, slot: u8) -> Option<Range<usize>> {
        let bar = self.bar(slot)?;
        match bar {
            Bar::Memory32 { address, size, .. } => Some(address as _..(address + size) as _),
            Bar::Memory64 { address, size, .. } => Some(address as _..(address + size) as _),
            Bar::Io { .. } => None,
        }
    }

    fn _bar(&self, slot: u8) -> Option<Bar> {
        assert!(slot < 6, "BAR index out of range");
        self.header.bar(slot, self.access())
    }

    /// Writes `value` to BAR `slot`.
    ///
    /// Panics if `slot >= 6`; otherwise returns any BAR write error.
    pub fn set_bar(&mut self, slot: u8, value: usize) -> Result<(), BarWriteError> {
        assert!(slot < 6, "BAR index out of range");
        unsafe { self.header.write_bar(slot, &self.base.root, value) }
    }

    /// Decodes all six BAR slots, accounting for the upper half of 64-bit BARs.
    pub fn bars(&self) -> [Option<Bar>; 6] {
        let mut bars = [None; 6];
        let mut i = 0;
        while i < 6 {
            bars[i] = self._bar(i as u8);
            if let Some(Bar::Memory64 { .. }) = bars[i] {
                i += 1; // Skip the next BAR since it's part of this 64-bit BAR
            }
            i += 1;
        }
        bars
    }

    /// Returns the capability-list pointer register value.
    pub fn capabilities_pointer(&self) -> u16 {
        self.header.capability_pointer(self.access())
    }

    /// Walks and returns every PCI capability in the function's capability list.
    pub fn capabilities(&self) -> Vec<PciCapability> {
        self.header.capabilities(self.access()).collect()
    }

    /// Disables message-signaled delivery before a driver selects INTx.
    /// Returns whether either MSI or MSI-X was enabled by the previous owner.
    pub fn disable_message_signaled_interrupts(&mut self) -> bool {
        let mut was_enabled = false;
        for capability in self.capabilities() {
            match capability {
                PciCapability::Msi(msi) => {
                    was_enabled |= msi.is_enabled(self.access());
                    msi.set_enabled(false, self.access());
                }
                PciCapability::MsiX(mut msix) => {
                    was_enabled |= msix.enabled(self.access());
                    msix.set_enabled(false, self.access());
                }
                _ => {}
            }
        }
        was_enabled
    }

    /// Returns the endpoint's MSI-X capability, if present.
    pub fn msix_capability(&self) -> Option<pci_types::capability::MsixCapability> {
        self.capabilities().into_iter().find_map(|capability| {
            if let PciCapability::MsiX(msix) = capability {
                Some(msix)
            } else {
                None
            }
        })
    }

    /// Decodes and validates the MSI-X table location within its BAR.
    ///
    /// Returns [`MsixError::MissingCapability`] when MSI-X is absent,
    /// [`MsixError::InvalidTableBar`] when the table BAR is not memory-mapped,
    /// or [`MsixError::TableOutsideBar`] when the table does not fit.
    pub fn msix_table_info(&self) -> Result<MsixTableInfo, MsixError> {
        let capability = self.msix_capability().ok_or(MsixError::MissingCapability)?;
        let info = MsixTableInfo::from_capability(&capability);
        let bar = self.bar_mmio(info.bar).ok_or(MsixError::InvalidTableBar)?;
        info.table_range(bar)?;
        Ok(info)
    }

    /// Returns the absolute address range occupied by the MSI-X table.
    ///
    /// Fails with the same conditions as [`Endpoint::msix_table_info`].
    pub fn msix_table_range(&self) -> Result<Range<usize>, MsixError> {
        let capability = self.msix_capability().ok_or(MsixError::MissingCapability)?;
        let info = MsixTableInfo::from_capability(&capability);
        let bar = self.bar_mmio(info.bar).ok_or(MsixError::InvalidTableBar)?;
        info.table_range(bar)
    }

    /// Enables or disables MSI-X delivery in the endpoint capability.
    pub fn set_msix_enabled(&mut self, enabled: bool) -> Result<(), MsixError> {
        let mut capability = self.msix_capability().ok_or(MsixError::MissingCapability)?;
        capability.set_enabled(enabled, self.access());
        Ok(())
    }

    /// Reads the function mask before a caller temporarily stops MSI-X delivery.
    pub fn msix_function_mask(&self) -> Result<bool, MsixError> {
        let capability = self.msix_capability().ok_or(MsixError::MissingCapability)?;
        Ok(capability.function_mask(self.access()))
    }

    /// Sets or clears the MSI-X function mask.
    pub fn set_msix_function_mask(&mut self, mask: bool) -> Result<(), MsixError> {
        let mut capability = self.msix_capability().ok_or(MsixError::MissingCapability)?;
        capability.set_function_mask(mask, self.access());
        Ok(())
    }

    /// Returns the legacy interrupt pin field (`0` or `1..=4` for INTA-D).
    pub fn interrupt_pin(&self) -> u8 {
        self.header.interrupt(self.access()).0
    }

    /// Returns the legacy interrupt line field.
    pub fn interrupt_line(&self) -> u8 {
        self.header.interrupt(self.access()).1
    }

    /// Returns the subsystem device identifier.
    pub fn subsystem_id(&self) -> u16 {
        self.header.subsystem(self.access()).0
    }

    /// Returns the subsystem vendor identifier.
    pub fn subsystem_vendor_id(&self) -> u16 {
        self.header.subsystem(self.access()).1
    }

    /// Updates the interrupt pin field while preserving the interrupt line.
    pub fn set_interrupt_pin(&mut self, pin: u8) {
        self.header
            .update_interrupt(&self.base.root, |(_, line)| (pin, line));
    }

    /// Updates the interrupt line field while preserving the interrupt pin.
    pub fn set_interrupt_line(&mut self, line: u8) {
        self.header
            .update_interrupt(&self.base.root, |(pin, _)| (pin, line));
    }

    fn access(&self) -> &ConfigAccess {
        &self.base.root
    }

    fn realloc_bar(
        &mut self,
        allocator: &mut SimpleBarAllocator,
    ) -> Result<(), pci_types::BarWriteError> {
        // Disable IO/MEM before reprogramming BARs
        self.base.update_command(|mut cmd| {
            cmd.remove(CommandRegister::IO_ENABLE);
            cmd.remove(CommandRegister::MEMORY_ENABLE);
            cmd
        });
        for (i, bar) in self.bars().into_iter().enumerate() {
            if let Some(bar) = bar {
                match bar {
                    Bar::Memory32 {
                        address: _,
                        size,
                        prefetchable,
                    } => {
                        let addr = allocator.alloc_memory32(size, prefetchable).unwrap();
                        self.set_bar(i as _, addr as usize).unwrap();
                    }
                    Bar::Memory64 {
                        address: _,
                        size,
                        prefetchable,
                    } => {
                        let addr = allocator.alloc_memory64(size, prefetchable).unwrap();
                        self.set_bar(i as _, addr as usize).unwrap();
                    }
                    Bar::Io { port: _ } => {}
                }
            }
        }

        self.base.update_command(|mut cmd| {
            cmd.insert(CommandRegister::MEMORY_ENABLE | CommandRegister::IO_ENABLE);
            cmd
        });

        Ok(())
    }
}

impl Deref for Endpoint {
    type Target = super::PciHeaderBase;

    fn deref(&self) -> &Self::Target {
        &self.base
    }
}

impl DerefMut for Endpoint {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.base
    }
}

impl Debug for Endpoint {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Endpoint")
            .field("base", &self.base)
            .field("bars", &self.bars())
            .finish()
    }
}

impl Display for Endpoint {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let address = self.base.address();
        let class_info = self.base.revision_and_class();
        EndpointIdentity {
            segment: address.segment(),
            bus: address.bus(),
            device: address.device(),
            function: address.function(),
            device_type: self.device_type(),
            vendor_id: self.base.vendor_id(),
            device_id: self.base.device_id(),
            revision_id: class_info.revision_id,
            interface: class_info.interface,
        }
        .fmt(f)
    }
}

struct EndpointIdentity {
    segment: u16,
    bus: u8,
    device: u8,
    function: u8,
    device_type: DeviceType,
    vendor_id: u16,
    device_id: u16,
    revision_id: u8,
    interface: u8,
}

impl Display for EndpointIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let device_type = format!("{:?}", self.device_type);
        write!(
            f,
            "{:04x}:{:02x}:{:02x}.{} {:24} {:04x}:{:04x} (rev {:02x}, prog-if {:02x})",
            self.segment,
            self.bus,
            self.device,
            self.function,
            device_type,
            self.vendor_id,
            self.device_id,
            self.revision_id,
            self.interface,
        )
    }
}
