use core::{marker::PhantomData, num::NonZeroUsize, ptr::NonNull};

use ax_alloc::{PageRequest, PageSegment, UsageKind, global_allocator};
use axklib::{PhysAddr, VirtAddr};
#[cfg(feature = "virtio-net")]
use virtio_drivers::Error as VirtIoError;
use virtio_drivers::{
    BufferDirection, Hal as VirtIoHal, PhysAddr as VirtIoPhysAddr,
    transport::{DeviceType, Transport, mmio::MmioTransport},
};

#[cfg(feature = "virtio-blk")]
pub mod block;
#[cfg(feature = "virtio-gpu-base")]
pub mod display;
#[cfg(feature = "virtio-input")]
/// Virtio input device discovery and registration.
pub mod input;
#[cfg(feature = "virtio-net")]
/// Virtio network device discovery and registration.
pub mod net;
#[cfg(feature = "virtio-socket")]
pub mod vsock;

#[cfg(any(feature = "virtio-net", feature = "virtio-socket"))]
fn wait_for_reset() -> virtio_drivers::Result<()> {
    // PostKernel probe has no scheduler or cancellation hook. Use the
    // platform delay between status reads, matching Linux vp_reset/vm_reset.
    // Progress requires a working platform timer and a responsive device.
    axklib::time::busy_wait(core::time::Duration::from_millis(1));
    Ok(())
}

#[cfg(any(feature = "virtio-net", feature = "virtio-socket"))]
struct RegisterGate<S>(ax_sync::RawSpinLock<S>);

#[cfg(any(feature = "virtio-net", feature = "virtio-socket"))]
// SAFETY: each gate owns exactly one register window for its lifetime.
// IRQ-save guards serialize all register accesses. IRQ readers never wait.
unsafe impl<S> ax_virtio_queue::RegisterLock for RegisterGate<S> {
    type State = S;
    fn new(value: S) -> Self {
        Self(ax_sync::RawSpinLock::new(value))
    }
    fn with<R>(&self, f: impl FnOnce(&mut S) -> R) -> R {
        f(&mut self.0.lock_irqsave())
    }
    fn try_with<R>(&self, f: impl FnOnce(&mut S) -> R) -> Option<R> {
        Some(f(&mut *self.0.try_lock_irqsave()?))
    }
}

/// Stable name used for VirtIO MMIO registrations and diagnostics.
pub const MMIO_DEVICE_NAME: &str = "virtio-mmio";

#[cfg(any(
    feature = "virtio-blk",
    feature = "virtio-net",
    feature = "virtio-gpu-base",
    feature = "virtio-input",
    feature = "virtio-socket",
))]
crate::model_register!(
    name: "VirtIO MMIO",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Fdt {
        compatibles: &["virtio,mmio"],
        on_probe: probe_fdt
    }],
);

#[cfg(any(
    feature = "virtio-blk",
    feature = "virtio-net",
    feature = "virtio-gpu-base",
    feature = "virtio-input",
    feature = "virtio-socket",
))]
fn probe_fdt(probe: rdrive::register::ProbeFdt<'_>) -> Result<(), rdrive::probe::OnProbeError> {
    let (info, platform_device) = probe.into_parts();
    let (device_type, transport) = probe_fdt_mmio_device(&info)?;
    #[cfg(feature = "virtio-blk")]
    if device_type == DeviceType::Block {
        // SAFETY: This registration owns the current FDT probe. The live block
        // transport above came from this exact node and is moved to the sole
        // driver that can publish queues for the successful registration.
        return unsafe { block::register_fdt_transport(&info, platform_device, transport) };
    }
    #[cfg(feature = "virtio-net")]
    if device_type == DeviceType::Network {
        return net::register_fdt_transport(&info, platform_device, transport);
    }
    #[cfg(feature = "virtio-socket")]
    if device_type == DeviceType::Socket {
        return vsock::register_fdt_transport(&info, platform_device, transport);
    }
    #[cfg(feature = "virtio-gpu-base")]
    if device_type == DeviceType::GPU {
        let binding = crate::binding_info_from_fdt(&info)?;
        return display::register_transport_with_info(
            platform_device,
            transport,
            binding,
            crate::binding_resolver::dma_coherency_from_fdt(&info),
        );
    }
    register_static_transport(platform_device, device_type, transport)
}

