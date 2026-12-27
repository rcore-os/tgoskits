use alloc::format;

use fdt_edit::Node;
use log::info;
use rdif_serial::SerialAddress;
#[cfg(all(feature = "acpi", target_arch = "x86_64"))]
use rdrive::probe::acpi::AcpiResourceAddress;
#[cfg(feature = "acpi")]
use rdrive::probe::acpi::{AcpiId, AcpiInfo, AcpiSerialAddressSpace, ProbeAcpi};
use rdrive::{
    probe::{OnProbeError, fdt::FdtInfo},
    register::ProbeFdt,
};
use some_serial::ns16550::{
    DwApbUart, MmioLayout, Ns16550, UartVariant,
    dw_apb::{DwApb, RK3588_UART_CLOCK, SG2002_UART_CLOCK},
};

#[cfg(all(feature = "acpi", target_arch = "x86_64"))]
use super::BindingIrq;
use super::{PlatformSerialDevice, erase_uart, serial_device_info};
#[cfg(feature = "acpi")]
use super::{ProbedUart, acpi_serial_device_info};

const STANDARD_COMPATIBLES: &[&str] = &["snps,dw-apb-uart", "ns16550a", "ns16550"];
const XSCALE_COMPATIBLES: &[&str] = &["spacemit,k1-uart", "spacemit,k3-uart", "intel,xscale-uart"];

#[cfg(feature = "acpi")]
const ACPI_NS16550_CLOCK: u32 = 1_843_200;
#[cfg(feature = "acpi")]
const ACPI_NS16550_REG_WIDTH: usize = 1;
#[cfg(all(feature = "acpi", target_arch = "x86_64"))]
const LEGACY_COM1_PORT: u16 = 0x3f8;
#[cfg(all(feature = "acpi", target_arch = "x86_64"))]
const LEGACY_COM1_ISA_IRQ: u8 = 4;

model_register!(
    name: "NS16550 serial",
    level: ProbeLevel::PreKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[
        ProbeKind::Fdt {
            compatibles: STANDARD_COMPATIBLES,
            on_probe: probe_standard
        },
        #[cfg(feature = "acpi")]
        ProbeKind::Acpi {
            ids: &[
                AcpiId {
                    hid: "PNP0501",
                    cids: &[],
                },
                AcpiId {
                    hid: "PNP0500",
                    cids: &[],
                },
            ],
            on_probe: probe_acpi
        },
        #[cfg(all(feature = "acpi", target_arch = "x86_64"))]
        ProbeKind::Acpi {
            ids: &[],
            on_probe: probe_legacy_com1
        },
    ],
);

model_register!(
    name: "XScale serial",
    // Clock providers can register during PostKernel probing.
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Fdt {
        compatibles: XSCALE_COMPATIBLES,
        on_probe: probe_xscale
    }],
);

