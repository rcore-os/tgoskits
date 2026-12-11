//! VirtIO GPU discovery, DMA preparation and IRQ transport gate.

extern crate alloc;

use alloc::{boxed::Box, format, string::ToString, sync::Arc};
use core::{
    cell::UnsafeCell,
    hint::spin_loop,
    num::NonZeroUsize,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};

use ax_sync::PreemptIrqSaveGuard;
use dma_api::{
    DmaCoherency, DmaConstraints, DmaDeviceInfo, DmaDomainId, DmaMapping, DmaSharedMappingBacking,
};
use rdif_display::transaction;
use rdif_pcie::PciAddress;
use rdrive::{PlatformDevice, probe::OnProbeError};
use virtio_drivers::{
    PhysAddr, Result as VirtIoResult,
    transport::{DeviceStatus, InterruptStatus, Transport},
};
use virtio_gpu::{
    VirtIoGpu,
    legacy_display::DisplayController,
    render::{
        BusIdentity, GpuIrqEndpoint, GpuIrqEvent, PciIdentity, RenderDevice, VirtIoGpuDevice,
    },
};
use zerocopy::{FromBytes, Immutable, IntoBytes};

use crate::{
    BindingInfo,
    display::{GraphicsOwner, PlatformDeviceGraphics},
    virtio::VirtIoHalImpl,
};
#[cfg(feature = "pci")]
use crate::{PciIrqRequirement, binding_info_from_pci};

struct VirtioGraphics<H: virtio_drivers::Hal, T: Transport> {
    // Drop the interrupt mask owner before tearing down the transport.
    intx: Option<crate::pci::VirtioPciIntxControl>,
    device: VirtIoGpuDevice<H, T>,
    native_display: bool,
}

impl<H: virtio_drivers::Hal + 'static, T: Transport + Send + 'static> rdrive::DriverGeneric
    for VirtioGraphics<H, T>
{
    fn name(&self) -> &str {
        rdrive::DriverGeneric::name(&self.device)
    }
}