/// Virtio HAL implementation backed by the kernel's DMA and MMIO services.
pub struct VirtIoHalImpl(PhantomData<()>);

/// Returns whether any VirtIO MMIO device driver is enabled in this build.
pub const fn has_static_mmio_drivers() -> bool {
    cfg!(any(
        feature = "virtio-blk",
        feature = "virtio-net",
        feature = "virtio-gpu-base",
        feature = "virtio-input",
        feature = "virtio-socket",
    ))
}

unsafe impl VirtIoHal for VirtIoHalImpl {
    fn dma_alloc(pages: usize, _direction: BufferDirection) -> (VirtIoPhysAddr, NonNull<u8>) {
        // The HAL carries a bare page count in and bare addresses out, so a
        // zero-page request has no owner to describe and is refused the same
        // way a failed allocation is: a zero physical start.
        let Some(count) = NonZeroUsize::new(pages) else {
            return (0, NonNull::dangling());
        };
        // The transport reads one physically contiguous run, and the request
        // keeps both alignments at one base page, which is the `PAGE_SIZE`
        // alignment the returned pointer has to carry.
        let request = PageRequest::contiguous(count, UsageKind::Dma);
        let Ok(mut owned) = global_allocator().allocate_pages(request) else {
            return (0, NonNull::dangling());
        };
        // The pages published to the device must be zeroed, and the owner is
        // still the sole writer here, so this is the initialization step before
        // the hand-off. No cache maintenance follows for this run: it rests on
        // the existing coherent identity transport precondition, and this
        // package does not establish that proof by publishing these pages.
        owned.zero();
        // The block moves into its segment: a `Hal` implementation cannot keep
        // the owner, so the release obligation travels with the values below.
        let Ok(segment) = owned.into_raw_contiguous() else {
            return (0, NonNull::dangling());
        };
        let paddr = segment.physical_start.as_usize() as VirtIoPhysAddr;
        let ptr = NonNull::new(segment.virtual_start.as_usize() as *mut u8);
        // `Dma::new` reads a zero physical start as a failed allocation and
        // never frees it, so a segment without a publishable device address or
        // CPU pointer goes back to the allocator instead of being handed out.
        match ptr {
            Some(ptr) if paddr != 0 => (paddr, ptr),
            _ => {
                // SAFETY: `segment` is the live allocation `into_raw_contiguous`
                // just transferred out of a `UsageKind::Dma` request, and no
                // other agent references its pages yet.
                unsafe { global_allocator().release_raw_contiguous(segment, UsageKind::Dma) };
                (0, NonNull::dangling())
            }
        }
    }

    unsafe fn dma_dealloc(paddr: VirtIoPhysAddr, vaddr: NonNull<u8>, pages: usize) -> i32 {
        // `Dma::drop` passes back exactly the values `dma_alloc` returned for
        // this region, and asserts this status. A zero-page request never
        // produced a region, so there is nothing to release and nothing to
        // report.
        let Some(page_count) = NonZeroUsize::new(pages) else {
            return 0;
        };
        // The allocator only releases the segment it produced, so the block is
        // rebuilt from the values the HAL carried instead of from an address
        // guess: the physical start and the CPU pointer are the ones handed
        // out, and the page count is the one the segment kept.
        let segment = PageSegment {
            physical_start: PhysAddr::from_usize(paddr as usize),
            virtual_start: VirtAddr::from_usize(vaddr.as_ptr() as usize),
            page_count,
        };
        // SAFETY: `segment` reproduces the allocation `dma_alloc` transferred
        // out of a `UsageKind::Dma` request: the rebuild copies the three
        // recorded values, and `Dma::drop` only sends those values back, so the
        // parameters alone say nothing about device state. The caller has to
        // confirm the device can no longer access these pages before it hands
        // them back. Under that guarantee no reference into the pages is live,
        // and the request's usage is restored with its own count.
        unsafe { global_allocator().release_raw_contiguous(segment, UsageKind::Dma) };
        0
    }

