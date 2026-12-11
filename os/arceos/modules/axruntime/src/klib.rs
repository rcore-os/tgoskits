//! Platform implementation of the `axklib::Klib` trait.
//!
//! This crate provides the platform-side glue that implements the small set
//! of kernel helper functions defined in `axklib`. The implementation is
//! intentionally minimal: it forwards memory mapping requests to `axmm`,
//! delegates timing to `ax-hal`, and wires IRQ operations to `ax-hal`.
//!
//! The implementation uses the `impl_trait!` helper to generate the FFI
//! shims expected by consumers. Documentation here focuses on the behavior
//! and expectations of each exported function.

use alloc::boxed::Box;
#[cfg(feature = "paging")]
use core::mem::MaybeUninit;
use core::{ptr::NonNull, time::Duration};

#[cfg(feature = "paging")]
use ax_alloc::PageSegment;
#[cfg(feature = "paging")]
use ax_memory_addr::MemoryAddr;
use axklib::{
    BoxedIrqHandler, ConcurrentBoxedIrqHandler, DmaCoherentMappingOutcome, IrqCpuId, IrqCpuMask,
    IrqError, IrqHandle, IrqId, KlibError, KlibResult, PageRequest, PhysAddr, VirtAddr,
    dma::NonCacheableDmaOwner, klib::impl_trait,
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
            ax_hal::cache::TlbShootdownError::CpuOffline
            | ax_hal::cache::TlbShootdownError::Unsupported => KlibError::Unsupported,
            ax_hal::cache::TlbShootdownError::Timeout => KlibError::TimedOut,
            ax_hal::cache::TlbShootdownError::Platform => KlibError::Io,
            ax_hal::cache::TlbShootdownError::GenerationExhausted => KlibError::BadState,
        },
    }
}

#[cfg(feature = "paging")]
fn dma_coherent_range(addr: NonNull<u8>, size: usize) -> Option<(VirtAddr, usize)> {
    if size == 0 {
        return None;
    }

    let addr = VirtAddr::from_usize(addr.as_ptr() as usize);
    let start = addr.align_down_4k();
    let end = (addr + size).align_up_4k();
    Some((start, end - start))
}

fn map_irq_error(err: IrqError) -> KlibError {
    match err {
        IrqError::InvalidIrq | IrqError::InvalidCpu => KlibError::InvalidInput,
        IrqError::CpuOffline | IrqError::Unsupported => KlibError::Unsupported,
        IrqError::Timeout => KlibError::TimedOut,
        IrqError::Busy | IrqError::InIrqContext => KlibError::ResourceBusy,
        IrqError::NoMemory => KlibError::NoMemory,
        IrqError::NotFound => KlibError::NotFound,
        IrqError::Controller => KlibError::Io,
    }
}

