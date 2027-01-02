//! Platform implementation of the `axklib::Klib` trait.
//!
//! This crate provides the platform-side glue that implements the small set
//! of kernel helper functions defined in `axklib`. The implementation is
//! intentionally minimal: it forwards memory mapping requests to `axmm`,
//! delegates timing to `ax-time`, and wires IRQ operations to `ax-irq`.
//!
//! The implementation uses the `impl_trait!` helper to generate the FFI
//! shims expected by consumers. Documentation here focuses on the behavior
//! and expectations of each exported function.

use alloc::boxed::Box;
#[cfg(feature = "paging")]
use core::mem::MaybeUninit;
use core::time::Duration;

#[cfg(feature = "paging")]
use ax_alloc::PageSegment;
use axklib::{
    BoxedIrqHandler, ConcurrentBoxedIrqHandler, IrqCpuId, IrqCpuMask, IrqError, IrqHandle, IrqId,
    KlibError, KlibResult, PageRequest, PhysAddr, VirtAddr, dma::NonCacheableDmaOwner,
    klib::impl_trait,
};

struct KlibImpl;

#[cfg(all(feature = "host-test", not(target_os = "none")))]
type HostIomapHook = fn(PhysAddr, usize) -> KlibResult<VirtAddr>;

#[cfg(all(feature = "host-test", not(target_os = "none")))]
static HOST_IOMAP_HOOK: std::sync::Mutex<Option<HostIomapHook>> = std::sync::Mutex::new(None);

#[cfg(all(feature = "host-test", not(target_os = "none")))]
fn host_iomap_hook() -> std::sync::MutexGuard<'static, Option<HostIomapHook>> {
    HOST_IOMAP_HOOK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Exclusive ownership of a host-test physical-I/O mapping override.
///
/// Dropping the token restores the normal runtime mapping path. The token is
/// deliberately neither `Clone` nor `Copy`, so one test binary cannot publish
/// two competing mapping providers.
#[cfg(all(feature = "host-test", not(target_os = "none")))]
pub struct HostIomapOverride {
    _private: (),
}

/// Installs one host-test physical-I/O mapping override.
///
/// Returns `None` while another live [`HostIomapOverride`] owns the boundary.
#[cfg(all(feature = "host-test", not(target_os = "none")))]
pub fn try_install_iomap_override(hook: HostIomapHook) -> Option<HostIomapOverride> {
    let mut slot = host_iomap_hook();
    if slot.is_some() {
        return None;
    }
    *slot = Some(hook);
    Some(HostIomapOverride { _private: () })
}

#[cfg(all(feature = "host-test", not(target_os = "none")))]
impl Drop for HostIomapOverride {
    fn drop(&mut self) {
        let removed = host_iomap_hook().take();
        assert!(
            removed.is_some(),
            "a live host iomap override must own the installed hook"
        );
    }
}

#[cfg(all(feature = "host-test", not(target_os = "none")))]
fn try_host_iomap(addr: PhysAddr, size: usize) -> Option<KlibResult<VirtAddr>> {
    let hook = *host_iomap_hook();
    hook.map(|hook| hook(addr, size))
}

#[cfg(feature = "paging")]
pub(crate) fn map_mm_error(err: ax_mm::MmError) -> KlibError {
    match err {
        ax_mm::MmError::InvalidInput(_) => KlibError::InvalidInput,
        ax_mm::MmError::NoMemory => KlibError::NoMemory,
        ax_mm::MmError::AlreadyExists => KlibError::AlreadyExists,
        ax_mm::MmError::BadAddress => KlibError::BadAddress,
        ax_mm::MmError::BadState(_) => KlibError::BadState,
        ax_mm::MmError::Unsupported => KlibError::Unsupported,
        ax_mm::MmError::TlbShootdown(error) => match error {
            ax_mm::cache::TlbShootdownError::CpuOffline
            | ax_mm::cache::TlbShootdownError::Unsupported => KlibError::Unsupported,
            ax_mm::cache::TlbShootdownError::Timeout => KlibError::TimedOut,
            ax_mm::cache::TlbShootdownError::Platform => KlibError::Io,
            ax_mm::cache::TlbShootdownError::GenerationExhausted => KlibError::BadState,
        },
    }
}

