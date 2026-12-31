extern crate alloc;

use alloc::format;

use log::{info, warn};
use nvme_driver::{Config, Nvme, NvmeBlockDriver, NvmeIntxSource};
use pcie::{CommandRegister, DeviceType, Endpoint};
use rdrive::probe::{
    OnProbeError,
    pci::{FnOnProbe, ProbePci},
};

use crate::{
    PciIrqRequirement,
    block::{PlatformDeviceBlock, ProbePciBlock},
    pci::PciIrqLease,
};

/// Stable name used for NVMe driver registrations and diagnostics.
pub const DEVICE_NAME: &str = "nvme";
const DEFAULT_PAGE_SIZE: usize = 0x1000;
const MAX_MSIX_VECTORS: u16 = 65;

crate::model_register!(
    name: "NVMe",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci {
        on_probe: probe_pci as FnOnProbe,
    }],
);

fn probe_pci(mut probe: ProbePci<'_>) -> Result<(), OnProbeError> {
    if probe.endpoint().device_type() != DeviceType::NvmeController {
        return Err(OnProbeError::NotMatch);
    }

    let Some(bar) = probe.endpoint().bar_mmio(0) else {
        return Err(OnProbeError::other("NVMe BAR0 MMIO missing"));
    };

    let address = probe.endpoint().address();
    info!(
        "NVMe PCI endpoint {address}: BAR0={:#x}..{:#x}, int_pin={}, int_line={}",
        bar.start,
        bar.end,
        probe.endpoint().interrupt_pin(),
        probe.endpoint().interrupt_line()
    );

    let msix_result = {
        let vector_count = probe
            .endpoint()
            .msix_table_info()
            .map(|table| table.entries.min(MAX_MSIX_VECTORS))
            .map_err(|_| OnProbeError::Unsupported("NVMe MSI-X table is unavailable"))
            .and_then(|count| {
                if count < 2 {
                    Err(OnProbeError::Unsupported(
                        "NVMe MSI-X needs admin and I/O vectors",
                    ))
                } else {
                    Ok(count)
                }
            });
        vector_count.and_then(|vector_count| {
            let info = probe.info();
            let endpoint = probe.endpoint_mut();
            PciIrqLease::allocate(endpoint, info, vector_count)
        })
    };
    match msix_result {
        Ok(msix) => {
            let vector_count = register_msix_block(probe, bar, msix)?;
            info!("NVMe block device registered at {address} with {vector_count} MSI-X vectors");
            return Ok(());
        }
        Err(OnProbeError::Unsupported(reason)) => {
            info!("NVMe PCI endpoint {address} MSI-X unavailable ({reason}); using legacy INTx")
        }
        Err(err) => {
            warn!("NVMe PCI endpoint {address} MSI-X setup failed: {err}; using legacy INTx")
        }
    }

    let dma = crate::pci::device_dma(&probe, u64::MAX)?;
    let direct_dma = dma.info().domain() == dma_api::DmaDomainId::Direct;
    probe.endpoint_mut().update_command(|mut cmd| {
        cmd.insert(CommandRegister::MEMORY_ENABLE | CommandRegister::BUS_MASTER_ENABLE);
        cmd.remove(CommandRegister::INTERRUPT_DISABLE);
        cmd
    });

    let nvme = Nvme::new(
        bar.start,
        bar.count().max(1),
        dma,
        axklib::mmio::op(),
        Config::intx(DEFAULT_PAGE_SIZE),
    )
    .map_err(|err| OnProbeError::other(format!("failed to initialize NVMe: {err:?}")))?;
    let intx_source = PciNvmeIntxSource {
        endpoint: probe.take_endpoint(),
    };
    let driver = NvmeBlockDriver::from_nvme(nvme).with_intx_source(intx_source);
    // Only this probe assembles the concrete PCI status source, Klib MMIO
    // and direct Klib DMA. MSI-X leases and IOMMU providers stay conservative.
    let irq = if direct_dma {
        let controller = DirectIntxNvme {
            driver,
            device_id: probe.device_id(),
        };
        probe.register_block(controller, PciIrqRequirement::Required)?
    } else {
        probe.register_block(driver, PciIrqRequirement::Required)?
    };
    info!("NVMe block device registered at {address} with irq={irq:?}");
    Ok(())
}

fn register_msix_block(
    mut probe: ProbePci<'_>,
    bar: core::ops::Range<usize>,
    irq_lease: PciIrqLease,
) -> Result<usize, OnProbeError> {
    let vectors = irq_lease.vector_indices();
    let vector_count = vectors.len();

    let dma = crate::pci::device_dma(&probe, u64::MAX)?;
    probe.endpoint_mut().update_command(|mut cmd| {
        cmd.insert(
            CommandRegister::MEMORY_ENABLE
                | CommandRegister::BUS_MASTER_ENABLE
                | CommandRegister::INTERRUPT_DISABLE,
        );
        cmd
    });

    let config = Config::msix(DEFAULT_PAGE_SIZE, vectors)
        .map_err(|err| OnProbeError::other(format!("invalid NVMe MSI-X layout: {err:?}")))?;
    let nvme = Nvme::new(
        bar.start,
        bar.count().max(1),
        dma,
        axklib::mmio::op(),
        config,
    )
    .map_err(|err| OnProbeError::other(format!("failed to initialize NVMe: {err:?}")))?;
    let driver = NvmeBlockDriver::from_nvme(nvme);

    let (_, _, plat_dev) = probe.into_parts();
    let _legacy_irq = plat_dev.register_irq_bound_block(driver, irq_lease);
    Ok(vector_count)
}

struct PciNvmeIntxSource {
    endpoint: Endpoint,
}

impl NvmeIntxSource for PciNvmeIntxSource {
    fn is_asserted(&self) -> bool {
        self.endpoint.status().interrupt_status()
    }
}

// Private to the physical probe: no constructor accepts a caller's controller,
// IRQ lease, MMIO provider or DMA provider.
struct DirectIntxNvme {
    driver: NvmeBlockDriver,
    device_id: rdrive::DeviceId,
}

impl rdif_block::DriverGeneric for DirectIntxNvme {
    fn name(&self) -> &str {
        self.driver.name()
    }

    fn raw_any(&self) -> Option<&dyn core::any::Any> {
        self.driver.raw_any()
    }

    // Do not expose the inner controller for replacement through Any:
    // its MMIO/DMA/IRQ provider proof must hold for the registered lifetime.
}

impl rdif_block::BlockController for DirectIntxNvme {
    fn device_info(&self) -> rdif_block::DeviceInfo {
        self.driver.device_info()
    }

    fn handoff_device_id(&self) -> Option<u64> {
        // No MSI lease or translation domain outlives this controller. The
        // NVMe state machine masks INTx and waits for CSTS.RDY to clear.
        Some(self.device_id.into())
    }

    fn max_io_queues(&self) -> usize {
        self.driver.max_io_queues()
    }

    fn advance(
        &mut self,
        event: rdif_block::ControllerEvent,
    ) -> Result<rdif_block::ControllerUpdate, rdif_block::BlkError> {
        self.driver.advance(event)
    }
}
