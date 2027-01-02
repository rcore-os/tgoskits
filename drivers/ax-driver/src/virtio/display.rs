//! VirtIO GPU discovery, DMA preparation and IRQ endpoint ownership.

extern crate alloc;

use alloc::{boxed::Box, format, string::ToString};
use core::num::NonZeroUsize;

use ax_virtio_transport::{Device, DeviceType};
use dma_api::{DeviceDma, DmaMapping};
use rdif_display::transaction;
use rdrive::{PlatformDevice, probe::OnProbeError};
use virtio_gpu::{
    VirtIoGpu,
    render::{BusIdentity, GpuIrqEndpoint, PciIdentity, RenderDevice, VirtIoGpuDevice},
};

use crate::{
    BindingInfo, PciIrqRequirement, binding_info_from_pci,
    display::{GraphicsOwner, PlatformDeviceGraphics},
};

struct VirtioGraphics {
    // Drop the interrupt mask owner before tearing down the transport.
    intx: Option<crate::pci::VirtioPciIntxControl>,
    device: VirtIoGpuDevice,
}

impl rdrive::DriverGeneric for VirtioGraphics {
    fn name(&self) -> &str {
        rdrive::DriverGeneric::name(&self.device)
    }
}

impl GraphicsOwner for VirtioGraphics {
    fn gpu(&mut self) -> Option<&mut dyn RenderDevice> {
        Some(&mut self.device)
    }

    fn take_irq_endpoint(&mut self) -> Option<Box<dyn GpuIrqEndpoint>> {
        self.device.take_irq_endpoint()
    }

    fn select_native_display(&mut self) -> Result<(), transaction::DisplayError> {
        self.device.enable_transaction_display().map(|_| ())
    }

    fn native_display(&mut self) -> Option<&mut dyn transaction::DisplayController> {
        if self.device.transaction_display_selected() {
            Some(&mut self.device)
        } else {
            None
        }
    }

    fn render_image_view(
        &mut self,
        buffer: virtio_gpu::render::BufferHandle,
        layout: &transaction::ImageLayout,
    ) -> Result<transaction::DisplayImageId, transaction::DisplayError> {
        self.device.display_image_from_resource(buffer, layout)
    }

    fn native_display_work_pending(&self) -> bool {
        self.device.display_has_deferred_work()
    }

    fn allocate_display_mapping(
        &self,
        len: NonZeroUsize,
        align: usize,
    ) -> Result<DmaMapping, transaction::DisplayError> {
        self.device.allocate_display_mapping(len, align)
    }

    unsafe fn import_display_mapping(
        &self,
        backing: DmaMapping,
    ) -> Result<DmaMapping, transaction::DisplayError> {
        // SAFETY: the caller verified access by this same registered owner.
        unsafe { self.device.import_display_mapping(backing) }
    }

    fn request_native_display_stop(&mut self) {
        if self.device.transaction_display_selected() {
            drop(self.intx.take());
            // Native selection cannot be undone on this owner.
            let _ = self.device.request_display_stop();
        }
    }

    fn native_display_stopped(&self) -> bool {
        self.device.display_stop_confirmed()
    }

    fn enable_irq_source(&mut self) {
        if let Some(intx) = self.intx.as_mut() {
            intx.enable();
        }
    }

    fn try_stop_dma(&mut self) -> bool {
        // Disabling this source does not disable another PCI device's action
        // on the shared line. MMIO IRQ handlers can still ack during reset.
        drop(self.intx.take());
        self.device.try_stop_dma().is_ok()
    }
}

crate::model_register!(
    name: "VirtIO GPU",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci { on_probe: probe_pci }],
);

fn probe_pci(mut probe: rdrive::probe::pci::ProbePci<'_>) -> Result<(), OnProbeError> {
    let endpoint = probe.endpoint();
    if crate::pci::virtio::virtio_endpoint_type(endpoint) != Some(DeviceType::GPU) {
        return Err(OnProbeError::NotMatch);
    }
    let class = endpoint.revision_and_class();
    let bus = BusIdentity::Pci(PciIdentity {
        vendor: endpoint.vendor_id(),
        device: endpoint.device_id(),
        subsystem_vendor: endpoint.subsystem_vendor_id(),
        subsystem_device: endpoint.subsystem_id(),
        revision: class.revision_id,
        class: (u32::from(class.base_class) << 16)
            | (u32::from(class.sub_class) << 8)
            | u32::from(class.interface),
    });
    // The hostmem shared-memory region (VIRTIO_GPU_SHM_ID_HOST_VISIBLE) backs
    // mappable blob resources; absent on plain 2D devices, in which case the
    // 3D face degrades to "no mappable blobs".
    let pci_info = probe.info();
    let info = binding_info_from_pci(pci_info, PciIrqRequirement::Optional)?;
    let dma = super::require_direct_coherent_pci_dma(&probe, "VirtIO GPU")?;
    // Sizing PCI BARs writes config space. VirtIO does not otherwise
    // identify the physical scanout, so revoke before touching the BARs.
    if !crate::display::claim_native_display(None) {
        return Err(OnProbeError::other(
            "firmware display owns the boot aperture",
        ));
    }
    let taken = crate::pci::virtio::take_virtio_gpu_transport(probe.endpoint_mut())?;
    register_transport_prepared(
        probe.into_platform_device(),
        taken.transport,
        taken.shm,
        info,
        dma,
        bus,
        Some(taken.intx),
    )
}

