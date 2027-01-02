//! Single FDT registration for the enabled VirtIO MMIO frontends.

use rdrive::{probe::OnProbeError, register::ProbeFdt};

use super::{DeviceType, probe_fdt_mmio_device};

crate::model_register!(
    name: "VirtIO MMIO",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Fdt {
        compatibles: &["virtio,mmio"],
        on_probe: probe_fdt
    }],
);

fn probe_fdt(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (info, platform_device) = probe.into_parts();
    // SAFETY: The probe exclusively owns this node. Only the matched
    // frontend below can take the mapping and publish device queues.
    let (device_type, transport) = unsafe { probe_fdt_mmio_device(&info)? };
    match device_type {
        #[cfg(feature = "virtio-blk")]
        DeviceType::Block => {
            // SAFETY: The transport and registration target are from the same
            // exclusively claimed node. Only this driver can publish queues.
            unsafe { super::block::register_fdt_transport(&info, platform_device, transport) }
        }
        #[cfg(feature = "virtio-net")]
        DeviceType::Network => {
            super::net::register_fdt_transport(&info, platform_device, transport)
        }
        #[cfg(feature = "virtio-socket")]
        DeviceType::Socket => {
            super::vsock::register_fdt_transport(&info, platform_device, transport)
        }
        #[cfg(feature = "virtio-gpu-base")]
        DeviceType::GPU => {
            super::display::register_fdt_transport(&info, platform_device, transport)
        }
        #[cfg(feature = "virtio-input")]
        DeviceType::Input => {
            super::input::register_fdt_transport(&info, platform_device, transport)
        }
        _ => Err(OnProbeError::NotMatch),
    }
}