impl<H: virtio_drivers::Hal + 'static, T: Transport + Send + 'static> GraphicsOwner
    for VirtioGraphics<H, T>
{
    fn gpu(&mut self) -> Option<&mut dyn RenderDevice> {
        Some(&mut self.device)
    }

    fn take_irq_endpoint(&mut self) -> Option<Box<dyn GpuIrqEndpoint>> {
        self.device.take_irq_endpoint()
    }

    fn display(&mut self) -> Option<&mut dyn DisplayController> {
        if self.native_display {
            None
        } else {
            Some(&mut self.device)
        }
    }

    fn select_native_display(&mut self) -> Result<(), transaction::DisplayError> {
        self.device.enable_transaction_display()?;
        self.native_display = true;
        Ok(())
    }

    fn native_display(&mut self) -> Option<&mut dyn transaction::DisplayController> {
        if self.native_display {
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

    unsafe fn import_shared_display_mapping(
        &self,
        backing: Box<dyn DmaSharedMappingBacking>,
    ) -> Result<DmaMapping, transaction::DisplayError> {
        // SAFETY: the caller verified access by this same registered owner.
        unsafe { self.device.import_shared_display_mapping(backing) }
    }

    fn request_native_display_stop(&mut self) {
        if self.native_display {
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

struct TransportOptions {
    doorbell: bool,
    intx: Option<crate::pci::VirtioPciIntxControl>,
    cursor_copy_instance: Option<PciAddress>,
}

fn configured_cursor_copy_address() -> Option<PciAddress> {
    let value = option_env!("TGOS_VIRTIO_GPU_CURSOR_COPY_PCI").filter(|s| !s.is_empty())?;
    let address = parse_pci_address(value);
    if address.is_none() {
        log::warn!(
            "virtio-gpu: ignoring invalid TGOS_VIRTIO_GPU_CURSOR_COPY_PCI; expected ssss:bb:dd.f"
        );
    }
    address
}

fn parse_pci_address(value: &str) -> Option<PciAddress> {
    let (segment, bdf) = value.split_once(':')?;
    let (bus, slot) = bdf.split_once(':')?;
    let (device, function) = slot.split_once('.')?;
    if [segment.len(), bus.len(), device.len(), function.len()] != [4, 2, 2, 1]
        || ![segment, bus, device, function]
            .iter()
            .all(|field| field.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return None;
    }
    let segment = u16::from_str_radix(segment, 16).ok()?;
    let bus = u8::from_str_radix(bus, 16).ok()?;
    let device = u8::from_str_radix(device, 16).ok()?;
    let function = u8::from_str_radix(function, 16).ok()?;
    (device < 32 && function < 8).then(|| PciAddress::new(segment, bus, device, function))
}

#[cfg(feature = "pci")]
crate::model_register!(
    name: "VirtIO GPU",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci { on_probe: probe_pci }],
);

#[cfg(feature = "pci")]
fn probe_pci(mut probe: rdrive::probe::pci::ProbePci<'_>) -> Result<(), OnProbeError> {
    let endpoint = probe.endpoint();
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
    let taken = crate::pci::take_virtio_gpu_transport(probe.endpoint_mut())?;
    let coherency = if pci_info.dma_coherent {
        DmaCoherency::Coherent
    } else {
        DmaCoherency::NonCoherent
    };
    register_transport_prepared(
        probe.into_platform_device(),
        taken.transport,
        taken.shm,
        info,
        coherency,
        bus,
        TransportOptions {
            doorbell: taken.cursor_notify,
            intx: Some(taken.intx),
            cursor_copy_instance: configured_cursor_copy_address()
                .filter(|address| *address == pci_info.address),
        },
    )
}

pub fn register_transport<T: Transport + Send + 'static>(
    platform: PlatformDevice,
    transport: T,
) -> Result<(), OnProbeError> {
    register_transport_prepared(
        platform,
        transport,
        None,
        BindingInfo::empty(),
        crate::binding_resolver::platform_default_dma_coherency(),
        BusIdentity::Platform {
            name: "virtio-gpu".to_string(),
            compatible: Some("virtio,mmio".to_string()),
        },
        TransportOptions {
            doorbell: false,
            intx: None,
            cursor_copy_instance: None,
        },
    )
}

pub fn register_transport_with_info<T: Transport + Send + 'static>(
    platform: PlatformDevice,
    transport: T,
    info: BindingInfo,
    coherency: DmaCoherency,
) -> Result<(), OnProbeError> {
    register_transport_prepared(
        platform,
        transport,
        None,
        info,
        coherency,
        BusIdentity::Platform {
            name: "virtio-gpu".to_string(),
            compatible: Some("virtio,mmio".to_string()),
        },
        TransportOptions {
            doorbell: true,
            intx: None,
            cursor_copy_instance: None,
        },
    )
}

fn register_transport_prepared<T: Transport + Send + 'static>(
    platform: PlatformDevice,
    transport: T,
    shm: Option<crate::pci::VirtioShmRegion>,
    info: BindingInfo,
    coherency: DmaCoherency,
    bus: BusIdentity,
    cursor: TransportOptions,
) -> Result<(), OnProbeError> {
    let dma = axklib::dma::device(DmaDeviceInfo::new(
        DmaDomainId::Direct,
        coherency,
        DmaConstraints::new(u64::MAX),
    ));
    let (transport, irq_endpoint) = SharedGpuTransport::new(transport);
    // The monotonic clock bounds the driver's blocking waits (`wait_fence`,
    // teardown drains), so a stalled host unwedges the holder of the GPU lock
    // with a typed timeout instead of spinning forever.
    // Queue 0 and queue 1 share the transport's queue IRQ bit; the hard
    // IRQ acknowledges it once and defers drainage to the task owner.
    // Leave PCI INTx masked until the runtime installs its shared handler.
    // These checks establish transport availability, not backend semantics.
    let init = if cursor.doorbell && info.irq().is_some() && coherency == DmaCoherency::Coherent {
        VirtIoGpu::<VirtIoHalImpl, _>::new_with_cursor
    } else {
        VirtIoGpu::<VirtIoHalImpl, _>::new
    };
    let mut raw = init(transport, axklib::time::monotonic_nanos)
        .map_err(|error| OnProbeError::other(format!("virtio-gpu init: {error:?}")))?;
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
    let mut identity = VirtIoGpuDevice::<VirtIoHalImpl, SharedGpuTransport<T>>::virtual_identity();
    identity.bus = bus;
    identity.modalias = Some("platform:virtio-gpu".to_string());
    let mut device = VirtIoGpuDevice::new_with_dma(raw, dma.clone(), identity, Some(irq_endpoint))
        .map_err(|error| OnProbeError::other(format!("virtio-gpu outputs: {error:?}")))?;
    if let Some(address) = cursor.cursor_copy_instance {
        // SAFETY: only PCI probe can supply this match. The deployment owner
        // compiled the assertion for this exact endpoint and must preserve
        // the audited backend and its cursor-copy completion across the
        // lifetime of the owner. The address selects it; it is not evidence.
        match unsafe { device.bind_cursor_copy_completion() } {
            Ok(()) => log::info!("virtio-gpu: cursor-copy contract bound for PCI {address}"),
            Err(error) => {
                log::warn!(
                    "virtio-gpu: cursor-copy contract unavailable for PCI {address}: {error}"
                )
            }
        }
    }
    let count = device.output_count();
    let irq = platform.register_graphics(
        VirtioGraphics {
            device,
            intx: cursor.intx,
            native_display: false,
        },
        dma,
        info,
    );
    log::info!("registered virtio GPU outputs={count} irq={irq:?}");
    Ok(())
}

struct SharedGpuTransport<T: Transport + Send + 'static> {
    inner: Arc<GpuTransportCell<T>>,
}