#[cfg(all(feature = "acpi", target_arch = "x86_64"))]
fn probe_legacy_com1(probe: ProbeAcpi<'_>) -> Result<(), OnProbeError> {
    let route = probe
        .info()
        .root
        .routing()
        .resolve_isa_irq(LEGACY_COM1_ISA_IRQ)
        .ok_or_else(|| OnProbeError::other("legacy COM1 IRQ4 has no ACPI I/O APIC route"))?;
    let mut serial = erase_uart(Ns16550::new_port(LEGACY_COM1_PORT, ACPI_NS16550_CLOCK));
    let address = SerialAddress::Port(LEGACY_COM1_PORT);
    serial.hardware.initial_baudrate = spcr_baudrate(probe.info(), address);

    info!("Legacy x86 COM1 fallback registered successfully");
    probe.register_root_resource_device(
        AcpiResourceAddress::io(u64::from(LEGACY_COM1_PORT)),
        PlatformSerialDevice::new(
            serial,
            "legacy/com1".into(),
            Some(0),
            address,
            Some(BindingIrq::from(route)),
        ),
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UartModel {
    Standard,
    XScale,
    DwApb,
}

fn uart_model(node: &Node) -> Option<UartModel> {
    if node
        .compatibles()
        .any(|name| XSCALE_COMPATIBLES.contains(&name))
    {
        return Some(UartModel::XScale);
    }
    node.compatibles().find_map(|name| match name {
        "snps,dw-apb-uart" => Some(UartModel::DwApb),
        "ns16550a" | "ns16550" => Some(UartModel::Standard),
        _ => None,
    })
}

fn probe_standard(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let model = uart_model(probe.info().node.as_node()).ok_or(OnProbeError::NotMatch)?;
    if model == UartModel::XScale {
        return Err(OnProbeError::NotMatch);
    }
    probe_uart(probe, model)
}

fn probe_xscale(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    probe_uart(probe, UartModel::XScale)
}

#[derive(Debug, Eq, PartialEq)]
struct RegisterWindow {
    address: usize,
    size: usize,
}

impl RegisterWindow {
    fn new(base: u64, size: Option<u64>, offset: usize) -> Result<Self, OnProbeError> {
        let base = usize::try_from(base)
            .map_err(|_| OnProbeError::other("NS16550 MMIO address exceeds usize"))?;
        let size = size
            .map(usize::try_from)
            .transpose()
            .map_err(|_| OnProbeError::other("NS16550 MMIO size exceeds usize"))?
            .unwrap_or(0x1000);
        base.checked_add(size)
            .ok_or_else(|| OnProbeError::other("NS16550 MMIO range exceeds usize"))?;
        let size = size
            .checked_sub(offset)
            .ok_or_else(|| OnProbeError::other("NS16550 register offset exceeds resource"))?;
        // The whole resource fits and the offset is within it.
        Ok(Self {
            address: base + offset,
            size,
        })
    }

    fn validate_dw_apb(&self, shift: Option<u32>, width: Option<u32>) -> Result<(), OnProbeError> {
        // The DesignWare backend uses a four-byte stride and 32-bit accesses.
        if shift.is_some_and(|shift| shift != 2) || width.is_some_and(|width| width != 4) {
            return Err(OnProbeError::Unsupported("DW APB UART register layout"));
        }
        if self.address == 0 || !self.address.is_multiple_of(4) || self.size < DwApb::REGISTER_LEN {
            return Err(OnProbeError::other("invalid DW APB UART register window"));
        }
        Ok(())
    }
}

fn probe_uart(probe: ProbeFdt<'_>, model: UartModel) -> Result<(), OnProbeError> {
    let (info, plat_dev) = probe.into_parts();
    let node = info.node.as_node();
    let reg = info
        .node
        .regs()
        .into_iter()
        .next()
        .ok_or_else(|| OnProbeError::other(format!("[{}] has no reg", info.node.name())))?;
    let offset = uart_property(node, "reg-offset")?.unwrap_or(0) as usize;
    let window = RegisterWindow::new(reg.address, reg.size, offset)?;
    let clock = uart_clock_rate(&info, model)?;
    let baud_hint = uart_property(node, "current-speed")?.unwrap_or(0);
    let shift = uart_property(node, "reg-shift")?;
    let width = uart_property(node, "reg-io-width")?;
    let access_width = if model == UartModel::DwApb {
        4
    } else {
        width.unwrap_or(1)
    };
    validate_uart_byte_order(node, access_width)?;
    let RegisterWindow { address, size } = window;

    let mut serial = match model {
        UartModel::DwApb => {
            window.validate_dw_apb(shift, width)?;
            let base = crate::mmio::iomap(address, size)?;
            erase_uart(DwApbUart::new_raw(base, clock))
        }
        UartModel::Standard | UartModel::XScale => {
            let variant = match model {
                UartModel::XScale => UartVariant::XScale,
                _ => UartVariant::Standard,
            };
            let layout = uart_layout(variant, shift, width)?;
            layout
                .validate_window(address, size)
                .map_err(|error| OnProbeError::other(format!("invalid NS16550 window: {error}")))?;
            let base = crate::mmio::iomap(address, size)?;
            // SAFETY: iomap retains the validated register window; the runtime
            // gates access once the boot owner has stopped using the device.
            let raw = unsafe { Ns16550::new_mmio_with_layout(base, size, clock, layout, variant) }
                .map_err(|error| OnProbeError::other(format!("invalid NS16550 MMIO: {error}")))?;
            erase_uart(raw)
        }
    };
    serial.hardware.initial_baudrate = baud_hint;
    let device_info = serial_device_info(&info);
    info!(
        "NS16550 {} at {address:#x} registered successfully",
        info.node.name()
    );
    plat_dev.register(PlatformSerialDevice::new(
        serial,
        device_info.path,
        device_info.alias_index,
        SerialAddress::Mmio(address),
        device_info.irq,
    ));
    Ok(())
}

fn uart_layout(
    variant: UartVariant,
    shift: Option<u32>,
    width: Option<u32>,
) -> Result<MmioLayout, OnProbeError> {
    let layout = match (variant, shift, width) {
        // Preserve the previous spacing shorthand for standard nodes that
        // only provide reg-io-width. An explicit shift always wins for spacing.
        (UartVariant::Standard, None, Some(width)) => {
            MmioLayout::new(width as usize, width as usize)
        }
        _ => variant.mmio_layout(shift, width),
    };
    layout.map_err(|error| OnProbeError::other(format!("invalid NS16550 layout: {error}")))
}

fn uart_property(node: &Node, name: &str) -> Result<Option<u32>, OnProbeError> {
    node.get_property(name)
        .map(|property| {
            property.get_u32().ok_or_else(|| {
                OnProbeError::other(format!("invalid UART {name}: expected one cell"))
            })
        })
        .transpose()
}

fn validate_uart_byte_order(node: &Node, access_width: u32) -> Result<(), OnProbeError> {
    let foreign_order = if cfg!(target_endian = "little") {
        "big-endian"
    } else {
        "little-endian"
    };
    // Byte accesses are independent of endianness. Wider backends use native MMIO.
    if access_width > 1 && node.get_property(foreign_order).is_some() {
        return Err(OnProbeError::Unsupported(
            "non-native NS16550 register byte order",
        ));
    }
    Ok(())
}

fn uart_clock_rate(info: &FdtInfo<'_>, model: UartModel) -> Result<u32, OnProbeError> {
    let node = info.node.as_node();
    if let Some(rate) = uart_property(node, "clock-frequency")?.filter(|rate| *rate != 0) {
        return Ok(rate);
    }
    if let Some(clock) = info.find_optional_clock_line_by_name("core")? {
        match clock.rate() {
            Ok(rate) if rate != 0 => {
                return u32::try_from(rate)
                    .map_err(|_| OnProbeError::other("UART clock rate exceeds u32"));
            }
            Ok(_) => {}
            Err(error) => log::warn!("failed to read UART core clock rate: {error}"),
        }
    }
    let clocks = info.clocks()?;
    let core = clocks
        .iter()
        .find(|clock| clock.name.as_deref() == Some("core"))
        .or_else(|| match clocks.as_slice() {
            [clock] if clock.name.is_none() => Some(clock),
            _ => None,
        });
    let fixed = core
        .filter(|clock| clock.cells == 0)
        .and_then(|clock| info.get_by_phandle(clock.phandle))
        .map(|provider| provider.as_node())
        .filter(|node| node.compatibles().any(|name| name == "fixed-clock"));
    if let Some(provider) = fixed
        && let Some(rate) = uart_property(provider, "clock-frequency")?.filter(|rate| *rate != 0)
    {
        return Ok(rate);
    }
    Ok(match model {
        UartModel::Standard => 24_000_000,
        UartModel::XScale => 0, // Keep the firmware divisor when the rate is unknown.
        UartModel::DwApb
            if node
                .compatibles()
                .any(|name| name == "rockchip,rk3588-uart") =>
        {
            RK3588_UART_CLOCK
        }
        UartModel::DwApb => SG2002_UART_CLOCK,
    })
}

#[cfg(feature = "acpi")]
struct AcpiSerialResource {
    serial: ProbedUart,
    address: SerialAddress,
}

#[cfg(feature = "acpi")]
fn probe_acpi(probe: ProbeAcpi<'_>) -> Result<(), OnProbeError> {
    let info = probe.info();

    info!("Probing ACPI NS16550 serial device: {}", info.path);
    let mut resource = if let Some(resource) = acpi_io_serial(info)? {
        resource
    } else {
        acpi_mmio_serial(info)?
    };
    let device_info = acpi_serial_device_info(info);
    resource.serial.hardware.initial_baudrate = spcr_baudrate(info, resource.address);
    let plat_dev = probe.into_platform_device();

    info!(
        "ACPI NS16550 serial@{:#x} registered successfully",
        resource.address.base()
    );
    plat_dev.register(PlatformSerialDevice::new(
        resource.serial,
        device_info.path,
        device_info.alias_index,
        resource.address,
        device_info.irq,
    ));
    Ok(())
}

#[cfg(all(feature = "acpi", any(target_arch = "x86", target_arch = "x86_64")))]
fn acpi_io_serial(info: &AcpiInfo<'_>) -> Result<Option<AcpiSerialResource>, OnProbeError> {
    let Some(range) = info.io_ranges().first() else {
        return Ok(None);
    };
    let port = u16::try_from(range.base).map_err(|_| {
        OnProbeError::other(format!(
            "{} has invalid ACPI serial I/O base {:#x}",
            info.path, range.base
        ))
    })?;
    let raw = Ns16550::new_port(port, ACPI_NS16550_CLOCK);
    let serial = erase_uart(raw);
    Ok(Some(AcpiSerialResource {
        serial,
        address: SerialAddress::Port(port),
    }))
}

#[cfg(all(
    feature = "acpi",
    not(any(target_arch = "x86", target_arch = "x86_64"))
))]
fn acpi_io_serial(_info: &AcpiInfo<'_>) -> Result<Option<AcpiSerialResource>, OnProbeError> {
    Ok(None)
}

