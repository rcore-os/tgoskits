//! FDT-only RV32 stub for the ACPI probe surface.

use alloc::vec::Vec;

use crate::{
    DeviceId,
    error::DriverError,
    probe::{OnProbeError, ProbeError},
    register::DriverRegister,
};

#[derive(Clone, Copy)]
pub struct AcpiRoot;

impl AcpiRoot {
    pub const fn new(_rsdp: usize, _phys_to_virt: fn(usize) -> *mut u8) -> Self {
        Self
    }

    pub const fn identity(_rsdp: usize) -> Self {
        Self
    }
}

impl core::fmt::Debug for AcpiRoot {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("AcpiRoot(rv32-stub)")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum AcpiResourceAddressSpace {
    #[default]
    Memory,
    Io,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct AcpiResourceAddress {
    pub space: AcpiResourceAddressSpace,
    pub base: u64,
}

impl AcpiResourceAddress {
    pub const fn memory(base: u64) -> Self {
        Self {
            space: AcpiResourceAddressSpace::Memory,
            base,
        }
    }

    pub const fn io(base: u64) -> Self {
        Self {
            space: AcpiResourceAddressSpace::Io,
            base,
        }
    }
}

#[derive(Debug)]
pub struct System;

impl System {
    pub fn path_to_device_id(&self, _path: &str) -> Option<DeviceId> {
        None
    }

    pub fn resource_address_to_device_id(&self, _address: AcpiResourceAddress) -> Option<DeviceId> {
        None
    }

    pub fn spcr_console_device_id(&self) -> Option<DeviceId> {
        None
    }
}

pub fn check_root(_root: AcpiRoot) -> Result<(), DriverError> {
    Err(DriverError::Unsupported("ACPI on RV32"))
}

pub fn init(_root: AcpiRoot) -> Result<(), DriverError> {
    Err(DriverError::Unsupported("ACPI on RV32"))
}

pub fn init_without_aml(_root: AcpiRoot) -> Result<(), DriverError> {
    Err(DriverError::Unsupported("ACPI on RV32"))
}

pub(crate) fn try_probe_register(
    _register: &DriverRegister,
) -> Option<Result<Vec<Result<(), OnProbeError>>, ProbeError>> {
    None
}

pub(crate) fn try_system() -> Option<&'static System> {
    None
}

pub fn with_acpi<T>(_f: impl FnOnce(&System) -> T) -> Option<T> {
    None
}

pub fn spcr_console_device_id() -> Option<DeviceId> {
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcpiId {
    pub hid: &'static str,
    pub cids: &'static [&'static str],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcpiResourceRange {
    pub base: u64,
    pub size: u64,
}

pub use rdif_base::irq::{AcpiGsiController, AcpiGsiRoute, AcpiIrqPolarity, AcpiIrqTrigger};

pub struct AcpiInfo<'a> {
    pub path: &'a str,
    pub irq_route: Option<AcpiGsiRoute>,
}

impl AcpiInfo<'_> {
    pub const fn irq_route(&self) -> Option<AcpiGsiRoute> {
        self.irq_route
    }

    pub fn hid(&self) -> Option<&str> {
        None
    }

    pub fn cids(&self) -> &[alloc::string::String] {
        &[]
    }

    pub fn memory_ranges(&self) -> &[AcpiResourceRange] {
        &[]
    }

    pub fn io_ranges(&self) -> &[AcpiResourceRange] {
        &[]
    }

    pub fn irq_routes(&self) -> &[AcpiGsiRoute] {
        &[]
    }

    pub fn dma_coherent(&self) -> Option<bool> {
        None
    }
}

pub struct ProbeAcpi<'a> {
    info: AcpiInfo<'a>,
    platform: crate::PlatformDevice,
}

impl<'a> ProbeAcpi<'a> {
    pub const fn info(&self) -> &AcpiInfo<'a> {
        &self.info
    }

    pub fn device_id(&self) -> DeviceId {
        self.platform.descriptor().device_id()
    }

    pub fn into_platform_device(self) -> crate::PlatformDevice {
        self.platform
    }

    pub fn into_parts(self) -> (AcpiInfo<'a>, crate::PlatformDevice) {
        (self.info, self.platform)
    }
}

pub type FnOnProbe = for<'a> fn(ProbeAcpi<'a>) -> Result<(), OnProbeError>;
