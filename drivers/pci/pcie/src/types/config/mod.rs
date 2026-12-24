use core::fmt::Debug;

mod card_bridge;
mod endpoint;
mod pci_bridge;
mod unknown;

pub use card_bridge::*;
pub use endpoint::Endpoint;
pub use pci_bridge::*;
use pci_types::{
    CommandRegister, ConfigRegionAccess, HeaderType, PciAddress, PciHeader, StatusRegister,
};
use rdif_pcie::ConfigAccess;
pub use unknown::*;

use crate::chip::PcieController;

/// Configuration-space classification decoded from the PCI header type.
#[derive(Debug)]
pub enum PciConfigSpace {
    /// Standard PCI-to-PCI bridge header.
    PciPciBridge(PciPciBridge),
    /// PCI endpoint header.
    Endpoint(Endpoint),
    /// PC Card/CardBus bridge header.
    CardBusBridge(CardBusBridge),
    /// Unknown or unsupported header type.
    Unknown(Unknown),
}

/// Common configuration-space access and identity for a PCI function.
pub struct PciHeaderBase {
    vid: u16,
    did: u16,
    root: ConfigAccess,
    header: PciHeader,
}

impl PciHeaderBase {
    pub(crate) fn new(root: &mut PcieController, address: PciAddress) -> Option<Self> {
        let root = root.config_access(address);
        let header = PciHeader::new(address);
        let (vid, did) = header.id(&root);
        if vid == 0xffff {
            return None;
        }

        Some(Self {
            vid,
            did,
            root,
            header,
        })
    }

    /// Returns a PCI header descriptor for this function's address.
    pub fn header(&self) -> PciHeader {
        PciHeader::new(self.address())
    }

    /// Returns the segment, bus, device, and function address.
    pub fn address(&self) -> PciAddress {
        self.header.address()
    }

    /// Returns the decoded PCI header type.
    pub fn header_type(&self) -> HeaderType {
        self.header.header_type(&self.root)
    }

    /// Returns whether function 0 advertises multiple functions.
    pub fn has_multiple_functions(&self) -> bool {
        self.header.has_multiple_functions(&self.root)
    }

    /// Reads, transforms, and writes the PCI command register using `f`.
    pub fn update_command<F>(&mut self, f: F)
    where
        F: FnOnce(CommandRegister) -> CommandRegister,
    {
        self.header.update_command(&self.root, f);
    }

    /// Returns the PCI status register value.
    pub fn status(&self) -> StatusRegister {
        self.header.status(&self.root)
    }

    /// Returns the PCI command register value.
    pub fn command(&self) -> CommandRegister {
        self.header.command(&self.root)
    }

    /// Returns the revision, class, subclass, and programming interface.
    pub fn revision_and_class(&self) -> RevisionAndClass {
        let (revision_id, base_class, sub_class, interface) =
            self.header.revision_and_class(&self.root);
        RevisionAndClass {
            revision_id,
            base_class,
            sub_class,
            interface,
        }
    }

    /// Returns the cached PCI vendor identifier.
    pub fn vendor_id(&self) -> u16 {
        self.vid
    }

    /// Returns the cached PCI device identifier.
    pub fn device_id(&self) -> u16 {
        self.did
    }

    /// Reads a 32-bit configuration dword at byte register `offset`.
    pub fn read(&self, offset: u16) -> u32 {
        unsafe { self.root.read(self.address(), offset) }
    }

    /// Writes a 32-bit configuration dword at byte register `offset`.
    pub fn write(&self, offset: u16, value: u32) {
        unsafe { self.root.write(self.address(), offset, value) }
    }
}

/// Decoded revision, class, subclass, and programming-interface bytes.
#[derive(Debug, Clone)]
pub struct RevisionAndClass {
    /// Revision identifier from the header.
    pub revision_id: u8,
    /// Base class code.
    pub base_class: u8,
    /// Subclass code within the base class.
    pub sub_class: u8,
    /// Programming interface byte.
    pub interface: u8,
}

impl Debug for PciHeaderBase {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PciHeaderBase")
            .field("address", &self.address())
            .field("vid", &format_args!("{:#06x}", self.vid))
            .field("did", &format_args!("{:#06x}", self.did))
            .field("command", &self.command())
            .field("status", &self.status())
            .field("has_multiple_functions", &self.has_multiple_functions())
            .field("revision_and_class", &self.revision_and_class())
            .finish()
    }
}
