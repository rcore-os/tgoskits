//! PCI and MMIO bindings for device-scoped VirtIO socket queues.

use alloc::format;

use ax_virtio_vsock::{Device, Negotiated};
use dma_api::DeviceDma;
use rdrive::{PlatformDevice, probe::OnProbeError};
use virtio_drivers::transport::{DeviceType, Transport};

use super::RegisterGate;
use crate::{
    PciIrqRequirement, binding_info_from_fdt, binding_info_from_pci,
    binding_resolver::{VirtioAddressing, bind_virtio_mmio_dma},
    vsock::register_vsock_with_info,
};

crate::model_register!(
    name: "VirtIO Socket",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci {
        on_probe: probe_pci,
    }],
);

fn probe_pci(mut probe: rdrive::probe::pci::ProbePci<'_>) -> Result<(), OnProbeError> {
    let (transport, intx) =
        crate::pci::take_virtio_intx_transport(probe.endpoint_mut(), DeviceType::Socket)?;
    let info = probe.info();
    let binding = binding_info_from_pci(info, PciIrqRequirement::Required)?;
    let device = open(transport, Some(intx), |platform| {
        if platform {
            return crate::pci::device_dma(&probe, u64::MAX);
        }
        if info.iommu.is_some() || !info.dma_coherent {
            return Err(OnProbeError::other(
                "virtio-socket requires coherent guest RAM without ACCESS_PLATFORM",
            ));
        }
        super::bind_guest_dma("virtio-socket")
    })?;
    register_vsock_with_info(probe.into_platform_device(), device, binding)?;
    log::info!("registered virtio socket device with mandatory IRQ binding");
    Ok(())
}

pub(super) fn register_fdt_transport<T: Transport + Send + 'static>(
    info: &rdrive::register::FdtInfo<'_>,
    platform_device: PlatformDevice,
    transport: T,
) -> Result<(), OnProbeError> {
    let binding = binding_info_from_fdt(info)?;
    let legacy = transport.requires_legacy_layout();
    let device = open(transport, None, |platform| {
        let addressing = if platform || legacy {
            VirtioAddressing::Platform
        } else {
            VirtioAddressing::GuestPhysical
        };
        bind_virtio_mmio_dma(info, addressing)
    })?;
    register_vsock_with_info(platform_device, device, binding)
}

fn open<T: Transport + Send + 'static>(
    transport: T,
    mut intx: Option<crate::pci::VirtioPciIntxControl>,
    bind: impl FnOnce(bool) -> Result<DeviceDma, OnProbeError>,
) -> Result<Device<RegisterGate<T>>, OnProbeError> {
    let failure =
        |error| OnProbeError::other(format!("failed to initialize virtio-socket: {error:?}"));
    let negotiated = Negotiated::new(transport, super::wait_for_reset).map_err(failure)?;
    let dma = bind(negotiated.access_platform())?;
    negotiated
        .start(&dma, move |enabled| {
            if let Some(intx) = &mut intx {
                if enabled {
                    intx.enable()
                } else {
                    intx.disable()
                }
            } else {
                true
            }
        })
        .map_err(failure)
}
