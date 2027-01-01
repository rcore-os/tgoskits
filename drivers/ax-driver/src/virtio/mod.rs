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
        let dma = require_direct_coherent_fdt_dma(&info, "virtio-gpu")?;
        let binding = crate::binding_info_from_fdt(&info)?;
        return display::register_transport_with_info(
            platform_device,
            transport,
            binding,
            dma.info().coherency(),
        );
    }
    #[cfg(feature = "virtio-input")]
    if device_type == DeviceType::Input {
        let _dma = require_direct_coherent_fdt_dma(&info, "virtio-input")?;
    }
    register_static_transport(platform_device, device_type, transport)
}

/// Virtio HAL backed by direct, coherent guest-physical DMA and kernel MMIO services.
///
/// Translated platform access is unsupported and must not be negotiated.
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
    fn dma_alloc(
        pages: usize,
        _direction: BufferDirection,
        access_platform: bool,
    ) -> (VirtIoPhysAddr, NonNull<u8>) {
        if access_platform {
            return (0, NonNull::dangling());
        }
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

    unsafe fn dma_dealloc(
        paddr: VirtIoPhysAddr,
        vaddr: NonNull<u8>,
        pages: usize,
        access_platform: bool,
    ) -> i32 {
        assert!(!access_platform, "VirtIO HAL supports only direct DMA");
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

    unsafe fn share(
        buffer: NonNull<[u8]>,
        _direction: BufferDirection,
        access_platform: bool,
    ) -> VirtIoPhysAddr {
        assert!(!access_platform, "VirtIO HAL supports only direct DMA");
        let vaddr = buffer.as_ptr() as *mut u8 as usize;
        axklib::mem::virt_to_phys(vaddr.into()).as_usize() as VirtIoPhysAddr
    }

    unsafe fn unshare(
        _paddr: VirtIoPhysAddr,
        _buffer: NonNull<[u8]>,
        _direction: BufferDirection,
        access_platform: bool,
    ) {
        assert!(!access_platform, "VirtIO HAL supports only direct DMA");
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

/// `VIRTIO_F_ACCESS_PLATFORM` (VirtIO 1.2 section 6.1).
#[cfg(any(
    feature = "virtio-blk",
    feature = "virtio-net",
    feature = "virtio-input",
    feature = "virtio-socket",
))]
pub(super) const FEATURE_ACCESS_PLATFORM: u64 =
    virtio_drivers::device::common::Feature::ACCESS_PLATFORM.bits();

/// Status reads spent confirming a device reset before checking features.
#[cfg(any(feature = "virtio-input", feature = "virtio-socket"))]
const FEATURE_CHECK_RESET_READS: usize = 1024;

/// Verifies that a PCI endpoint can use direct, coherent, untranslated
/// guest-physical DMA through `crate::pci::device_dma`.
#[cfg(all(
    feature = "pci",
    any(
        feature = "virtio-input",
        feature = "virtio-socket",
        feature = "virtio-gpu-base",
        feature = "virtio-snd",
    )
))]
pub(crate) fn require_direct_coherent_pci_dma(
    probe: &rdrive::probe::pci::ProbePci<'_>,
    name: &str,
) -> Result<dma_api::DeviceDma, rdrive::probe::OnProbeError> {
    let info = probe.info();
    if info.iommu.is_some() {
        return Err(rdrive::probe::OnProbeError::other(alloc::format!(
            "{name} requires guest-physical DMA without an IOMMU"
        )));
    }
    if !info.dma_coherent {
        return Err(rdrive::probe::OnProbeError::other(alloc::format!(
            "{name} requires coherent PCI DMA"
        )));
    }
    let dma = crate::pci::device_dma(probe, u64::MAX)?;
    require_direct_coherent_untranslated(&dma, name)?;
    Ok(dma)
}