impl<T: Transport + Send + 'static> SharedGpuTransport<T> {
    fn new(transport: T) -> (Self, Box<dyn GpuIrqEndpoint>) {
        let inner = Arc::new(GpuTransportCell::new(transport));
        (
            Self {
                inner: Arc::clone(&inner),
            },
            Box::new(GpuIrq { inner }),
        )
    }
}

impl<T: Transport + Send + 'static> Drop for SharedGpuTransport<T> {
    fn drop(&mut self) {
        self.inner.shutting_down.store(true, Ordering::Release);
    }
}

struct GpuTransportCell<T: Transport + Send + 'static> {
    transport: UnsafeCell<T>,
    access_active: AtomicBool,
    ack_deferred: AtomicBool,
    pending_status: AtomicU32,
    shutting_down: AtomicBool,
}

// SAFETY: every mutable transport access is guarded by access_active. Task
// access disables local IRQs; the hard IRQ only try-acquires and never waits.
unsafe impl<T: Transport + Send + 'static> Send for GpuTransportCell<T> {}
// SAFETY: shared references can reach transport only under the same gate.
unsafe impl<T: Transport + Send + 'static> Sync for GpuTransportCell<T> {}

impl<T: Transport + Send + 'static> GpuTransportCell<T> {
    fn new(transport: T) -> Self {
        Self {
            transport: UnsafeCell::new(transport),
            access_active: AtomicBool::new(false),
            ack_deferred: AtomicBool::new(false),
            pending_status: AtomicU32::new(0),
            shutting_down: AtomicBool::new(false),
        }
    }

    fn with_task<R>(&self, operation: impl FnOnce(&mut T) -> R) -> R {
        let _irq_guard = PreemptIrqSaveGuard::new();
        while self
            .access_active
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            spin_loop();
        }
        // SAFETY: the gate excludes all task and IRQ transport borrows.
        let transport = unsafe { &mut *self.transport.get() };
        self.ack_deferred(transport);
        let result = operation(transport);
        self.ack_deferred(transport);
        self.access_active.store(false, Ordering::Release);
        result
    }

    fn ack_deferred(&self, transport: &mut T) {
        if self.ack_deferred.swap(false, Ordering::AcqRel) {
            let status = transport.ack_interrupt();
            self.pending_status
                .fetch_or(status.bits(), Ordering::Release);
        }
    }

    fn handle_irq(&self) -> GpuIrqEvent {
        if self.shutting_down.load(Ordering::Acquire) {
            return GpuIrqEvent {
                handled: false,
                work_pending: false,
            };
        }
        if self
            .access_active
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            self.ack_deferred.store(true, Ordering::Release);
            return GpuIrqEvent {
                handled: false,
                work_pending: true,
            };
        }
        // SAFETY: this hard IRQ owns the non-blocking gate and only performs
        // the transport's bounded ISR read/ack. No queue or resource is touched.
        let status = unsafe { &mut *self.transport.get() }.ack_interrupt();
        self.pending_status
            .fetch_or(status.bits(), Ordering::Release);
        self.access_active.store(false, Ordering::Release);
        GpuIrqEvent {
            handled: !status.is_empty(),
            work_pending: !status.is_empty(),
        }
    }
}

