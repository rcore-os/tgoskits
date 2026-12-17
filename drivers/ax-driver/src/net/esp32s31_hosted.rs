//! ESP32-S31 ESP-Hosted Wi-Fi platform probe.

use alloc::format;

use esp32s31_hosted::{EspHostedDevice, EspHostedOptions};
use irq_framework::{HwIrq, IrqDomainId, IrqId};
use log::info;
use rd_net::NetIrqSourceId;
use rdrive::{
    probe::{OnProbeError, fdt::ProbeFdt},
    register::ProbeKind,
};

use crate::net::PlatformDeviceNet;

const SHM_SIZE: usize = 0xd000;
const DOORBELL_SIZE: usize = 8;
const CLIC_INPUT_MIN: u32 = 16;
const CLIC_INPUT_MAX: u32 = 48;
const INTMATRIX_WORDS: u32 = 0x800 / 4;
const CPU_LOCAL_IRQ_DOMAIN: IrqDomainId = IrqDomainId(u16::MAX);
const IRQ_TYPE_LEVEL_HIGH: u32 = 4;

crate::model_register!(
    name: "ESP32-S31 ESP-Hosted WiFi",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Fdt {
        compatibles: &["esp,esp32s31-hosted-shm", "espressif,esp32s31-wifi"],
        on_probe: probe,
    }],
);

fn probe(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (info, plat_dev) = probe.into_parts();
    let (clic_input, matrix_source) = parse_interrupts(&info)?;
    info!(
        "[wifi] ESP-Hosted node={} clic_input={} matrix_source={}",
        info.node.name(),
        clic_input,
        matrix_source
    );

    let mut regs = info.node.regs().into_iter();
    let shm_reg = regs
        .next()
        .ok_or_else(|| OnProbeError::other("[wifi] missing shared-memory reg"))?;
    let doorbell_reg = regs
        .next()
        .ok_or_else(|| OnProbeError::other("[wifi] missing doorbell reg"))?;
    let shm_base = usize::try_from(shm_reg.address)
        .map_err(|_| OnProbeError::other("[wifi] shared-memory address does not fit usize"))?;
    let shm_size = shm_reg
        .size
        .map(usize::try_from)
        .transpose()
        .map_err(|_| OnProbeError::other("[wifi] shared-memory size does not fit usize"))?
        .unwrap_or(SHM_SIZE);
    let doorbell_base = usize::try_from(doorbell_reg.address)
        .map_err(|_| OnProbeError::other("[wifi] doorbell address does not fit usize"))?;
    let doorbell_size = doorbell_reg
        .size
        .map(usize::try_from)
        .transpose()
        .map_err(|_| OnProbeError::other("[wifi] doorbell size does not fit usize"))?
        .unwrap_or(DOORBELL_SIZE);
    if shm_size < SHM_SIZE || doorbell_size < DOORBELL_SIZE {
        return Err(OnProbeError::other(format!(
            "[wifi] short reg windows shm={shm_size:#x} doorbell={doorbell_size:#x}"
        )));
    }

    let shm = crate::mmio::iomap(shm_base, shm_size)?;
    let doorbell = crate::mmio::iomap(doorbell_base, doorbell_size)?;
    let irq_source = NetIrqSourceId::new(0);
    let options = EspHostedOptions::new(
        shm.as_ptr() as usize,
        doorbell.as_ptr() as usize,
        irq_source,
    );
    let wifi = EspHostedDevice::new(options)
        .map_err(|error| OnProbeError::other(alloc::format!("[wifi] probe failed: {error}")))?;

    let irq = IrqId::new(CPU_LOCAL_IRQ_DOMAIN, HwIrq(clic_input));
    let binding = crate::BindingInfo::with_irq_sources([(0, crate::BindingIrq::Id(irq))]);
    let dma = axklib::dma::device(dma_api::DmaDeviceInfo::new(
        dma_api::DmaDomainId::Direct,
        crate::binding_resolver::dma_coherency_from_fdt(&info),
        dma_api::DmaConstraints::new(u64::MAX),
    ));
    plat_dev.register_net_with_info("wlan0", wifi, dma, binding)?;
    info!("[wifi] wlan0 device registered");
    Ok(())
}

fn parse_interrupts(info: &rdrive::register::FdtInfo<'_>) -> Result<(u32, u32), OnProbeError> {
    let property = info
        .node
        .as_node()
        .get_property("interrupts")
        .ok_or_else(|| {
            OnProbeError::other(format!("[wifi] {} has no interrupts", info.node.name()))
        })?;
    let mut cells = property.get_u32_iter();
    let clic_input = cells
        .next()
        .ok_or_else(|| OnProbeError::other("[wifi] missing CLIC input cell"))?;
    let matrix_source = cells
        .next()
        .ok_or_else(|| OnProbeError::other("[wifi] missing interrupt-matrix source cell"))?;
    if !(CLIC_INPUT_MIN..CLIC_INPUT_MAX).contains(&clic_input) {
        return Err(OnProbeError::other(format!(
            "[wifi] CLIC input {clic_input} is outside {CLIC_INPUT_MIN}..{CLIC_INPUT_MAX}"
        )));
    }
    if matrix_source >= INTMATRIX_WORDS {
        return Err(OnProbeError::other(format!(
            "[wifi] interrupt-matrix source {matrix_source} is out of range"
        )));
    }
    if let Some(trigger) = cells.next()
        && trigger != IRQ_TYPE_LEVEL_HIGH
    {
        return Err(OnProbeError::other(format!(
            "[wifi] unsupported interrupt trigger {trigger}"
        )));
    }
    Ok((clic_input, matrix_source))
}
