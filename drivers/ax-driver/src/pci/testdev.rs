//! QEMU IOMMU test device discovery for the ArceOS integration test.

use ax_sync::RawSpinLock;
use pcie::CommandRegister;
use rdrive::probe::{
    OnProbeError,
    pci::{PciAddress, ProbePci},
};

static TESTDEV: RawSpinLock<Option<(PciAddress, usize)>> = RawSpinLock::new(None);

crate::model_register!(
    name: "QEMU IOMMU test device",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci { on_probe: probe }],
);

fn probe(mut probe: ProbePci<'_>) -> Result<(), OnProbeError> {
    let endpoint = probe.endpoint();
    if endpoint.vendor_id() != 0x1b36 || endpoint.device_id() != 0x0005 {
        return Err(OnProbeError::NotMatch);
    }
    let info = probe.info();
    if info.iommu.is_none() {
        return Err(OnProbeError::other(
            "QEMU IOMMU test device has no firmware IOMMU route",
        ));
    }
    let bar = endpoint
        .bar_mmio(0)
        .ok_or_else(|| OnProbeError::other("QEMU IOMMU test device has no BAR0"))?;
    // The requester must resolve its DMA backing from its own firmware route
    // before the function is allowed to master the bus.
    let _dma = super::device_dma(&probe, u64::MAX)?;
    probe.endpoint_mut().update_command(|mut cmd| {
        cmd.insert(CommandRegister::MEMORY_ENABLE | CommandRegister::BUS_MASTER_ENABLE);
        cmd
    });
    *TESTDEV.lock() = Some((info.address, bar.start));
    Ok(())
}

pub fn iommu_testdev_endpoint() -> Option<(PciAddress, usize)> {
    *TESTDEV.lock()
}
