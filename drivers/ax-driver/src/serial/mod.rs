use alloc::{boxed::Box, string::String, vec::Vec};

use fdt_edit::Fdt;
use log::warn;
use rdif_serial::{
    SerialAddress, SerialParts, SplitUart, UartEmergencyTx, UartInfo, UartIrq, UartPort,
    UartRegisterGate,
};
#[cfg(not(target_arch = "riscv32"))]
use rdrive::probe::acpi::AcpiInfo;
use rdrive::{Device, DeviceId, DriverGeneric, register::FdtInfo};

mod ns16550;
mod pl011;
mod rockchip_fiq;

#[cfg(not(target_arch = "riscv32"))]
use crate::binding_info_from_acpi;
use crate::{BindingInfo, BindingIrq, Error, binding_info_from_fdt};

struct ErasedSerialParts {
    port: Box<dyn UartPort>,
    irq: Box<dyn UartIrq>,
    register_gate: Box<UartRegisterGate<dyn UartEmergencyTx>>,
}

struct ProbedUart {
    hardware: UartInfo,
    parts: ErasedSerialParts,
}

struct PlatformSerialDevice {
    name: String,
    firmware_path: String,
    alias_index: Option<usize>,
    address: SerialAddress,
    initial_baudrate: u32,
    irq: Option<BindingIrq>,
    parts: Option<ErasedSerialParts>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
/// Identity, firmware metadata, and interrupt binding of a serial device.
pub struct SerialDeviceInfo {
    /// Driver-visible serial device name.
    pub name: String,
    /// Stable rdrive device identifier.
    pub device_id: DeviceId,
    /// Firmware path (FDT node path or ACPI namespace path) used for discovery.
    pub firmware_path: String,
    /// Optional numeric index parsed from an FDT `serialN` alias.
    pub alias_index: Option<usize>,
    /// Physical register base or I/O port number, as reported to existing callers.
    pub paddr: usize,
    /// Address space and canonical register base used by the runtime driver.
    pub address: SerialAddress,
    /// Firmware or configuration baud hint, or zero when unspecified.
    pub initial_baudrate: u32,
    /// Resolved legacy or deferred interrupt binding, when the device has one.
    pub irq: Option<BindingIrq>,
}

/// Owned split UART capability taken from a registered serial device.
pub struct SerialDevice {
    /// Discovery and firmware metadata for the device.
    pub info: SerialDeviceInfo,
    /// UART control and data port interface.
    pub port: Box<dyn UartPort>,
    /// Interrupt enable, disable, and acknowledgement interface.
    pub irq: Box<dyn UartIrq>,
    /// Gate coordinating normal port access with emergency transmit access.
    pub register_gate: Box<UartRegisterGate<dyn UartEmergencyTx>>,
}

impl PlatformSerialDevice {
    fn new(
        probe: ProbedUart,
        firmware_path: String,
        alias_index: Option<usize>,
        address: SerialAddress,
        irq: Option<BindingIrq>,
    ) -> Self {
        Self {
            name: probe.hardware.name.into(),
            firmware_path,
            alias_index,
            address,
            initial_baudrate: probe.hardware.initial_baudrate,
            irq,
            parts: Some(probe.parts),
        }
    }
}

impl DriverGeneric for PlatformSerialDevice {
    fn name(&self) -> &str {
        &self.name
    }
}

fn erase_uart(raw: impl SplitUart) -> ProbedUart {
    let hardware = raw.runtime_info();
    let SerialParts {
        control,
        irq,
        emergency_tx,
    } = raw.split();
    let register_gate: Box<UartRegisterGate<dyn UartEmergencyTx>> =
        Box::new(UartRegisterGate::new(emergency_tx));
    ProbedUart {
        hardware,
        parts: ErasedSerialParts {
            port: Box::new(control),
            irq: Box::new(irq),
            register_gate,
        },
    }
}

impl TryFrom<Device<PlatformSerialDevice>> for SerialDevice {
    type Error = Error;