/// Rejects modern VirtIO transports that require platform-translated DMA.
///
/// The shared `VirtIoHalImpl` publishes raw guest-physical addresses without a
/// `DeviceDma` capability or cache maintenance, so transports offering
/// `VIRTIO_F_ACCESS_PLATFORM` must be refused before any queue is created.
#[cfg(any(feature = "virtio-input", feature = "virtio-socket"))]
pub(super) fn reject_access_platform(
    transport: &mut impl Transport,
) -> Result<(), virtio_drivers::Error> {
    use virtio_drivers::transport::DeviceStatus;

    if transport.requires_legacy_layout() {
        return Ok(());
    }
    transport.set_status(DeviceStatus::empty());
    if !confirm_feature_check_reset(transport) {
        return Err(virtio_drivers::Error::NotReady);
    }
    let initial = DeviceStatus::ACKNOWLEDGE | DeviceStatus::DRIVER;
    transport.set_status(initial);
    let offered = transport.read_device_features();
    if offered & FEATURE_ACCESS_PLATFORM != 0 {
        transport.set_status(initial | DeviceStatus::FAILED);
        return Err(virtio_drivers::Error::Unsupported);
    }
    Ok(())
}

#[cfg(any(feature = "virtio-input", feature = "virtio-socket"))]
fn confirm_feature_check_reset(transport: &impl Transport) -> bool {
    for _ in 0..FEATURE_CHECK_RESET_READS {
        if transport.get_status().is_empty() {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

/// Verifies an FDT VirtIO path through the shared `fdt_device_dma` resolver.
#[cfg(any(
    feature = "virtio-gpu-base",
    feature = "virtio-input",
    feature = "virtio-socket"
))]
pub(super) fn require_direct_coherent_fdt_dma(
    info: &rdrive::register::FdtInfo<'_>,
    name: &str,
) -> Result<dma_api::DeviceDma, rdrive::probe::OnProbeError> {
    let dma =
        crate::binding_resolver::fdt_device_dma(info, dma_api::DmaConstraints::new(u64::MAX))?;
    require_direct_coherent_untranslated(&dma, name)?;
    Ok(dma)
}

#[cfg(any(
    feature = "virtio-gpu-base",
    feature = "virtio-input",
    feature = "virtio-socket",
    feature = "virtio-snd",
))]
fn require_direct_coherent_untranslated(
    dma: &dma_api::DeviceDma,
    name: &str,
) -> Result<(), rdrive::probe::OnProbeError> {
    if dma.info().domain() != dma_api::DmaDomainId::Direct {
        return Err(rdrive::probe::OnProbeError::other(alloc::format!(
            "{name} requires direct guest-physical DMA"
        )));
    }
    if dma.info().coherency() != dma_api::DmaCoherency::Coherent {
        return Err(rdrive::probe::OnProbeError::other(alloc::format!(
            "{name} requires coherent DMA"
        )));
    }
    // This HAL can borrow buffers anywhere in guest RAM. A small identity
    // aperture is insufficient even if some queue allocations happen to fit.
    let ram = crate::platform_dma::guest_ram_windows(name)?;
    for window in ram.windows() {
        if !dma
            .translate_direct_range(window.phys_start(), window.len())
            .is_ok_and(|addr| addr.as_u64() == window.phys_start().as_u64())
        {
            return Err(rdrive::probe::OnProbeError::other(alloc::format!(
                "{name} requires coherent identity DMA covering guest RAM"
            )));
        }
    }
    Ok(())
}

/// Binds a coherent VirtIO device after it has declined ACCESS_PLATFORM.
/// Callers must reject conflicting firmware routes and noncoherent devices.
#[cfg(any(feature = "virtio-net", feature = "virtio-gpu-base"))]
fn bind_guest_dma(name: &str) -> Result<dma_api::DeviceDma, rdrive::probe::OnProbeError> {
    let windows = crate::platform_dma::guest_ram_windows(name)?;
    let constraints = crate::binding_resolver::window_constraint_ceiling(&windows);
    // SAFETY: without ACCESS_PLATFORM, VirtIO 1.2 section 6.1 guarantees
    // untranslated access to guest physical RAM. Only bind that RAM.
    unsafe { axklib::dma::bind_direct(windows, dma_api::DmaCoherency::Coherent, constraints) }
        .map_err(|error| rdrive::probe::OnProbeError::other(alloc::format!("{name} DMA: {error}")))
}