fn map_irq_error(err: IrqError) -> KlibError {
    match err {
        IrqError::InvalidIrq | IrqError::InvalidCpu => KlibError::InvalidInput,
        IrqError::CpuOffline | IrqError::Unsupported => KlibError::Unsupported,
        IrqError::Timeout => KlibError::TimedOut,
        IrqError::Busy | IrqError::InIrqContext => KlibError::ResourceBusy,
        IrqError::NoMemory => KlibError::NoMemory,
        IrqError::NotFound => KlibError::NotFound,
        IrqError::Controller | IrqError::Quarantined => KlibError::Io,
    }
}

fn dma_cache_range(op: ax_plat::mem::DCacheOp, addr: VirtAddr, size: usize) {
    ax_plat::mem::dcache_range(op, addr, size);
}

/// Non-cacheable DMA backing whose only owner is the lease the kernel produced.
///
/// The wrapper adds no attribute of its own. The run it reports was already converted by
/// the provider that produced the lease, so this value never turns write-back pages into
/// non-cacheable ones and never keeps a second alias of the extent.
#[cfg(feature = "paging")]
struct NonCacheableLeaseOwner {
    /// The single owner of the converted leaves.
    lease: ax_mm::NonCacheableAllocation,
}

#[cfg(feature = "paging")]
fn allocate_non_cacheable_owner(request: PageRequest) -> KlibResult<Box<dyn NonCacheableDmaOwner>> {
    // The wrapper is reserved before the kernel is asked for a run. Once a lease exists
    // only its own release may give the extent back, so no allocation may fail afterwards
    // and strand an extent that nothing here can return.
    let mut slot: Box<MaybeUninit<NonCacheableLeaseOwner>> =
        Box::try_new_uninit().map_err(|_| KlibError::NoMemory)?;
    let lease = ax_mm::allocate_non_cacheable(request).map_err(map_mm_error)?;
    slot.write(NonCacheableLeaseOwner { lease });
    // SAFETY: the slot was written exactly once above and held no value before it, so the
    // box now contains one initialized owner and no uninitialized byte is read. The
    // unsizing to the trait object below only changes the type of that same box.
    Ok(unsafe { slot.assume_init() })
}

// SAFETY: the run and the release path below are the lease's own, and neither is
// re-derived here.
//
// - `segment` reports the run the lease was converted for and nothing else: the lease
//   keeps exactly the requested pages, never the leaf padding around them, and their
//   addresses are the canonical non-cacheable direct-map mappings the conversion left in
//   place.
// - `release` is the only path that returns the extent, and it is the lease's own release.
//   A dropped wrapper therefore neither restores the attributes nor hands the pages to
//   anything else: `NonCacheableAllocation` quarantines a run dropped without release,
//   which is the isolation the DMA backend relies on when no handle matches.
// - a refused release stays quarantined inside the lease and is only reported here. This
//   wrapper retries nothing and never recycles the extent.
#[cfg(feature = "paging")]
unsafe impl NonCacheableDmaOwner for NonCacheableLeaseOwner {
    fn segment(&self) -> PageSegment {
        self.lease.segment()
    }

    unsafe fn release(self: Box<Self>) -> KlibResult {
        let Self { lease } = *self;
        // SAFETY: the caller of this method proves that the device that used the run is
        // stopped, that no CPU and no other mapping reaches it and that no published
        // handle of the extent is left. That is exactly the proof
        // `NonCacheableAllocation::release` needs, so it is forwarded unchanged; this
        // wrapper owns no access to the run and keeps no copy of its extent.
        unsafe { lease.release() }.map_err(map_mm_error)
    }
}

