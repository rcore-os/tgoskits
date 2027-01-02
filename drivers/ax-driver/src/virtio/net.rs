//! Platform discovery and DMA binding for the portable VirtIO network frontend.

use alloc::{boxed::Box, format};

use ax_virtio_net::{DmaAddressing, InitError, NetLocks, TaskMutex, VirtioNet};
use ax_virtio_transport::{Device, DeviceType};
use rd_net::NetError;
use rdrive::{PlatformDevice, probe::OnProbeError};

use crate::{binding_info_from_fdt, net::PlatformDeviceNet};

crate::model_register!(
    name: "VirtIO Net",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci { on_probe: probe_pci }],
);

fn probe_pci(mut probe: rdrive::probe::pci::ProbePci<'_>) -> Result<(), OnProbeError> {
    if crate::pci::virtio::virtio_endpoint_type(probe.endpoint()) != Some(DeviceType::Network) {
        return Err(OnProbeError::NotMatch);
    }
    let info = probe.info();
    let binding = crate::binding_info_from_pci(info, crate::PciIrqRequirement::Required)?;
    let device = crate::pci::virtio::take_virtio_net_transport(probe.endpoint_mut())?;
    let address = info.address;
    let mut intx = crate::pci::virtio_intx_control(address)?;
    let irq_mask = Box::new(move |masked| {
        intx.set_masked(masked).map_err(|error| {
            log::error!("virtio-net PCI {address}: INTx mask={masked} failed: {error}");
            NetError::IrqUnavailable
        })
    });
    let bind = |addressing| {
        if addressing == DmaAddressing::Platform {
            return crate::pci::device_dma(&probe, u64::MAX);
        }
        if info.iommu.is_some() || !info.dma_coherent {
            return Err(OnProbeError::other(
                "virtio-net requires coherent guest RAM without ACCESS_PLATFORM",
            ));
        }
        super::bind_guest_dma("virtio-net")
    };
    // SAFETY: the PCI function, mask and requester all belong to this
    // probe. The untranslated route rejects conflicting firmware domains.
    let (net, dma) = unsafe { VirtioNet::<PlatformNetLocks>::new(device, Some(irq_mask), bind) }
        .map_err(probe_error)?;
    probe
        .into_platform_device()
        .register_net_with_info("virtio-net", net, dma, binding)
}

/// Registers a VirtIO network transport discovered from an FDT node.
///
/// The FDT node supplies the interrupt binding and the DMA addressing, which
/// the shared VirtIO MMIO resolver turns into the requester the device uses.
/// At least one wired IRQ source is required.
///
/// # Errors
///
/// Returns [`OnProbeError`] if the network device cannot be initialized, the
/// FDT interrupt binding cannot be resolved, or the DMA binding is refused.
pub(super) fn register_fdt_transport(
    info: &rdrive::register::FdtInfo<'_>,
    plat_dev: PlatformDevice,
    device: Device,
) -> Result<(), OnProbeError> {
    let binding = binding_info_from_fdt(info)?;
    if binding.irq_sources().is_empty() {
        return Err(OnProbeError::other("virtio-net requires a wired IRQ"));
    }
    use crate::binding_resolver::{VirtioAddressing, bind_virtio_mmio_dma};
    let legacy = device.legacy();
    let bind = |addressing| {
        let addressing = if addressing == DmaAddressing::Platform || legacy {
            VirtioAddressing::Platform
        } else {
            VirtioAddressing::GuestPhysical
        };
        bind_virtio_mmio_dma(info, addressing)
    };
    // SAFETY: this probe owns the FDT node that supplied the MMIO mapping.
    // The resolver binds that node using the negotiated addressing mode.
    let (net, dma) =
        unsafe { VirtioNet::<PlatformNetLocks>::new(device, None, bind) }.map_err(probe_error)?;
    plat_dev.register_net_with_info("virtio-net", net, dma, binding)
}

fn probe_error(error: InitError<OnProbeError>) -> OnProbeError {
    match error {
        InitError::Virtio(error) => {
            OnProbeError::other(format!("virtio-net initialization: {error:?}"))
        }
        InitError::DmaBinding(error) => error,
    }
}

struct PlatformNetLocks;

impl NetLocks for PlatformNetLocks {
    type Mutex<T: Send + 'static> = PlatformTaskMutex<T>;
}

struct PlatformTaskMutex<T>(ax_sync::Mutex<T>);

impl<T: Send + 'static> TaskMutex<T> for PlatformTaskMutex<T> {
    type Guard<'a> = ax_sync::MutexGuard<'a, T>;

    fn new(value: T) -> Self {
        Self(ax_sync::Mutex::new_initialized(value))
    }

    fn lock(&self) -> Self::Guard<'_> {
        self.0.lock()
    }
}
