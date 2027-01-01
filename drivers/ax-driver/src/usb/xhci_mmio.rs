extern crate alloc;

use alloc::format;

use log::info;
use rdrive::{probe::OnProbeError, register::ProbeFdt};

use super::{ProbeFdtUsbHost, usb_runtime};

const DRIVER_NAME: &str = "usb-xhci-mmio";

crate::model_register!(
    name: "USB xHCI MMIO",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Fdt {
        compatibles: &["generic-xhci", "xhci-platform"],
        on_probe: probe
    }],
);

fn probe(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let node_name = probe.info().node.name();
    let base_reg = probe
        .info()
        .node
        .regs()
        .into_iter()
        .next()
        .ok_or_else(|| OnProbeError::other(alloc::format!("[{}] has no reg", node_name)))?;

    let mmio_size = base_reg.size.unwrap_or(0x1000) as usize;
    let mmio = crate::mmio::iomap(base_reg.address as usize, mmio_size)?;

    // `Xhci::new` reads `HCCPARAMS1.AC64` and narrows to 32-bit when required.
    let dma = crate::fdt_device_dma(probe.info(), dma_api::DmaConstraints::new(u64::MAX))?;
    let host = crab_usb::USBHost::new_xhci(mmio, dma, usb_runtime())
        .map_err(|err| {
            OnProbeError::other(format!(
                "failed to create xHCI host for [{}]: {err}",
                node_name
            ))
        })?;

    let irq = probe.register_usb_host(DRIVER_NAME, host)?;
    info!(
        "xHCI MMIO host registered successfully for {} with irq {:?}",
        node_name, irq
    );
    Ok(())
}