    fn try_from(base: Device<PlatformSerialDevice>) -> Result<Self, Self::Error> {
        let device_id = base.descriptor().device_id();
        let mut dev = base.lock().map_err(|_| Error::DeviceBusy)?;
        let parts = dev.parts.take().ok_or(Error::DeviceAlreadyTaken)?;
        Ok(Self {
            info: SerialDeviceInfo {
                name: dev.name.clone(),
                device_id,
                firmware_path: dev.firmware_path.clone(),
                alias_index: dev.alias_index,
                paddr: dev.address.base(),
                address: dev.address,
                initial_baudrate: dev.initial_baudrate,
                irq: dev.irq.clone(),
            },
            port: parts.port,
            irq: parts.irq,
            register_gate: parts.register_gate,
        })
    }
}

/// Takes all available serial devices from the rdrive registry.
///
/// Returns an empty vector before rdrive initialization. Devices that cannot
/// be locked or were already taken are skipped with a warning; previously
/// returned devices are never returned again.
pub fn take_serial_devices() -> Vec<SerialDevice> {
    if !rdrive::is_initialized() {
        warn!("rdrive is not initialized; no serial devices available");
        return Vec::new();
    }

    rdrive::get_list::<PlatformSerialDevice>()
        .into_iter()
        .filter_map(|dev| match SerialDevice::try_from(dev) {
            Ok(serial) => Some(serial),
            Err(err) => {
                warn!("failed to take serial device: {err:?}");
                None
            }
        })
        .collect()
}

struct SerialFirmwareInfo {
    path: String,
    alias_index: Option<usize>,
    irq: Option<BindingIrq>,
}

fn serial_device_info(info: &FdtInfo<'_>) -> SerialFirmwareInfo {
    let path = info.node.path();
    let alias_index = rdrive::with_fdt(|fdt| serial_alias_index(fdt, &path)).flatten();
    let irq = serial_binding_info(info, &path).irq_cloned();
    SerialFirmwareInfo {
        path,
        alias_index,
        irq,
    }
}

#[cfg(not(target_arch = "riscv32"))]
fn acpi_serial_device_info(info: &AcpiInfo<'_>) -> SerialFirmwareInfo {
    let binding_info = acpi_serial_binding_info(info);
    let irq = binding_info.irq_cloned();
    SerialFirmwareInfo {
        path: info.path.into(),
        alias_index: None,
        irq,
    }
}

fn serial_binding_info(info: &FdtInfo<'_>, fdt_path: &str) -> BindingInfo {
    binding_info_from_fdt(info).unwrap_or_else(|err| {
        warn!("failed to resolve serial IRQ for {fdt_path}: {err:?}");
        BindingInfo::empty()
    })
}

#[cfg(not(target_arch = "riscv32"))]
fn acpi_serial_binding_info(info: &AcpiInfo<'_>) -> BindingInfo {
    binding_info_from_acpi(info).unwrap_or_else(|err| {
        warn!(
            "failed to resolve ACPI serial IRQ for {}: {err:?}",
            info.path
        );
        BindingInfo::empty()
    })
}

fn serial_alias_index(fdt: &Fdt, node_path: &str) -> Option<usize> {
    let aliases = fdt.get_by_path("/aliases")?;
    aliases
        .as_node()
        .properties()
        .iter()
        .filter_map(|prop| {
            let index = prop.name().strip_prefix("serial")?.parse::<usize>().ok()?;
            let path = prop.as_str()?;
            (path == node_path).then_some(index)
        })
        .next()
}

fn prop_u32(node: &fdt_edit::Node, name: &str) -> Option<u32> {
    node.get_property(name).and_then(|prop| prop.get_u32())
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use fdt_edit::{Fdt, Node, Property};

    use super::*;

    #[test]
    fn resolves_serial_alias_index_by_node_path() {
        let fdt = minimal_serial_alias_fdt();

        assert_eq!(serial_alias_index(&fdt, "/soc/uart@1000"), Some(0));
        assert_eq!(serial_alias_index(&fdt, "/soc/uart@2000"), Some(2));
        assert_eq!(serial_alias_index(&fdt, "/soc/uart@3000"), None);
    }

    fn minimal_serial_alias_fdt() -> Fdt {
        minimal_serial_alias_fdt_with_root_compatible(&[])
    }

    fn minimal_serial_alias_fdt_with_root_compatible(compatibles: &[&str]) -> Fdt {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        if !compatibles.is_empty() {
            fdt.node_mut(root)
                .unwrap()
                .set_property(prop_strs("compatible", compatibles));
        }
        let aliases = fdt.add_node(root, Node::new("aliases"));
        fdt.node_mut(aliases)
            .unwrap()
            .set_property(prop_str("serial0", "/soc/uart@1000"));
        fdt.node_mut(aliases)
            .unwrap()
            .set_property(prop_str("serial2", "/soc/uart@2000"));

        let soc = fdt.add_node(root, Node::new("soc"));
        fdt.add_node(soc, Node::new("uart@1000"));
        fdt.add_node(soc, Node::new("uart@2000"));
        fdt
    }

    fn prop_str(name: &str, value: &str) -> Property {
        let mut data = Vec::new();
        data.extend_from_slice(value.as_bytes());
        data.push(0);
        Property::new(name, data)
    }

    fn prop_strs(name: &str, values: &[&str]) -> Property {
        let mut data = Vec::new();
        for value in values {
            data.extend_from_slice(value.as_bytes());
            data.push(0);
        }
        Property::new(name, data)
    }
}