#[cfg(feature = "acpi")]
fn acpi_mmio_serial(info: &AcpiInfo<'_>) -> Result<AcpiSerialResource, OnProbeError> {
    let range = info.memory_ranges().first().ok_or_else(|| {
        OnProbeError::other(format!(
            "{} has no ACPI serial I/O port or MMIO resource",
            info.path
        ))
    })?;
    let paddr = usize::try_from(range.base).map_err(|_| {
        OnProbeError::other(format!(
            "{} has invalid ACPI serial MMIO base {:#x}",
            info.path, range.base
        ))
    })?;
    let mmio_size = usize::try_from(range.size).unwrap_or(0x1000).max(0x1000);
    let mmio_base = crate::mmio::iomap(paddr, mmio_size)?;
    let raw = Ns16550::new_mmio(mmio_base, ACPI_NS16550_CLOCK, ACPI_NS16550_REG_WIDTH);
    let serial = erase_uart(raw);
    Ok(AcpiSerialResource {
        serial,
        address: SerialAddress::Mmio(paddr),
    })
}

#[cfg(feature = "acpi")]
fn spcr_baudrate(info: &AcpiInfo<'_>, address: SerialAddress) -> u32 {
    let (space, base) = match address {
        SerialAddress::Mmio(base) => (AcpiSerialAddressSpace::Memory, base as u64),
        SerialAddress::Port(base) => (AcpiSerialAddressSpace::Io, u64::from(base)),
    };
    info.root
        .serial_console()
        .ok()
        .flatten()
        .filter(|console| console.address_space == space && console.registers.base == base)
        .and_then(|console| console.baud_rate)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use fdt_edit::Property;

    use super::*;

    #[test]
    fn register_window_accounts_for_offset_and_independent_stride() {
        let window = RegisterWindow::new(0x1000, Some(0x100), 0x20).unwrap();
        assert_eq!(
            window,
            RegisterWindow {
                address: 0x1020,
                size: 0xe0
            }
        );
        assert!(RegisterWindow::new(0x1000, Some(0x100), 0x101).is_err());
        assert!(RegisterWindow::new(usize::MAX as u64, Some(1), 0).is_err());
        let byte_access = uart_layout(UartVariant::Standard, Some(2), Some(1)).unwrap();
        let word_access = uart_layout(UartVariant::Standard, Some(2), Some(4)).unwrap();
        assert_eq!(word_access.required_len(), byte_access.required_len() + 3);
        assert_eq!(
            word_access,
            uart_layout(UartVariant::Standard, None, Some(4)).unwrap()
        );
        assert_eq!(
            word_access,
            uart_layout(UartVariant::XScale, Some(2), Some(4)).unwrap()
        );
        assert!(uart_layout(UartVariant::Standard, Some(2), Some(3)).is_err());
        assert!(
            word_access
                .validate_window(window.address, byte_access.required_len())
                .is_err()
        );
        assert!(
            RegisterWindow::new(0x1000, Some((DwApb::REGISTER_LEN - 1) as u64), 0)
                .unwrap()
                .validate_dw_apb(None, None)
                .is_err()
        );
    }

    #[test]
    fn wide_mmio_requires_the_native_register_byte_order() {
        let mut node = Node::new("serial@1000");
        let foreign_order = if cfg!(target_endian = "little") {
            "big-endian"
        } else {
            "little-endian"
        };
        assert!(validate_uart_byte_order(&node, 4).is_ok());
        node.set_property(Property::new(foreign_order, alloc::vec![]));
        assert!(validate_uart_byte_order(&node, 1).is_ok());
        assert!(validate_uart_byte_order(&node, 4).is_err());
    }

    #[test]
    fn compatibility_prefers_xscale_over_its_generic_fallback() {
        let mut node = Node::new("serial@1000");
        node.set_property(Property::new(
            "compatible",
            b"ns16550a\0spacemit,k3-uart\0".to_vec(),
        ));
        assert_eq!(uart_model(&node), Some(UartModel::XScale));
        node.set_property(Property::new(
            "compatible",
            b"snps,dw-apb-uart\0ns16550a\0".to_vec(),
        ));
        assert_eq!(uart_model(&node), Some(UartModel::DwApb));
        node.set_property(Property::new(
            "compatible",
            b"ns16550a\0snps,dw-apb-uart\0".to_vec(),
        ));
        assert_eq!(uart_model(&node), Some(UartModel::Standard));
        assert_eq!(uart_property(&node, "reg-io-width").unwrap(), None);
        node.set_property(Property::new("reg-io-width", alloc::vec![4]));
        assert!(uart_property(&node, "reg-io-width").is_err());
    }
}