pub(super) fn register_fdt_transport(
    info: &rdrive::register::FdtInfo<'_>,
    platform: PlatformDevice,
    device: Device,
) -> Result<(), OnProbeError> {
    let dma = super::require_direct_coherent_fdt_dma(info, "virtio-gpu")?;
    let binding = crate::binding_info_from_fdt(info)?;
    register_transport_with_info(platform, device, binding, dma)
}

/// Registers a VirtIO GPU transport without firmware IRQ metadata.
///
/// The platform supplies the DMA binding. No shared host-memory region
/// is attached, and the resulting display is published under the `virtio-gpu`
/// platform bus identity.
///
/// # Errors
///
/// Returns [`OnProbeError`] if the VirtIO GPU cannot be initialized or its
/// outputs cannot be enumerated.
pub fn register_transport(
    platform: PlatformDevice,
    device: Device,
    dma: DeviceDma,
) -> Result<(), OnProbeError> {
    register_transport_prepared(
        platform,
        device,
        None,
        BindingInfo::empty(),
        dma,
        BusIdentity::Platform {
            name: "virtio-gpu".to_string(),
            compatible: Some("virtio,mmio".to_string()),
        },
        None,
    )
}

/// Registers a VirtIO GPU transport with explicit interrupt and DMA metadata.
///
/// No shared host-memory region is attached; use the PCI probe path when
/// host-visible blob memory must be discovered from the endpoint capability.
///
/// # Errors
///
/// Returns [`OnProbeError`] if the VirtIO GPU cannot be initialized or its
/// outputs cannot be enumerated.
pub fn register_transport_with_info(
    platform: PlatformDevice,
    device: Device,
    info: BindingInfo,
    dma: DeviceDma,
) -> Result<(), OnProbeError> {
    register_transport_prepared(
        platform,
        device,
        None,
        info,
        dma,
        BusIdentity::Platform {
            name: "virtio-gpu".to_string(),
            compatible: Some("virtio,mmio".to_string()),
        },
        None,
    )
}

fn register_transport_prepared(
    platform: PlatformDevice,
    device: Device,
    shm: Option<crate::pci::VirtioShmRegion>,
    info: BindingInfo,
    dma: DeviceDma,
    bus: BusIdentity,
    intx: Option<crate::pci::VirtioPciIntxControl>,
) -> Result<(), OnProbeError> {
    if !matches!(bus, BusIdentity::Pci(_)) && !crate::display::claim_native_display(None) {
        return Err(OnProbeError::other(
            "firmware display owns the boot aperture",
        ));
    }
    // The monotonic clock bounds the driver's blocking waits (`wait_fence`,
    // teardown drains), so a stalled host unwedges the holder of the GPU lock
    // with a typed timeout instead of spinning forever.
    // Queue 0 and queue 1 share the transport's queue IRQ bit; the hard
    // IRQ acknowledges it once and defers drainage to the task owner.
    // Leave PCI INTx masked until the runtime installs its shared handler.
    // These checks establish transport availability, not backend semantics.
    let mut raw = VirtIoGpu::new(
        device,
        axklib::time::monotonic_nanos,
        cfg!(feature = "virtio-gpu-cursor") && info.irq().is_some(),
        || Ok(dma),
    )
    .map_err(|error| OnProbeError::other(format!("virtio-gpu init: {error:?}")))?;
    let dma = raw.dma().clone();
    if let Some(region) = shm {
        log::info!(
            "virtio-gpu: hostmem region phys={:#x} len={:#x}",
            region.phys,
            region.length
        );
        raw.attach_hostmem(virtio_gpu::HostMemRegion {
            phys_base: region.phys,
            length: region.length,
        });
    }
    let mut identity = VirtIoGpuDevice::virtual_identity();
    identity.bus = bus;
    identity.modalias = Some("platform:virtio-gpu".to_string());
    let count = raw.output_count();
    let device = VirtIoGpuDevice::new(raw, identity)
        .map_err(|error| OnProbeError::other(format!("virtio-gpu outputs: {error:?}")))?;
    let irq = platform.register_graphics(VirtioGraphics { device, intx }, dma, info);
    log::info!("registered virtio GPU outputs={count} irq={irq:?}");
    Ok(())
}
