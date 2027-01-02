//! Modern VirtIO-Sound PCI registration with a legacy INTx binding.

use alloc::format;

use ax_virtio_transport::DeviceType;
use rdrive::probe::{OnProbeError, pci::ProbePci};
use virtio_snd::{Error, VirtioSound};

use super::{PlatformDeviceAudio, locking::PlatformAudioLocks};
use crate::{PciIrqRequirement, binding_info_from_pci};

// A sound-only build still needs the root bridge to enumerate its PCI endpoint.
const _: () = assert!(crate::pci::has_pci_endpoint_drivers());

crate::model_register!(
    name: "VirtIO Sound",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci { on_probe: probe_pci }],
);

fn probe_pci(mut probe: ProbePci<'_>) -> Result<(), OnProbeError> {
    let endpoint = probe.endpoint();
    // VirtIO-Sound has no transitional PCI device ID.
    if endpoint.device_id() != 0x1059
        || crate::pci::virtio::virtio_endpoint_type(endpoint) != Some(DeviceType::Sound)
    {
        return Err(OnProbeError::NotMatch);
    }
    let info = probe.info();
    let binding = binding_info_from_pci(info, PciIrqRequirement::Required)?;
    let dma = crate::virtio::require_direct_coherent_pci_dma(&probe, "VirtIO Sound")?;
    let transport =
        crate::pci::take_virtio_transport_masked(probe.endpoint_mut(), DeviceType::Sound)?;
    let mut intx = crate::pci::virtio_intx_control(info.address)?;
    // SAFETY: The PCI handoff retains the exact function with INTx masked. The
    // DMA binding is coherent and identity-mapped for that function. The audio
    // runtime installs its IRQ action before configure unmasks INTx.
    let device = unsafe {
        VirtioSound::<PlatformAudioLocks>::new(
            transport,
            dma,
            move |masked| {
                intx.set_masked(masked).map_err(|error| {
                    log::error!("VirtIO Sound INTx at {}: {error:?}", info.address);
                    Error::Device
                })
            },
            axklib::time::monotonic_nanos,
        )
    }
    .map_err(|error| OnProbeError::other(format!("VirtIO Sound at {}: {error}", info.address)))?;
    log::info!("registered VirtIO Sound with PCI INTx at {}", info.address);
    probe.into_platform_device().register_audio(device, binding);
    Ok(())
}