struct GpuIrq<T: Transport + Send + 'static> {
    inner: Arc<GpuTransportCell<T>>,
}

impl<T: Transport + Send + 'static> GpuIrqEndpoint for GpuIrq<T> {
    fn handle_irq(&self) -> GpuIrqEvent {
        self.inner.handle_irq()
    }
}

impl<T: Transport + Send + 'static> Transport for SharedGpuTransport<T> {
    fn device_type(&self) -> virtio_drivers::transport::DeviceType {
        self.inner.with_task(|transport| transport.device_type())
    }

    fn read_device_features(&mut self) -> u64 {
        self.inner.with_task(Transport::read_device_features)
    }

    fn write_driver_features(&mut self, features: u64) {
        self.inner
            .with_task(|transport| transport.write_driver_features(features));
    }

    fn max_queue_size(&mut self, queue: u16) -> u32 {
        self.inner
            .with_task(|transport| transport.max_queue_size(queue))
    }

    fn notify(&mut self, queue: u16) {
        self.inner.with_task(|transport| transport.notify(queue));
    }

    fn get_status(&self) -> DeviceStatus {
        self.inner.with_task(|transport| transport.get_status())
    }

    fn set_status(&mut self, status: DeviceStatus) {
        self.inner
            .with_task(|transport| transport.set_status(status));
    }

    fn set_guest_page_size(&mut self, size: u32) {
        self.inner
            .with_task(|transport| transport.set_guest_page_size(size));
    }

    fn requires_legacy_layout(&self) -> bool {
        self.inner
            .with_task(|transport| transport.requires_legacy_layout())
    }

    fn queue_set(
        &mut self,
        queue: u16,
        size: u32,
        descriptors: PhysAddr,
        driver_area: PhysAddr,
        device_area: PhysAddr,
    ) {
        self.inner.with_task(|transport| {
            transport.queue_set(queue, size, descriptors, driver_area, device_area)
        });
    }

    fn queue_unset(&mut self, queue: u16) {
        self.inner
            .with_task(|transport| transport.queue_unset(queue));
    }

    fn queue_used(&mut self, queue: u16) -> bool {
        self.inner
            .with_task(|transport| transport.queue_used(queue))
    }

    fn ack_interrupt(&mut self) -> InterruptStatus {
        let direct = self.inner.with_task(Transport::ack_interrupt);
        let pending = self.inner.pending_status.swap(0, Ordering::AcqRel);
        direct | InterruptStatus::from_bits_retain(pending)
    }

    fn read_config_generation(&self) -> u32 {
        self.inner
            .with_task(|transport| transport.read_config_generation())
    }

    fn read_config_space<U: FromBytes + IntoBytes>(&self, offset: usize) -> VirtIoResult<U> {
        self.inner
            .with_task(|transport| transport.read_config_space(offset))
    }

    fn write_config_space<U: IntoBytes + Immutable>(
        &mut self,
        offset: usize,
        value: U,
    ) -> VirtIoResult<()> {
        self.inner
            .with_task(|transport| transport.write_config_space(offset, value))
    }
}
