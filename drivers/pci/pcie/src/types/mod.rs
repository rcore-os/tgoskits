mod config;

pub use config::*;
pub use pci_types::{
    Bar, CommandRegister, PciAddress, StatusRegister, capability::PciCapability,
    device_type::DeviceType,
};

/// Primary, secondary, and subordinate bus numbers of a PCI bridge.
#[derive(Debug, Clone, Copy)]
pub struct BusNumber {
    /// Bus upstream of the bridge.
    pub primary: u8,
    /// First bus downstream of the bridge.
    pub secondary: u8,
    /// Highest bus number behind the bridge.
    pub subordinate: u8,
}