impl_trait! {
    impl Klib for KlibImpl {
        /// Map a physical region by delegating to the memory manager (`axmm`).
        ///
        /// This function forwards the request to `ax_mm::iomap` and returns the
        /// resulting virtual address wrapped in a `KlibResult`.
        fn mem_iomap(addr: PhysAddr, size: usize) -> KlibResult<VirtAddr> {
            #[cfg(all(feature = "host-test", not(target_os = "none")))]
            if let Some(result) = try_host_iomap(addr, size) {
                return result;
            }
            #[cfg(feature = "paging")]
            {
                ax_mm::iomap(addr, size).map_err(map_mm_error)
            }
            #[cfg(not(feature = "paging"))]
            {
                let _ = (addr, size);
                Err(KlibError::Unsupported)
            }
        }

        fn mem_virt_to_phys(addr: VirtAddr) -> PhysAddr {
            ax_plat::mem::virt_to_phys(addr)
        }

        fn dma_prove_contiguous_wb_ram(addr: VirtAddr, size: usize) -> Option<PhysAddr> {
            #[cfg(all(
                feature = "paging",
                not(all(feature = "host-test", not(target_os = "none")))
            ))]
            {
                prove_contiguous_wb_ram(addr, size)
            }
            #[cfg(not(all(
                feature = "paging",
                not(all(feature = "host-test", not(target_os = "none")))
            )))]
            {
                let _ = (addr, size);
                None
            }
        }

        fn dma_has_cache_maintenance() -> bool {
            ax_plat::mem::has_dma_cache_maintenance()
        }

        fn dma_cache_clean(addr: VirtAddr, size: usize) {
            dma_cache_range(ax_plat::mem::DCacheOp::Clean, addr, size);
        }

        fn dma_cache_invalidate(addr: VirtAddr, size: usize) {
            dma_cache_range(ax_plat::mem::DCacheOp::Invalidate, addr, size);
        }

        fn dma_cache_clean_invalidate(addr: VirtAddr, size: usize) {
            dma_cache_range(ax_plat::mem::DCacheOp::CleanInvalidate, addr, size);
        }

        /// Allocates one non-cacheable run from the provider this kernel installed.
        ///
        /// `ax-mm` owns the one capability that may convert direct-map leaves and the
        /// proof behind it, so this bridge performs no attribute switch of its own: it
        /// asks the provider and wraps the lease it receives. Without a provider the
        /// request is refused as unsupported instead of being served with write-back
        /// pages, an uncached alias of them or a fixed pool.
        fn dma_alloc_non_cacheable(
            request: PageRequest,
        ) -> KlibResult<Box<dyn NonCacheableDmaOwner>> {
            #[cfg(feature = "paging")]
            {
                allocate_non_cacheable_owner(request)
            }
            #[cfg(not(feature = "paging"))]
            {
                let _ = request;
                Err(KlibError::Unsupported)
            }
        }

        fn time_busy_wait(dur: Duration) {
            ax_time::busy_wait(dur);
        }

        fn time_monotonic_nanos() -> u64 {
            ax_time::monotonic_time_nanos()
        }

        fn time_try_init_epoch_offset(epoch_time_nanos: u64) -> bool {
            ax_time::try_init_epoch_offset(epoch_time_nanos)
        }

        /// Retain the legacy ABI only for CPU-local control. Managed
        /// devices use the registration-handle enable and disable operations.
        fn irq_set_enable(_irq: IrqId, _enabled: bool) -> KlibResult {
            ax_irq::set_local_irq_enabled(_irq, _enabled).map_err(map_irq_error)
        }

        fn irq_request_shared(
            _irq: IrqId,
            _handler: BoxedIrqHandler,
        ) -> KlibResult<IrqHandle> {
            ax_irq::request_shared_irq(_irq, _handler).map_err(map_irq_error)
        }

        fn irq_request_shared_disabled(
            _irq: IrqId,
            _handler: BoxedIrqHandler,
        ) -> KlibResult<IrqHandle> {
            ax_irq::request_irq(
                _irq,
                ax_irq::IrqRequest::new(_handler)
                    .share_mode(ax_irq::ShareMode::Shared)
                    .auto_enable(ax_irq::AutoEnable::No),
            )
            .map_err(map_irq_error)
        }

        fn irq_request_percpu(
            _irq: IrqId,
            _cpus: IrqCpuMask,
            _handler: ConcurrentBoxedIrqHandler,
        ) -> KlibResult<IrqHandle> {
            ax_irq::request_percpu_irq(_irq, _cpus, _handler).map_err(map_irq_error)
        }

        fn irq_free(_handle: IrqHandle) -> KlibResult {
            ax_irq::free_irq(_handle).map_err(map_irq_error)
        }

        fn irq_enable(_handle: IrqHandle) -> KlibResult {
            ax_irq::enable_irq(_handle).map_err(map_irq_error)
        }

        fn irq_disable(_handle: IrqHandle) -> KlibResult {
            ax_irq::disable_irq(_handle).map_err(map_irq_error)
        }

        unsafe fn irq_run_on_cpu_sync(
            _cpu: IrqCpuId,
            _f: unsafe fn(*mut ()),
            _arg: *mut (),
        ) -> Result<(), IrqError> {
            unsafe { ax_irq::run_on_cpu_sync(_cpu, _f, _arg) }
        }

        /// Resolves a firmware CPU id (the FDT cpu node `reg`) to the runtime
        /// logical CPU index via the platform topology mapping, which is the
        /// same list the kernel used to assign per-CPU state (boot hart first,
        /// then the remaining firmware cpu ids).
        fn cpu_resolve_logical_index(hardware_id: usize) -> Option<usize> {
            ax_plat::cpu::resolve_cpu_index(hardware_id)
        }
    }
}

