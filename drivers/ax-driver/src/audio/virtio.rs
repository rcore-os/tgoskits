//! Modern VirtIO-Sound PCI registration with a legacy INTx binding.
use alloc::format;

use rdrive::probe::{OnProbeError, pci::ProbePci};
use virtio_drivers::transport::DeviceType;
use virtio_snd::VirtioSound;

use super::{PlatformDeviceAudio, locking::PlatformAudioLocks};
use crate::{PciIrqRequirement, binding_info_from_pci, virtio::VirtIoHalImpl};

crate::model_register!(
    name: "VirtIO Sound",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci { on_probe: probe_pci }],
);

fn probe_pci(mut probe: ProbePci<'_>) -> Result<(), OnProbeError> {
    let endpoint = probe.endpoint();
    // VirtIO-Sound has only the modern device ID (0x1040 + device type 25).
    if endpoint.vendor_id() != 0x1af4 || endpoint.device_id() != 0x1059 {
        return Err(OnProbeError::NotMatch);
    }
    let info = probe.info();
    let binding = binding_info_from_pci(info, PciIrqRequirement::Required)?;
    // The shared VirtIO HAL uses direct DMA without cache maintenance.
    if !info.dma_coherent || info.iommu.is_some() {
        return Err(OnProbeError::other(
            "VirtIO Sound requires direct and coherent PCI DMA",
        ));
    }
    let endpoint = probe.endpoint_mut();
    let bars = super::pci::probe_memory_bars(endpoint)?;
    super::pci::select_intx(endpoint)?;
    let (bdf, config) = crate::pci::take_virtio_pci_endpoint(endpoint, DeviceType::Sound)?;
    // SAFETY: The sequenced PCI probe has taken the matched function and the
    // retained config access is exclusive to this driver. BAR sizing ran with
    // decoding disabled and restored the assigned ranges. ioremap uses device
    // memory attributes. The platform checked direct and coherent PCI DMA.
    let device = unsafe {
        VirtioSound::<VirtIoHalImpl, PlatformAudioLocks>::new_pci(
            config,
            bdf,
            bars,
            axklib::mmio::ioremap,
            axklib::time::monotonic_nanos,
        )
    }
    .map_err(|error| OnProbeError::other(format!("VirtIO Sound at {bdf}: {error}")))?;
    log::info!("registered VirtIO Sound with PCI INTx at {bdf}");
    probe.into_platform_device().register_audio(device, binding);
    Ok(())
}
