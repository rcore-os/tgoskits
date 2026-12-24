//! PCI HDA registration using the platform's existing MMIO and DMA capabilities.
use alloc::format;
use core::time::Duration;

use intel_hda::{Clock, Controller, MappedHdaIo, identify};
use rdrive::probe::{OnProbeError, pci::ProbePci};

use super::PlatformDeviceAudio;
use crate::{PciIrqRequirement, binding_info_from_pci};

struct PlatformClock;
impl Clock for PlatformClock {
    fn delay_us(&mut self, micros: u32) {
        axklib::time::busy_wait(Duration::from_micros(u64::from(micros)));
    }
    fn now_ns(&self) -> u64 {
        axklib::time::monotonic_nanos()
    }

    fn with_playback_dma_commit<T>(&self, commit: impl FnOnce() -> T) -> T {
        let _guard = ax_sync::PreemptIrqSaveGuard::new();
        commit()
    }
}

crate::model_register!(
    name: "Intel HDA audio",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci { on_probe: probe_pci }],
);

fn probe_pci(mut probe: ProbePci<'_>) -> Result<(), OnProbeError> {
    let endpoint = probe.endpoint();
    let class = endpoint.revision_and_class();
    let Some(device) = identify(
        endpoint.vendor_id(),
        endpoint.device_id(),
        class.base_class,
        class.sub_class,
        class.interface,
    ) else {
        return Err(OnProbeError::NotMatch);
    };
    let info = probe.info();
    let binding = binding_info_from_pci(info, PciIrqRequirement::Required)?;
    if !info.dma_coherent {
        return Err(OnProbeError::other("HDA requires coherent PCI DMA"));
    }
    let dma = crate::pci::device_dma(&probe, u64::MAX)?;
    let (base, size) = super::pci::probe_memory_bars(probe.endpoint_mut())?[0]
        .ok_or_else(|| OnProbeError::other("HDA BAR0 missing"))?;
    let base =
        usize::try_from(base).map_err(|_| OnProbeError::other("HDA BAR address overflow"))?;
    let size = usize::try_from(size).map_err(|_| OnProbeError::other("HDA BAR size overflow"))?;
    let mmio = axklib::mmio::ioremap(base.into(), size)
        .map_err(|error| OnProbeError::other(format!("HDA mapping failed: {error}")))?;
    super::pci::select_intx(probe.endpoint_mut())?;
    let mut endpoint = probe.take_endpoint();
    // SAFETY: PCI enumeration transferred this supported HDA function to this
    // driver. The device mapping covers its assigned BAR0, and MappedHdaIo
    // owns it and performs the required register accesses. The coherent DMA
    // capability belongs to this function. HDA reset and stop readbacks grant
    // ownership of the DMA memory, and an unconfirmed stop retains it. PCI
    // bus mastering remains disabled until the controller confirms reset.
    let controller = unsafe {
        Controller::new(MappedHdaIo::new(mmio, PlatformClock), device, dma, || {
            super::pci::set_bus_master(&mut endpoint, true)
        })
    }
    .map_err(|error| {
        super::pci::set_bus_master(&mut endpoint, false);
        OnProbeError::other(format!("HDA initialization failed: {error}"))
    })?;
    // The initialized controller has all INTCTL sources masked. The runtime
    // installs its action before starting a stream and unmasking its source.
    super::pci::unmask_intx(&mut endpoint);
    log::info!(
        "registered HDA audio with PCI INTx at {}",
        probe.info().address
    );
    probe
        .into_platform_device()
        .register_audio(controller, binding);
    Ok(())
}