    unsafe fn mmio_phys_to_virt(paddr: VirtIoPhysAddr, size: usize) -> NonNull<u8> {
        axklib::mmio::ioremap_raw((paddr as usize).into(), size)
            .map(|mmio| mmio.as_nonnull_ptr())
            .expect("failed to map VirtIO MMIO")
    }

    unsafe fn share(buffer: NonNull<[u8]>, _direction: BufferDirection) -> VirtIoPhysAddr {
        let vaddr = buffer.as_ptr() as *mut u8 as usize;
        axklib::mem::virt_to_phys(vaddr.into()).as_usize() as VirtIoPhysAddr
    }

    unsafe fn unshare(_paddr: VirtIoPhysAddr, _buffer: NonNull<[u8]>, _direction: BufferDirection) {
    }
}

/// Probes a mapped VirtIO MMIO register window.
///
/// Returns the discovered device type and an MMIO transport, or `None` when
/// the pointer is null, the size is zero, or the header is not a valid VirtIO
/// MMIO device. The caller must ensure the register window is valid and
/// remains mapped for the returned transport's lifetime.
pub fn probe_mmio_device(
    reg_base: *mut u8,
    reg_size: usize,
) -> Option<(DeviceType, MmioTransport<'static>)> {
    if reg_base.is_null() || reg_size == 0 {
        return None;
    }

    let header = NonNull::new(reg_base as *mut virtio_drivers::transport::mmio::VirtIOHeader)?;
    let transport = unsafe { MmioTransport::new(header, reg_size) }.ok()?;
    Some((transport.device_type(), transport))
}

/// Maps and registers a static VirtIO MMIO device.
///
/// `base` and `size` describe the MMIO register window in bytes.
///
/// # Errors
///
/// Returns [`rdrive::probe::OnProbeError::NotMatch`] when no static VirtIO
/// MMIO driver is enabled or the window is not a VirtIO MMIO device, and an
/// error when the window cannot be mapped or the device cannot be registered.
pub fn register_static_mmio(
    plat_dev: rdrive::PlatformDevice,
    base: usize,
    size: usize,
) -> Result<(), rdrive::probe::OnProbeError> {
    if !has_static_mmio_drivers() {
        return Err(rdrive::probe::OnProbeError::NotMatch);
    }

    let mmio = axklib::mmio::ioremap_raw(base.into(), size).map_err(|err| {
        rdrive::probe::OnProbeError::other(alloc::format!(
            "failed to map virtio-mmio {base:#x}: {err:?}",
        ))
    })?;
    let Some((ty, transport)) = probe_mmio_device(mmio.as_ptr(), size) else {
        return Err(rdrive::probe::OnProbeError::NotMatch);
    };
    register_static_transport(plat_dev, ty, transport)
}

#[cfg(any(
    feature = "virtio-blk",
    feature = "virtio-net",
    feature = "virtio-gpu-base",
    feature = "virtio-input",
    feature = "virtio-socket",
))]
/// Registers a VirtIO MMIO transport according to its device type.
///
/// Block and socket devices require an explicit IRQ binding and are rejected
/// here; network, GPU, and input devices are dispatched to their module
/// registration helpers.
///
/// # Errors
///
/// Returns [`rdrive::probe::OnProbeError::NotMatch`] for unsupported device
/// types and an error for device types that cannot use static registration or
/// fail to initialize.
pub fn register_static_transport<T: Transport + Send + 'static>(
    _plat_dev: rdrive::PlatformDevice,
    ty: DeviceType,
    _transport: T,
) -> Result<(), rdrive::probe::OnProbeError> {
    match ty {
        #[cfg(feature = "virtio-blk")]
        DeviceType::Block => Err(rdrive::probe::OnProbeError::other(
            "virtio-blk requires a resolved FDT IRQ binding",
        )),
        #[cfg(feature = "virtio-net")]
        DeviceType::Network => Err(rdrive::probe::OnProbeError::other(
            "virtio-net requires a resolved IRQ binding",
        )),
        #[cfg(feature = "virtio-gpu-base")]
        DeviceType::GPU => display::register_transport(_plat_dev, _transport),
        #[cfg(feature = "virtio-input")]
        DeviceType::Input => input::register_transport(_plat_dev, _transport),
        #[cfg(feature = "virtio-socket")]
        DeviceType::Socket => Err(rdrive::probe::OnProbeError::other(
            "virtio-socket requires an explicit IRQ binding",
        )),
        _ => Err(rdrive::probe::OnProbeError::NotMatch),
    }
}

