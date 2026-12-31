use eth_intel::E1000;
use log::debug;
use pcie::CommandRegister;
use rdrive::probe::{
    OnProbeError,
    pci::{FnOnProbe, ProbePci},
};

use crate::{PciIrqRequirement, binding_info_from_pci, net::register_net};

const DRIVER_NAME: &str = "eth-intel-e1000";

crate::model_register!(
    name: "Intel E1000 PCI Network",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci {
        on_probe: probe as FnOnProbe
    }],
);

fn probe(mut probe: ProbePci<'_>) -> Result<(), OnProbeError> {
    let endpoint = probe.endpoint_mut();
    if !E1000::check_vid_did(endpoint.vendor_id(), endpoint.device_id()) {
        return Err(OnProbeError::NotMatch);
    }

    let address = endpoint.address();
    let Some(bar) = endpoint.bar_mmio(0) else {
        return Err(OnProbeError::other("E1000 BAR0 MMIO region missing"));
    };

    let binding = binding_info_from_pci(probe.info(), PciIrqRequirement::Required)?;
    let dma = crate::pci::device_dma(&probe, u64::MAX)?;

    probe.endpoint_mut().update_command(|mut cmd| {
        cmd.insert(CommandRegister::MEMORY_ENABLE | CommandRegister::BUS_MASTER_ENABLE);
        cmd
    });

    let dev = E1000::new(
        bar.start as u64,
        bar.count(),
        dma.clone(),
        axklib::mmio::op(),
    )
    .map_err(|err| OnProbeError::other(alloc::format!("failed to create e1000: {err:?}")))?;

    register_net(
        probe.into_platform_device(),
        DRIVER_NAME,
        dev,
        dma,
        binding,
        None,
    )?;
    debug!("intel e1000 PCI device registered successfully at {address}");
    Ok(())
}