#[cfg(all(
    feature = "paging",
    not(all(feature = "host-test", not(target_os = "none")))
))]
fn prove_contiguous_wb_ram(addr: VirtAddr, size: usize) -> Option<PhysAddr> {
    use ax_memory_addr::PAGE_SIZE_4K;

    if size == 0 || !ax_mm::kernel_aspace_initialized() {
        return None;
    }
    let va_start = addr.as_usize();
    let va_end = va_start.checked_add(size)?;
    let direct_offset = ax_plat::mem::phys_to_virt(PhysAddr::from_usize(0)).as_usize();
    let pa_start = va_start.checked_sub(direct_offset)?;
    let pa_end = pa_start.checked_add(size)?;
    if !range_in_single_wb_ram_region(pa_start, pa_end) {
        return None;
    }
    let last_offset = size - 1;
    let pa_last = pa_start + last_offset;
    let va_last = va_start + last_offset;
    if ax_plat::mem::phys_to_virt(PhysAddr::from_usize(pa_start)) != addr
        || ax_plat::mem::virt_to_phys(addr).as_usize() != pa_start
        || ax_plat::mem::phys_to_virt(PhysAddr::from_usize(pa_last)).as_usize() != va_last
        || ax_plat::mem::virt_to_phys(VirtAddr::from_usize(va_last)).as_usize() != pa_last
    {
        return None;
    }
    if !kernel_page_table_maps_wb_ram(va_start, va_end, pa_start, PAGE_SIZE_4K) {
        return None;
    }
    Some(PhysAddr::from_usize(pa_start))
}

#[cfg(all(
    feature = "paging",
    not(all(feature = "host-test", not(target_os = "none")))
))]
fn range_in_single_wb_ram_region(pa_start: usize, pa_end: usize) -> bool {
    use ax_plat::mem::MemRegionFlags;

    ax_plat::mem::memory_regions().any(|region| {
        let flags = region.flags;
        let is_wb_ram = flags.contains(MemRegionFlags::READ | MemRegionFlags::WRITE)
            && flags.intersects(MemRegionFlags::FREE | MemRegionFlags::RECLAIMABLE)
            && !flags.intersects(
                MemRegionFlags::DEVICE | MemRegionFlags::UNCACHED | MemRegionFlags::NO_MAP,
            );
        if !is_wb_ram {
            return false;
        }
        let region_start = region.paddr.as_usize();
        let Some(region_end) = region_start.checked_add(region.size) else {
            return false;
        };
        region_start <= pa_start && pa_end <= region_end
    })
}

#[cfg(all(
    feature = "paging",
    not(all(feature = "host-test", not(target_os = "none")))
))]
fn kernel_page_table_maps_wb_ram(
    va_start: usize,
    va_end: usize,
    pa_start: usize,
    page_size: usize,
) -> bool {
    use ax_mm::paging::MappingFlags;

    let mask = page_size - 1;
    let page_start = va_start & !mask;
    let Some(page_end) = va_end.checked_add(mask).map(|end| end & !mask) else {
        return false;
    };
    let expected_pa_base = pa_start & !mask;
    let Some(aspace) = ax_mm::kernel_aspace().try_lock_irqsave() else {
        return false;
    };
    let mut cursor = page_start;
    while cursor < page_end {
        let va = VirtAddr::from_usize(cursor);
        if !aspace.contains_range(va, page_size) {
            return false;
        }
        let Ok(paddr) = aspace.translate(va) else {
            return false;
        };
        let Ok((flags, leaf_size)) = aspace.mapping_attributes(va) else {
            return false;
        };
        let offset = cursor - page_start;
        if expected_pa_base.checked_add(offset) != Some(paddr.as_usize()) {
            return false;
        }
        if !flags.contains(MappingFlags::READ | MappingFlags::WRITE)
            || flags.intersects(
                MappingFlags::DEVICE
                    | MappingFlags::UNCACHED
                    | MappingFlags::EXECUTE
                    | MappingFlags::USER,
            )
        {
            return false;
        }
        let step = if leaf_size >= page_size && leaf_size.is_power_of_two() {
            leaf_size - (cursor & (leaf_size - 1))
        } else {
            page_size
        };
        let Some(next) = cursor.checked_add(step) else {
            return false;
        };
        cursor = next;
    }
    true
}