#[cfg(all(test, any(feature = "virtio-input", feature = "virtio-socket")))]
pub(super) mod tests {
    use virtio_drivers::{
        Error as VirtIoError, PhysAddr,
        transport::{DeviceStatus, DeviceType, InterruptStatus, Transport},
    };
    use zerocopy::{FromBytes, Immutable, IntoBytes};

    use super::{FEATURE_ACCESS_PLATFORM, reject_access_platform};

    pub(super) struct TestTransport {
        device_type: DeviceType,
        legacy: bool,
        offered: u64,
        max_queue_size: u32,
        pub(super) interrupt: InterruptStatus,
        status: DeviceStatus,
        driver_features_written: bool,
    }

    impl TestTransport {
        pub(super) fn new(device_type: DeviceType, legacy: bool, offered: u64) -> Self {
            Self {
                device_type,
                legacy,
                offered,
                max_queue_size: 256,
                interrupt: InterruptStatus::empty(),
                status: DeviceStatus::empty(),
                driver_features_written: false,
            }
        }
    }

    impl Transport for TestTransport {
        fn device_type(&self) -> DeviceType {
            self.device_type
        }

        fn read_device_features(&mut self) -> u64 {
            self.offered
        }

        fn write_driver_features(&mut self, _driver_features: u64) {
            self.driver_features_written = true;
        }

        fn max_queue_size(&mut self, _queue: u16) -> u32 {
            self.max_queue_size
        }

        fn notify(&mut self, _queue: u16) {}

        fn get_status(&self) -> DeviceStatus {
            self.status
        }

        fn set_status(&mut self, status: DeviceStatus) {
            self.status = status;
        }

        fn set_guest_page_size(&mut self, _size: u32) {}

        fn requires_legacy_layout(&self) -> bool {
            self.legacy
        }

        fn queue_set(
            &mut self,
            _queue: u16,
            _size: u32,
            _descriptors: PhysAddr,
            _driver_area: PhysAddr,
            _device_area: PhysAddr,
        ) {
        }

        fn queue_unset(&mut self, _queue: u16) {}

        fn queue_used(&mut self, _queue: u16) -> bool {
            false
        }

        fn ack_interrupt(&mut self) -> InterruptStatus {
            core::mem::take(&mut self.interrupt)
        }

        fn read_config_generation(&self) -> u32 {
            0
        }

        fn read_config_space<T: FromBytes + IntoBytes>(
            &self,
            _offset: usize,
        ) -> virtio_drivers::Result<T> {
            Err(VirtIoError::Unsupported)
        }

        fn write_config_space<T: IntoBytes + Immutable>(
            &mut self,
            _offset: usize,
            _value: T,
        ) -> virtio_drivers::Result<()> {
            Err(VirtIoError::Unsupported)
        }
    }

    #[test]
    fn reject_access_platform_refuses_modern_translated_transport() {
        let mut transport = TestTransport::new(
            DeviceType::Input,
            false,
            (1 << 32) | FEATURE_ACCESS_PLATFORM,
        );

        assert_eq!(
            reject_access_platform(&mut transport),
            Err(VirtIoError::Unsupported)
        );
        assert!(transport.status.contains(DeviceStatus::FAILED));
        assert!(!transport.driver_features_written);
    }

    #[test]
    fn reject_access_platform_accepts_modern_untranslated_transport() {
        let mut transport = TestTransport::new(DeviceType::Input, false, 1 << 32);

        assert_eq!(reject_access_platform(&mut transport), Ok(()));
        assert!(!transport.status.contains(DeviceStatus::FAILED));
    }
}
