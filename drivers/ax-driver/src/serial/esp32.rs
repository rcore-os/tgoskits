//! ESP32-S31 UART registration.

use alloc::format;

use log::info;
use rdif_serial::SerialAddress;
use rdrive::{
    probe::{OnProbeError, fdt::FdtInfo},
    register::ProbeFdt,
};
use some_serial::esp32::EspUart;

use super::{PlatformSerialDevice, erase_uart, serial_device_info};

const COMPATIBLES: &[&str] = &["esp,esp32s3-uart"];
const DEFAULT_CLOCK_HZ: u32 = 40_000_000;
const DEFAULT_WINDOW: usize = 0x1000;

model_register!(
    name: "ESP32 UART",
    level: ProbeLevel::PreKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Fdt {
        compatibles: COMPATIBLES,
        on_probe: probe_esp32
    }],
);

fn node_u32(info: &FdtInfo<'_>, name: &str) -> Result<Option<u32>, OnProbeError> {
    info.node
        .as_node()
        .get_property(name)
        .map(|property| {
            property.get_u32().ok_or_else(|| {
                OnProbeError::other(format!("invalid ESP32 UART {name}: expected one cell"))
            })
        })
        .transpose()
}

fn probe_esp32(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (info, plat_dev) = probe.into_parts();
    let reg = info
        .node
        .regs()
        .into_iter()
        .next()
        .ok_or_else(|| OnProbeError::other(format!("[{}] has no reg", info.node.name())))?;
    let address = usize::try_from(reg.address)
        .map_err(|_| OnProbeError::other("ESP32 UART MMIO address exceeds usize"))?;
    let size = reg
        .size
        .map(usize::try_from)
        .transpose()
        .map_err(|_| OnProbeError::other("ESP32 UART MMIO size exceeds usize"))?
        .unwrap_or(DEFAULT_WINDOW);
    let clock = node_u32(&info, "clock-frequency")?.unwrap_or(DEFAULT_CLOCK_HZ);
    let baud_hint = node_u32(&info, "current-speed")?.unwrap_or(0);

    let base = crate::mmio::iomap(address, size)?;
    let mut serial = erase_uart(EspUart::new(base.as_ptr() as usize, clock));
    serial.hardware.initial_baudrate = baud_hint;
    let device_info = serial_device_info(&info);
    // CLIC external inputs are not routed yet; the serial runtime polls the
    // receiver instead of registering the FDT interrupt.
    info!(
        "ESP32 UART {} at {address:#x} registered (polling)",
        info.node.name()
    );
    plat_dev.register(PlatformSerialDevice::new(
        serial,
        device_info.path,
        device_info.alias_index,
        SerialAddress::Mmio(address),
        None,
    ));
    Ok(())
}
