//! Probe and binding adapter for the portable VirtIO socket frontend.

use alloc::format;
#[cfg(feature = "pci")]
use alloc::sync::Arc;

#[cfg(feature = "pci")]
use ax_sync::RawSpinLock;
use ax_virtio_transport::Device;
#[cfg(feature = "pci")]
use ax_virtio_transport::DeviceType;
use ax_virtio_vsock::TaskIrqMask;
use dma_api::DeviceDma;
#[cfg(feature = "pci")]
use rdif_vsock::VsockError;
use rdrive::{PlatformDevice, probe::OnProbeError};

use crate::{BindingInfo, binding_info_from_fdt, vsock::PlatformDeviceVsock};
#[cfg(feature = "pci")]
use crate::{PciIrqRequirement, binding_info_from_pci};

#[cfg(feature = "pci")]
crate::model_register!(
    name: "VirtIO Socket",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci {
        on_probe: probe_pci,
    }],
);

#[cfg(feature = "pci")]
fn probe_pci(mut probe: rdrive::probe::pci::ProbePci<'_>) -> Result<(), OnProbeError> {
    if crate::pci::virtio_endpoint_type(probe.endpoint()) != Some(DeviceType::Socket) {
        return Err(OnProbeError::NotMatch);
    }
    let info = probe.info();
    let binding = binding_info_from_pci(info, PciIrqRequirement::Required)?;
    let dma = super::require_direct_coherent_pci_dma(&probe, "virtio-socket")?;
    let device =
        crate::pci::take_virtio_transport_masked(probe.endpoint_mut(), DeviceType::Socket)?;
    let intx = crate::pci::virtio_intx_control(info.address)?;
    register_transport_with_info(
        probe.into_platform_device(),
        device,
        binding,
        dma,
        Some(intx_mask(intx)),
    )
}

/// Registers the FDT socket device with its mandatory IRQ and DMA binding.
pub fn register_fdt_transport(
    info: &rdrive::register::FdtInfo<'_>,
    platform_device: PlatformDevice,
    device: Device,
) -> Result<(), OnProbeError> {
    let dma = super::require_direct_coherent_fdt_dma(info, "virtio-socket")?;
    register_transport_with_info(
        platform_device,
        device,
        binding_info_from_fdt(info)?,
        dma,
        None,
    )
}

fn register_transport_with_info(
    platform_device: PlatformDevice,
    device: Device,
    binding: BindingInfo,
    dma: DeviceDma,
    mask: Option<TaskIrqMask>,
) -> Result<(), OnProbeError> {
    if binding.irq_sources().len() != 1 {
        return Err(OnProbeError::other(
            "virtio-socket requires exactly one IRQ binding",
        ));
    }
    // SAFETY: probe resolved this device's coherent identity DMA window. The
    // runtime owns the masked IRQ route and installs a non-reentrant callback.
    let vsock =
        unsafe { ax_virtio_vsock::VirtIoVsock::new(device, dma, mask) }.map_err(|error| {
            OnProbeError::other(format!("failed to initialize virtio-socket: {error:?}"))
        })?;
    platform_device.register_vsock_with_info(vsock, binding)?;
    log::info!("registered virtio socket device with mandatory IRQ binding");
    Ok(())
}

#[cfg(feature = "pci")]
fn intx_mask(control: crate::pci::VirtioPciIntxControl) -> TaskIrqMask {
    // The sole PCI handle is shared only by task-side activation and device
    // fault/teardown. The hard IRQ endpoint can never reach this lock.
    let route = RawSpinLock::new((control, IntxState::Masked));
    Arc::new(move |masked| {
        let mut route = route.lock_irqsave();
        match (masked, route.1) {
            (false, IntxState::Stopping | IntxState::Stopped) => {
                return Err(VsockError::NotAvailable);
            }
            (false, IntxState::Enabled) | (true, IntxState::Stopped) => return Ok(()),
            _ => {}
        }
        // A failed readback may still have changed the command bit. Do not
        // attempt to arm again, but allow later cleanup to retry masking.
        route.1 = IntxState::Stopping;
        let result = route.0.set_masked(masked);
        if result.is_ok() {
            route.1 = if masked {
                IntxState::Stopped
            } else {
                IntxState::Enabled
            };
        }
        drop(route);
        result.map_err(|error| {
            log::error!("virtio-socket: PCI INTx mask={masked} failed: {error}");
            VsockError::NotAvailable
        })
    })
}

#[cfg(feature = "pci")]
#[derive(Clone, Copy)]
enum IntxState {
    Masked,
    Enabled,
    Stopping,
    Stopped,
}