#[cfg(not(any(
    feature = "virtio-blk",
    feature = "virtio-net",
    feature = "virtio-gpu-base",
    feature = "virtio-input",
    feature = "virtio-socket",
)))]
/// Rejects static VirtIO MMIO transport registration in builds without VirtIO
/// device support.
///
/// # Errors
///
/// Always returns [`rdrive::probe::OnProbeError::NotMatch`].
pub fn register_static_transport<T: Transport + 'static>(
    _plat_dev: rdrive::PlatformDevice,
    _ty: DeviceType,
    _transport: T,
) -> Result<(), rdrive::probe::OnProbeError> {
    Err(rdrive::probe::OnProbeError::NotMatch)
}

/// Maps and probes the first MMIO region of an FDT VirtIO device node.
///
/// A missing `reg` size defaults to 4 KiB.
///
/// # Errors
///
/// Returns [`rdrive::probe::OnProbeError`] if the node has no `reg` property,
/// the window cannot be mapped, or the header is not a valid VirtIO MMIO
/// device.
pub fn probe_fdt_mmio_device(
    info: &rdrive::register::FdtInfo<'_>,
) -> Result<(DeviceType, MmioTransport<'static>), rdrive::probe::OnProbeError> {
    let base_reg = info.node.regs().into_iter().next().ok_or_else(|| {
        rdrive::probe::OnProbeError::other(alloc::format!("[{}] has no reg", info.node.name()))
    })?;

    let mmio_size = base_reg.size.unwrap_or(0x1000) as usize;
    log::info!(
        "probing virtio-mmio node {} at PA {:#x}, size {:#x}",
        info.node.name(),
        base_reg.address,
        mmio_size
    );
    let mmio_base = crate::mmio::iomap(base_reg.address as usize, mmio_size)?.as_ptr();
    log::info!("mapped virtio-mmio at VA {mmio_base:p}");
    probe_mmio_device(mmio_base, mmio_size).ok_or(rdrive::probe::OnProbeError::NotMatch)
}

#[cfg(feature = "virtio-net")]
/// Converts a VirtIO driver error into a static diagnostic message.
pub fn map_virtio_error(err: VirtIoError) -> &'static str {
    match err {
        VirtIoError::QueueFull => "virtio queue full",
        VirtIoError::NotReady => "virtio device not ready",
        VirtIoError::WrongToken => "virtio queue returned a wrong token",
        VirtIoError::AlreadyUsed => "virtio resource is already used",
        VirtIoError::InvalidParam => "virtio invalid parameter",
        VirtIoError::DmaError => "virtio DMA error",
        VirtIoError::IoError => "virtio I/O error",
        VirtIoError::Unsupported => "virtio operation unsupported",
        VirtIoError::ConfigSpaceTooSmall => "virtio config space too small",
        VirtIoError::ConfigSpaceMissing => "virtio config space missing",
        VirtIoError::SocketDeviceError(_) => "virtio socket device error",
    }
}

/// Binds a coherent VirtIO device after it has declined ACCESS_PLATFORM.
/// Callers must reject conflicting firmware routes and noncoherent devices.
#[cfg(any(
    feature = "virtio-net",
    feature = "virtio-socket",
    feature = "virtio-gpu-base"
))]
fn bind_guest_dma(name: &str) -> Result<dma_api::DeviceDma, rdrive::probe::OnProbeError> {
    let windows = crate::platform_dma::guest_ram_windows(name)?;
    let constraints = crate::binding_resolver::window_constraint_ceiling(&windows);
    // SAFETY: without ACCESS_PLATFORM, VirtIO 1.2 section 6.1 guarantees
    // untranslated access to guest physical RAM. Only bind that RAM.
    unsafe { axklib::dma::bind_direct(windows, dma_api::DmaCoherency::Coherent, constraints) }
        .map_err(|error| rdrive::probe::OnProbeError::other(alloc::format!("{name} DMA: {error}")))
}