fn dma_cache_range(op: ax_hal::mem::DCacheOp, addr: VirtAddr, size: usize) {
    ax_hal::mem::dcache_range(op, addr, size);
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
            ax_hal::mem::virt_to_phys(addr)
        }

        fn dma_has_cache_maintenance() -> bool {
            ax_hal::mem::has_dma_cache_maintenance()
        }

        fn dma_cache_clean(addr: VirtAddr, size: usize) {
            dma_cache_range(ax_hal::mem::DCacheOp::Clean, addr, size);
        }

        fn dma_cache_invalidate(addr: VirtAddr, size: usize) {
            dma_cache_range(ax_hal::mem::DCacheOp::Invalidate, addr, size);
        }

        fn dma_cache_clean_invalidate(addr: VirtAddr, size: usize) {
            dma_cache_range(ax_hal::mem::DCacheOp::CleanInvalidate, addr, size);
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

        fn mem_map_dma_coherent_uncached(
            addr: NonNull<u8>,
            size: usize,
        ) -> DmaCoherentMappingOutcome {
            #[cfg(feature = "paging")]
            {
                let Some((start, size)) = dma_coherent_range(addr, size) else {
                    return DmaCoherentMappingOutcome::Mapped(addr);
                };

                ax_hal::mem::dma_coherent_before_map_uncached(start, size);
                let paddr = ax_hal::mem::virt_to_phys(start);
                let alias = match crate::kernel_mapping::map_dma_coherent_alias(paddr, size) {
                    Ok(alias) => alias,
                    Err(crate::kernel_mapping::MappingTransactionError::NotStarted(err)) => {
                        return DmaCoherentMappingOutcome::NotStarted(
                            crate::error::runtime_error_to_klib_error(err),
                        );
                    }
                };
                ax_hal::mem::dma_coherent_after_mapping_update();
                DmaCoherentMappingOutcome::Mapped(alias)
            }
            #[cfg(not(feature = "paging"))]
            {
                let _ = (addr, size);
                DmaCoherentMappingOutcome::NotStarted(KlibError::Unsupported)
            }
        }

        fn mem_unmap_dma_coherent(addr: NonNull<u8>, size: usize) -> KlibResult {
            #[cfg(feature = "paging")]
            {
                let Some((start, size)) = dma_coherent_range(addr, size) else {
                    return Ok(());
                };

                ax_hal::mem::dma_coherent_before_unmap_uncached(start, size);
                crate::kernel_mapping::unmap_dma_coherent_alias(addr, size)
                .map_err(crate::error::runtime_error_to_klib_error)?;
                ax_hal::mem::dma_coherent_after_mapping_update();
                Ok(())
            }
            #[cfg(not(feature = "paging"))]
            {
                let _ = (addr, size);
                Err(KlibError::Unsupported)
            }
        }

        /// Busy-wait for the given duration by calling into `ax-hal`.
        ///
        /// Short delays are serviced by the hardware abstraction layer's
        /// busy-wait implementation. This is suitable for small spin waits
        /// but should not be used for long sleeps.
        fn time_busy_wait(dur: Duration) {
            ax_hal::time::busy_wait(dur);
        }

        fn time_monotonic_nanos() -> u64 {
            ax_hal::time::monotonic_time_nanos()
        }

        fn time_try_init_epoch_offset(epoch_time_nanos: u64) -> bool {
            ax_hal::time::try_init_epoch_offset(epoch_time_nanos)
        }

        /// Enable or disable the specified IRQ line.
        ///
        /// This forwards to `ax_hal::irq::set_enable`.
        fn irq_set_enable(_irq: IrqId, _enabled: bool) -> KlibResult {
            ax_hal::irq::set_enable(_irq, _enabled).map_err(map_irq_error)
        }

        fn irq_request_shared(
            _irq: IrqId,
            _handler: BoxedIrqHandler,
        ) -> KlibResult<IrqHandle> {
            ax_hal::irq::request_shared_irq(_irq, _handler).map_err(map_irq_error)
        }

        fn irq_request_shared_disabled(
            _irq: IrqId,
            _handler: BoxedIrqHandler,
        ) -> KlibResult<IrqHandle> {
            ax_hal::irq::request_irq(
                _irq,
                ax_hal::irq::IrqRequest::new(_handler)
                    .share_mode(ax_hal::irq::ShareMode::Shared)
                    .auto_enable(ax_hal::irq::AutoEnable::No),
            )
            .map_err(map_irq_error)
        }

        fn irq_request_percpu(
            _irq: IrqId,
            _cpus: IrqCpuMask,
            _handler: ConcurrentBoxedIrqHandler,
        ) -> KlibResult<IrqHandle> {
            ax_hal::irq::request_percpu_irq(_irq, _cpus, _handler).map_err(map_irq_error)
        }

        fn irq_free(_handle: IrqHandle) -> KlibResult {
            ax_hal::irq::free_irq(_handle).map_err(map_irq_error)
        }

        fn irq_enable(_handle: IrqHandle) -> KlibResult {
            ax_hal::irq::enable_irq(_handle).map_err(map_irq_error)
        }

        fn irq_disable(_handle: IrqHandle) -> KlibResult {
            ax_hal::irq::disable_irq(_handle).map_err(map_irq_error)
        }

        unsafe fn irq_run_on_cpu_sync(
            _cpu: IrqCpuId,
            _f: unsafe fn(*mut ()),
            _arg: *mut (),
        ) -> Result<(), IrqError> {
            unsafe { ax_hal::irq::run_on_cpu_sync(_cpu, _f, _arg) }
        }

        /// Resolves a firmware CPU id (the FDT cpu node `reg`) to the runtime
        /// logical CPU index via the platform topology mapping, which is the
        /// same list the kernel used to assign per-CPU state (boot hart first,
        /// then the remaining firmware cpu ids).
        fn cpu_resolve_logical_index(hardware_id: usize) -> Option<usize> {
            ax_hal::topology::resolve_cpu_index(hardware_id)
        }
    }
}

#[cfg(all(test, not(feature = "paging")))]
mod tests {
    use axklib::Klib;

    use super::*;

    #[test]
    fn coherent_mapping_reports_not_started_without_paging() {
        assert_eq!(
            KlibImpl::mem_map_dma_coherent_uncached(
                NonNull::new(0x1000 as *mut u8).unwrap(),
                0x1000,
            ),
            DmaCoherentMappingOutcome::NotStarted(KlibError::Unsupported)
        );
    }
}
