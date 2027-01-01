//! Direct DMA backend bound to one verified set of physical windows.
//!
//! A direct device consumes physical addresses, but the platform bus may expose
//! them through several windows that translate physical ranges into device ranges.
//! This backend owns one set of proven windows together with the coherency and the
//! constraint ceiling reported for one DMA requester. Nothing here guesses a
//! translation: an identity window exists only when the caller built one, and a
//! buffer is never treated as contiguous because its CPU pointer looks contiguous.
//!
//! Every buffer is planned by [`DirectPagePlan`], which places whole blocks of pages
//! inside a single window and translates the result through that same window. The
//! device address of an extent therefore comes from the window while its physical
//! address comes from the owner the page allocator returned; the two spaces are
//! never substituted for each other.
//!
//! Each published handle that owns storage carries the owner of what it describes
//! in its private release record: [`WriteBackPages`] for a cacheable contiguous
//! allocation, [`CoherentMapping`] for a non-cacheable coherent allocation and
//! [`BouncePages`] for the independent pages of a bounced streaming mapping.
//! Borrowed streaming ranges that are proven to be contiguous write-back RAM
//! inside one direct window (with exclusive cache-line bounds for non-coherent
//! devices) are mapped in place without a bounce buffer or release owner. A
//! release looks the record up by its type, so a handle of another path never
//! frees memory through the wrong protocol: an unmatched handle keeps its owner,
//! and those pages stay quarantined.
//!
//! Cache maintenance belongs to the paths that hand cacheable memory to a
//! non-coherent device, namely write-back contiguous allocations and streaming
//! mappings (in-place or bounced). It uses only the platform's real operations
//! ([`crate::Klib::dma_cache_clean`] and its two siblings); a barrier never replaces
//! one. A platform that reports no maintenance is refused on those paths, while a
//! genuine non-cacheable coherent allocation carries its own attributes and is
//! neither maintained nor copied by this backend.

use alloc::{boxed::Box, sync::Arc};
use core::{
    alloc::Layout,
    any::Any,
    mem::MaybeUninit,
    num::{NonZeroU64, NonZeroUsize},
    ptr::NonNull,
};

use ax_alloc::{OwnedPages, PageSegment};
use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, VirtAddr};
use dma_api::{
    CacheOps, DeviceDma, DirectWindows, DmaAddr, DmaAllocHandle, DmaAllocation, DmaBinding,
    DmaCache, DmaCoherency, DmaConstraints, DmaDeviceInfo, DmaDirection, DmaDomainId, DmaError,
    DmaMapHandle, DmaPhysAddr, DmaStreaming,
};
use mbarrier::mb;

use super::{
    DirectPagePlan,
    placement::{boundary_period, normalized_align},
};
use crate::{KlibError, KlibResult};

/// Owner of one non-cacheable CPU mapping of DMA backing pages.
///
/// A platform provides this owner through [`crate::Klib::dma_alloc_non_cacheable`].
///
/// # Safety
///
/// The DMA backend writes to the addresses this owner reports and gives the extent
/// to a device, so an implementation must be truthful about both:
///
/// - [`Self::segment`] must be the real canonical non-cacheable CPU mapping of the
///   pages it owns: page aligned, physically contiguous over the complete run, with
///   the extent and the memory attributes the platform actually holds.
/// - [`Self::release`] must be the only path that returns that extent. Dropping the
///   owner must neither restore the attributes nor hand the pages to anything else,
///   and a failed release must stay quarantined and be reported instead of being
///   retried or recycled.
pub unsafe trait NonCacheableDmaOwner: Send + 'static {
    /// Returns the non-cacheable run backing the allocation.
    fn segment(&self) -> PageSegment;

    /// Gives the run back to the platform.
    ///
    /// # Safety
    ///
    /// The device, the CPU and every other mapping must have stopped accessing the
    /// pages: the device that used them is already stopped and no published handle
    /// of the extent is left.
    unsafe fn release(self: Box<Self>) -> KlibResult;
}

/// Binds one direct DMA backend to the proven window set of a requester.
///
/// The returned capability owns the only backend instance and reserves one unique
/// device scope. Further capabilities are derived by cloning it or by restricting it
/// with [`DeviceDma::with_constraints`], which keeps that scope; two separately bound
/// capabilities stay distinct devices even when their descriptions are identical, so
/// a capability can never be recognised by its metadata alone.
///
/// # Safety
///
/// The caller must have probed the requester itself:
///
/// - `windows` must hold proven windows only: every window, and every segment it
///   claims, has to be genuinely reachable by this requester with exactly the given
///   translation. A window that is left out only costs usable capacity, while an
///   invented, identity or widened window lets the device touch memory that no
///   platform description covers, so only that direction is unsound.
/// - `coherency` must state the real snooping behaviour of the requester, because it
///   decides whether CPU ownership transitions are performed at all.
/// - `constraints` must hold the real upper bounds of the requester. Every allocation
///   keeps them even when a caller asks for more room through `with_constraints`, so
///   a bound that is too wide here cannot be repaired later.
pub unsafe fn bind_direct(
    windows: DirectWindows,
    coherency: DmaCoherency,
    constraints: DmaConstraints,
) -> Result<DeviceDma, DmaError> {
    // The ceiling is stored in its normalized form, so every later intersection
    // starts from a value the mask arithmetic can express.
    let constraints = DmaConstraints {
        align: normalized_align(constraints.align)?,
        ..constraints
    };
    if let Some(boundary) = constraints.boundary {
        boundary_period(boundary, 0)?;
    }
    let backend = Arc::try_new(DirectDma {
        windows,
        coherency,
        bounds: constraints,
    })
    .map_err(|_| DmaError::NoMemory)?;
    let info = DmaDeviceInfo::new(DmaDomainId::Direct, coherency, constraints);
    DeviceDma::new_shared(info, backend)
}

/// One direct DMA backend bound to a proven window set.
struct DirectDma {
    /// Proven window set of the requester, never extended after binding.
    windows: DirectWindows,
    /// Cache coherency reported for the requester.
    coherency: DmaCoherency,
    /// Constraint ceiling captured at bind time.
    ///
    /// [`DeviceDma::with_constraints`] can replace the device constraints later with
    /// a wider description, so every request is intersected with this ceiling instead
    /// of trusting the request.
    bounds: DmaConstraints,
}

/// Unpublished streaming storage and the addresses derived from its owner.
struct BounceAllocation {
    cpu: NonNull<u8>,
    device: DmaAddr,
    owner: Box<BouncePages>,
}

// SAFETY: successful handles retain their unique backing until retirement;
// failed retirement leaves the backing quarantined instead of reusing it.
unsafe impl DmaAllocation for DirectDma {
    fn page_size(&self) -> usize {
        PAGE_SIZE_4K
    }

    unsafe fn alloc_contiguous(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        if layout.size() == 0 {
            return Ok(empty_handle(layout));
        }
        self.require_cache_maintenance()?;
        let constraints = self.constrain(constraints, layout.size())?;
        self.allocate_write_back(constraints, layout)
    }

    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        if handle.size() == 0 {
            // No page and no record exist for a zero-sized request.
            return Ok(());
        }
        // SAFETY: the handle was created by `allocate_write_back`, which owns the
        // only release record of these pages.
        // A recovered record releases the pages through `Drop`; a handle of another
        // path matches no record, so its owner stays alive and the pages stay
        // quarantined instead of being freed through the wrong protocol.
        unsafe { handle.into_backend_owner::<WriteBackPages>() }
            .map(drop)
            .map_err(|_| DmaError::UnmapFailed)
    }

    unsafe fn alloc_coherent(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        if layout.size() == 0 {
            return Ok(empty_handle(layout));
        }
        // A non-cacheable allocation is ready once the platform mapping exists, so
        // the write-back maintenance requirement does not apply to it.
        let constraints = self.constrain(constraints, layout.size())?;
        self.allocate_non_cacheable(constraints, layout)
    }

    unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        // SAFETY: the caller has retired all access to this handle.
        unsafe { release_nc(handle) }
    }
}

// SAFETY: mappings retain their device backing until retirement, and borrowed
// caller buffers remain separate from any translation retained on failure.
unsafe impl DmaStreaming for DirectDma {
    unsafe fn map_streaming(
        &self,
        constraints: DmaConstraints,
        addr: NonNull<u8>,
        size: NonZeroUsize,
        _direction: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError> {
        // A mapping is a device range like any other, so the bounds from binding still
        // cap it: a restricted capability cannot obtain a wider mask, alignment or
        // boundary by mapping a borrowed buffer.
        let constraints = self.constrain(constraints, size.get())?;
        let layout = Layout::from_size_align(size.get(), constraints.align)?;
        self.require_cache_maintenance()?;
        if let Some(dma_addr) = self.try_map_inplace(constraints, addr, size) {
            // SAFETY: `try_map_inplace` proved the complete range is contiguous
            // write-back RAM inside one direct window and satisfies `constraints`
            // (plus exclusive cache-line bounds for non-coherent devices). The
            // caller retains buffer ownership for the mapping lifetime, and the
            // handle carries neither a bounce buffer nor a release owner.
            return Ok(unsafe { DmaMapHandle::new(addr, dma_addr, layout, None) });
        }
        let BounceAllocation {
            cpu: bounce,
            device: dma_addr,
            owner,
        } = self.allocate_bounce(constraints, layout)?;
        // SAFETY: `bounce` is the CPU mapping of the bounce owner moved into this
        // handle, and `addr` stays caller-owned for the mapping lifetime by the
        // `DmaStreaming` contract. The handle publishes the bounce pages as its device
        // buffer, so the borrowed source never reaches the device and never has to
        // survive a failed release.
        Ok(unsafe { DmaMapHandle::new_with_owner(addr, dma_addr, layout, Some(bounce), owner) })
    }

    unsafe fn unmap_streaming(&self, handle: DmaMapHandle) -> Result<(), DmaError> {
        // A mapping is released without copying: the sync protocol already moved the
        // bytes in the declared direction.
        //
        // In-place streaming handles publish neither a bounce buffer nor a release
        // owner. Handles with `bounce_ptr` set must surrender their `BouncePages`
        // record so mismatched handles stay quarantined.
        if handle.bounce_ptr().is_none() {
            return Ok(());
        }
        // SAFETY: bounce handles created by `map_streaming` own the only release
        // record of their bounce pages.
        unsafe { handle.into_backend_owner::<BouncePages>() }
            .map(drop)
            .map_err(|_| DmaError::UnmapFailed)
    }
}

impl DmaBinding for DirectDma {
    fn domain_id(&self) -> DmaDomainId {
        // The windows translate physical addresses into device addresses, but the
        // backend installs no translation of its own: the device still reaches
        // memory, not an IOMMU domain.
        DmaDomainId::Direct
    }

    fn direct_placement(
        &self,
        size: NonZeroUsize,
        constraints: DmaConstraints,
    ) -> Result<(&DirectWindows, DmaConstraints), DmaError> {
        Ok((&self.windows, self.constrain(constraints, size.get())?))
    }
}

impl DmaCache for DirectDma {
    fn cache_ops(&self) -> Option<&dyn CacheOps> {
        crate::klib::dma_has_cache_maintenance().then_some(self)
    }
}

impl CacheOps for DirectDma {
    unsafe fn flush(&self, addr: NonNull<u8>, size: usize) {
        if size == 0 {
            return;
        }
        // The barrier orders this CPU's earlier stores before the maintenance
        // operation; the write-back itself is the platform's real cache operation.
        mb();
        crate::klib::dma_cache_clean(VirtAddr::from_usize(addr.as_ptr() as usize), size);
    }

    unsafe fn invalidate(&self, addr: NonNull<u8>, size: usize) {
        if size == 0 {
            return;
        }
        crate::klib::dma_cache_invalidate(VirtAddr::from_usize(addr.as_ptr() as usize), size);
        mb();
    }

    unsafe fn flush_invalidate(&self, addr: NonNull<u8>, size: usize) {
        if size == 0 {
            return;
        }
        mb();
        crate::klib::dma_cache_clean_invalidate(VirtAddr::from_usize(addr.as_ptr() as usize), size);
        mb();
    }
}

impl DirectDma {
    /// Intersects one request with the constraint ceiling captured at binding.
    ///
    /// The intersection keeps both sides of every limit: the stronger alignment, the
    /// narrower address mask, and the shorter of two periodic boundaries, segment
    /// sizes and segment counts. Each alignment and each boundary is validated on its
    /// own before the two are combined, because combining first would rewrite an
    /// unexpressible bound into an expressible one and then check the rewritten value
    /// instead of the requested one.
    fn constrain(
        &self,
        requested: DmaConstraints,
        transfer: usize,
    ) -> Result<DmaConstraints, DmaError> {
        let align = normalized_align(self.bounds.align)?.max(normalized_align(requested.align)?);
        for constraints in [self.bounds, requested] {
            if let Some(boundary) = constraints.boundary {
                boundary_period(boundary, transfer)?;
            }
        }
        Ok(DmaConstraints {
            align,
            ..self.bounds.intersect(requested)
        })
    }

    /// Refuses cacheable memory for a non-coherent device without real maintenance.
    ///
    /// Only the paths that hand cacheable memory to such a device call this: a
    /// non-cacheable allocation carries its own attributes and needs no transition,
    /// so its readiness is the platform mapping owner's responsibility.
    fn require_cache_maintenance(&self) -> Result<(), DmaError> {
        if self.coherency == DmaCoherency::NonCoherent && self.cache_ops().is_none() {
            return Err(DmaError::Unsupported("cache maintenance"));
        }
        Ok(())
    }

    /// Allocates one cacheable contiguous allocation.
    fn allocate_write_back(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        let plan = DirectPagePlan::new(&self.windows, constraints, layout)?;
        let (pages, dma_addr) = plan.allocate()?;
        let Some(segment) = pages.contiguous_segment() else {
            // The planner only returns single-block owners, so this owner cannot
            // describe the plan; dropping it returns the pages to the allocator.
            return Err(DmaError::NoMemory);
        };
        let cpu_addr = cpu_pointer(segment)?;
        let physical_addr = DmaPhysAddr::new(segment.physical_start.as_usize() as u64);
        // The record moves into the handle and is the only thing that can release
        // these pages afterwards.
        let owner: Box<dyn Any + Send> =
            Box::try_new(WriteBackPages { _pages: pages }).map_err(|_| DmaError::NoMemory)?;
        // SAFETY: the record owns the pages the planner allocated for this complete
        // layout. `cpu_addr` and `physical_addr` are that owner's CPU mapping and
        // proven physical start, never the device address, and `dma_addr` is the
        // window translation of exactly those pages.
        Ok(unsafe {
            DmaAllocHandle::new_contiguous_physical_with_owner(
                cpu_addr,
                cpu_addr,
                physical_addr,
                dma_addr,
                layout,
                owner,
            )
        })
    }

    /// Allocates one non-cacheable allocation.
    fn allocate_non_cacheable(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        let plan = DirectPagePlan::new(&self.windows, constraints, layout)?;
        allocate_nc(layout, &plan)
    }

    /// Attempts to validate a borrowed range for zero-copy in-place streaming DMA.
    fn try_map_inplace(
        &self,
        constraints: DmaConstraints,
        addr: NonNull<u8>,
        size: NonZeroUsize,
    ) -> Option<DmaAddr> {
        // `Klib` does not expose platform dcache line granularity yet, so
        // non-coherent devices conservatively require full-page exclusive bounds.
        resolve_inplace_dma_addr(
            &self.windows,
            self.coherency,
            constraints,
            addr,
            size,
            PAGE_SIZE_4K,
            crate::klib::dma_prove_contiguous_wb_ram,
        )
    }

    /// Allocates the independent bounce pages of one streaming mapping.
    fn allocate_bounce(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<BounceAllocation, DmaError> {
        let plan = DirectPagePlan::new(&self.windows, constraints, layout)?;
        let (mut pages, dma_addr) = plan.allocate()?;
        let Some(segment) = pages.contiguous_segment() else {
            return Err(DmaError::NoMemory);
        };
        let bounce = cpu_pointer(segment)?;
        // Every byte of the transfer gets defined contents, so a device that writes
        // only part of the mapping cannot expose a previous owner's data.
        pages.zero();
        let owner = Box::try_new(BouncePages { _pages: pages }).map_err(|_| DmaError::NoMemory)?;
        Ok(BounceAllocation {
            cpu: bounce,
            device: dma_addr,
            owner,
        })
    }
}

/// Release record of one cacheable contiguous allocation.
///
/// The pages are only dropped: the allocator that served the plan takes them back,
/// and the record exists to be recovered by type, never by address.
struct WriteBackPages {
    _pages: OwnedPages,
}

/// Release record of one non-cacheable coherent allocation.
struct CoherentMapping(Box<dyn NonCacheableDmaOwner>);

/// Release record of the bounce pages of one streaming mapping.
struct BouncePages {
    _pages: OwnedPages,
}

/// Validates whether a borrowed buffer can be mapped directly through `windows`.
///
/// Non-coherent devices require both ends of the virtual and physical intervals
/// to be aligned to `cache_granularity` so cache maintenance never shares a line
/// with adjacent memory. Coherent devices relax only that cache-line rule; they
/// still require the write-back RAM proof and full window/constraint validation.
fn resolve_inplace_dma_addr(
    windows: &DirectWindows,
    coherency: DmaCoherency,
    constraints: DmaConstraints,
    addr: NonNull<u8>,
    size: NonZeroUsize,
    cache_granularity: usize,
    prove_wb_ram: impl FnOnce(VirtAddr, usize) -> Option<PhysAddr>,
) -> Option<DmaAddr> {
    let va_start = addr.as_ptr() as usize;
    let va_end = va_start.checked_add(size.get())?;
    if coherency == DmaCoherency::NonCoherent
        && !cache_span_aligned(va_start, va_end, cache_granularity)
    {
        return None;
    }
    let phys = prove_wb_ram(VirtAddr::from_usize(va_start), size.get())?;
    let size_u64 = u64::try_from(size.get()).ok()?;
    let phys_start = phys.as_usize() as u64;
    let phys_end = phys_start.checked_add(size_u64)?;
    if coherency == DmaCoherency::NonCoherent
        && !cache_span_aligned_u64(phys_start, phys_end, cache_granularity as u64)
    {
        return None;
    }
    let len = NonZeroU64::new(size_u64)?;
    windows
        .map_range(DmaPhysAddr::new(phys_start), len, constraints)
        .ok()
}

fn cache_span_aligned(start: usize, end: usize, granularity: usize) -> bool {
    granularity != 0
        && granularity.is_power_of_two()
        && start.is_multiple_of(granularity)
        && end.is_multiple_of(granularity)
}

fn cache_span_aligned_u64(start: u64, end: u64, granularity: u64) -> bool {
    granularity != 0
        && granularity.is_power_of_two()
        && start.is_multiple_of(granularity)
        && end.is_multiple_of(granularity)
}

/// Converts the CPU address of one allocated segment into a non-null pointer.
///
/// An allocator that hands out a null mapping has not provided a usable
/// allocation, so the request fails before anything is published.
fn cpu_pointer(segment: PageSegment) -> Result<NonNull<u8>, DmaError> {
    NonNull::new(segment.virtual_start.as_usize() as *mut u8).ok_or(DmaError::NoMemory)
}

/// Builds the handle of a zero-sized request.
///
/// A zero-sized layout describes no byte, so the allocation owns no page, needs no
/// translation and publishes device address zero. The CPU pointer is dangling but
/// satisfies the layout's alignment, and no release record exists because there is
/// nothing to release. Numerical address zero is a legal address, so it is never
/// taken as evidence that no page exists.
fn empty_handle(layout: Layout) -> DmaAllocHandle {
    let cpu_addr =
        NonNull::new(layout.align() as *mut u8).expect("a layout alignment is never zero");
    // SAFETY: no byte is described by the layout, so no allocation, mapping or
    // owner exists that a later deallocation could release.
    unsafe { DmaAllocHandle::new(cpu_addr, cpu_addr, DmaAddr::from(0), layout) }
}

/// Acquire one canonical NC run, then validate its device-specific translation
/// before publishing either address.
fn allocate_nc(layout: Layout, plan: &DirectPagePlan<'_>) -> Result<DmaAllocHandle, DmaError> {
    // The record is reserved before the platform installs the mapping: no
    // allocation may fail after that point, because losing the record would leave
    // an extent that no release path can find.
    let mut record: Box<MaybeUninit<CoherentMapping>> =
        Box::try_new_uninit().map_err(|_| DmaError::NoMemory)?;
    let owner = ax_alloc::allocate_from_candidates(
        || plan.page_requests(),
        |request| match crate::klib::dma_alloc_non_cacheable(request) {
            Err(KlibError::NoMemory) => None,
            result => Some(result),
        },
    )
    .ok_or(DmaError::NoMemory)?
    .map_err(non_cacheable_error)?;
    let segment = owner.segment();
    // The extent comes from the platform, so its shape is revalidated instead of
    // trusted: a shorter, discontiguous or unaligned run cannot carry this
    // transfer through this window.
    let dma_addr = match plan.map_segment(segment) {
        Ok(dma_addr) => dma_addr,
        // Nothing was published to a device yet, so the owner can still return
        // the extent.
        Err(error) => return Err(release_unpublished(owner, error)),
    };
    let cpu_addr = match cpu_pointer(segment) {
        Ok(cpu_addr) => cpu_addr,
        Err(error) => return Err(release_unpublished(owner, error)),
    };
    let physical_addr = DmaPhysAddr::new(segment.physical_start.as_usize() as u64);
    record.write(CoherentMapping(owner));
    // SAFETY: the record was initialized exactly once and owns the platform
    // mapping, which is the only thing that can restore the extent.
    let owner: Box<dyn Any + Send> = unsafe { record.assume_init() };
    // SAFETY: the handle publishes the non-cacheable extent of `layout` whose
    // single owner is the record moved into it. Initialization stays with the
    // high-level allocation, which decides how much of the extent it clears and
    // who may observe the rest.
    Ok(unsafe {
        DmaAllocHandle::new_contiguous_physical_with_owner(
            cpu_addr,
            cpu_addr,
            physical_addr,
            dma_addr,
            layout,
            owner,
        )
    })
}

/// # Safety
/// The handle must belong to this backend and all CPU and device access must have ended.
unsafe fn release_nc(handle: DmaAllocHandle) -> Result<(), DmaError> {
    if handle.size() == 0 {
        return Ok(());
    }
    // SAFETY: the handle was created by `allocate_non_cacheable`, which owns the
    // only owner of these pages; that owner releases explicitly because a
    // non-cacheable extent is not returned by `Drop`.
    match unsafe { handle.into_backend_owner::<CoherentMapping>() } {
        Ok(record) => {
            let CoherentMapping(owner) = *record;
            // SAFETY: the device has stopped and this record was the only
            // remaining handle of the extent.
            unsafe { owner.release() }.map_err(|_| DmaError::CoherentReleaseFailed)
        }
        // The owner is unknown, so nothing here can prove how to release it.
        Err(_) => Err(DmaError::CoherentReleaseFailed),
    }
}

/// Maps a platform refusal onto the error the caller can act on.
///
/// Missing capabilities and memory exhaustion stay distinct; other refusals mean the non-cacheable
/// mapping could not be established, which is a mapping failure rather than a memory
/// shortage. The platform owner keeps its own quarantine record for the extent.
fn non_cacheable_error(error: KlibError) -> DmaError {
    match error {
        KlibError::NoMemory => DmaError::NoMemory,
        KlibError::Unsupported => DmaError::Unsupported("non-cacheable platform memory"),
        _ => DmaError::MappingFailed,
    }
}

/// Gives a rejected non-cacheable allocation back and reports what happened.
///
/// The extent was never published to a device, so releasing it is legal. A failed
/// release stays quarantined: the platform keeps the extent and the caller learns
/// that the pages cannot be reused.
fn release_unpublished(owner: Box<dyn NonCacheableDmaOwner>, error: DmaError) -> DmaError {
    // SAFETY: the mapping was never handed to a device, and this owner is the only
    // one that references the extent.
    match unsafe { owner.release() } {
        Ok(()) => error,
        Err(_) => DmaError::CoherentReleaseFailed,
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use core::num::NonZeroU64;

    use dma_api::DirectWindow;

    use super::*;

    #[test]
    fn bind_direct_rejects_non_power_of_two_boundary() {
        let constraints = DmaConstraints::new(0x4fff).with_boundary(3000);
        let result = unsafe { bind_direct(test_windows(), DmaCoherency::Coherent, constraints) };
        assert!(matches!(
            result.err(),
            Some(DmaError::BoundaryCross { boundary: 3000, .. })
        ));
    }

    #[test]
    fn constrain_never_widens_and_rejects_invalid_values() {
        let backend = DirectDma {
            windows: test_windows(),
            coherency: DmaCoherency::NonCoherent,
            bounds: DmaConstraints::new(0x2fff).with_align(64),
        };

        let narrowed = backend
            .constrain(DmaConstraints::new(u64::MAX).with_align(1), 64)
            .expect("valid request intersects with bound ceiling");
        assert_eq!(narrowed.max_dma_addr, 0x2fff);
        assert_eq!(narrowed.align, 64);
        assert_eq!(
            backend.constrain(DmaConstraints::new(0x2fff).with_align(3), 64),
            Err(DmaError::DirectAlignUnsupported { align: 3 })
        );
        assert_eq!(
            backend.constrain(DmaConstraints::new(0x2fff).with_boundary(48), 64),
            Err(DmaError::BoundaryCross {
                addr: DmaAddr::from(0),
                size: 64,
                boundary: 48,
            })
        );
    }

    #[test]
    fn zero_length_allocation_owns_no_page_and_carries_no_record() {
        let layout = Layout::from_size_align(0, 1).unwrap();
        let handle = empty_handle(layout);

        assert_eq!(handle.as_ptr(), NonNull::dangling());
        assert_eq!(handle.allocation_ptr(), NonNull::dangling());
        assert_eq!(handle.dma_addr().as_u64(), 0);
        assert!(handle.physical_addr().is_none());
        assert_eq!(handle.size(), 0);
    }

    #[test]
    fn inplace_streaming_rejects_unprovable_wb_ram() {
        let windows = test_windows();
        let constraints = DmaConstraints::new(0x4fff);
        let addr = NonNull::new(PAGE_SIZE_4K as *mut u8).unwrap();
        let size = NonZeroUsize::new(PAGE_SIZE_4K).unwrap();

        assert_eq!(
            resolve_inplace_dma_addr(
                &windows,
                DmaCoherency::Coherent,
                constraints,
                addr,
                size,
                PAGE_SIZE_4K,
                |_, _| None,
            ),
            None
        );
        assert_eq!(
            resolve_inplace_dma_addr(
                &windows,
                DmaCoherency::NonCoherent,
                constraints,
                addr,
                size,
                PAGE_SIZE_4K,
                |_, _| None,
            ),
            None
        );
    }

    #[test]
    fn inplace_streaming_non_coherent_requires_full_page_exclusive_bounds() {
        let windows = shifted_windows();
        let constraints = DmaConstraints::new(u64::MAX);
        let aligned_va = NonNull::new(PAGE_SIZE_4K as *mut u8).unwrap();
        let unaligned_va = NonNull::new((PAGE_SIZE_4K + 64) as *mut u8).unwrap();
        let full_page = NonZeroUsize::new(PAGE_SIZE_4K).unwrap();
        let short_len = NonZeroUsize::new(64).unwrap();
        let tail_len = NonZeroUsize::new(PAGE_SIZE_4K - 64).unwrap();

        // Unaligned start must not even invoke the proof callback.
        assert_eq!(
            resolve_inplace_dma_addr(
                &windows,
                DmaCoherency::NonCoherent,
                constraints,
                unaligned_va,
                tail_len,
                PAGE_SIZE_4K,
                |_, _| panic!("unaligned non-coherent start must be rejected before probing"),
            ),
            None
        );
        // Aligned start with unaligned end shares the trailing page/cache line.
        assert_eq!(
            resolve_inplace_dma_addr(
                &windows,
                DmaCoherency::NonCoherent,
                constraints,
                aligned_va,
                short_len,
                PAGE_SIZE_4K,
                |_, _| panic!("unaligned non-coherent end must be rejected before probing"),
            ),
            None
        );
        // Invalid cache granularity fails closed.
        assert_eq!(
            resolve_inplace_dma_addr(
                &windows,
                DmaCoherency::NonCoherent,
                constraints,
                aligned_va,
                full_page,
                3,
                |_, _| panic!("invalid granularity must fail closed"),
            ),
            None
        );
        // Physical misalignment also fails closed even if virtual bounds were aligned.
        assert_eq!(
            resolve_inplace_dma_addr(
                &windows,
                DmaCoherency::NonCoherent,
                constraints,
                aligned_va,
                full_page,
                PAGE_SIZE_4K,
                |_, _| Some(PhysAddr::from_usize(0x1040)),
            ),
            None
        );
        // Full-page aligned WB RAM translates through the non-identity window.
        assert_eq!(
            resolve_inplace_dma_addr(
                &windows,
                DmaCoherency::NonCoherent,
                constraints,
                aligned_va,
                full_page,
                PAGE_SIZE_4K,
                |_, _| Some(PhysAddr::from_usize(0x1000)),
            ),
            Some(DmaAddr::from(0x8000_0000))
        );
    }

    #[test]
    fn inplace_streaming_coherent_relaxes_cache_line_but_keeps_window_and_constraints() {
        let windows = shifted_windows();
        let addr = NonNull::new((PAGE_SIZE_4K + 64) as *mut u8).unwrap();
        let size = NonZeroUsize::new(64).unwrap();

        // Coherent device maps sub-page WB RAM in place with window offset applied.
        assert_eq!(
            resolve_inplace_dma_addr(
                &windows,
                DmaCoherency::Coherent,
                DmaConstraints::new(u64::MAX),
                addr,
                size,
                PAGE_SIZE_4K,
                |_, _| Some(PhysAddr::from_usize(0x1040)),
            ),
            Some(DmaAddr::from(0x8000_0040))
        );
        // Range outside the window is rejected even when WB RAM is proven.
        assert_eq!(
            resolve_inplace_dma_addr(
                &windows,
                DmaCoherency::Coherent,
                DmaConstraints::new(u64::MAX),
                addr,
                size,
                PAGE_SIZE_4K,
                |_, _| Some(PhysAddr::from_usize(0x5000)),
            ),
            None
        );
        // Device address limit checks the translated last byte.
        assert_eq!(
            resolve_inplace_dma_addr(
                &windows,
                DmaCoherency::Coherent,
                DmaConstraints::new(0x8000_007e),
                addr,
                size,
                PAGE_SIZE_4K,
                |_, _| Some(PhysAddr::from_usize(0x1040)),
            ),
            None
        );
        // Device alignment is enforced on the translated DMA address, not PA alone.
        let unaligned_window = DirectWindows::new(vec![
            DirectWindow::new(
                DmaPhysAddr::new(0x1000),
                DmaAddr::from(0x10),
                NonZeroU64::new(0x2000).unwrap(),
            )
            .unwrap(),
        ])
        .unwrap();
        let page_aligned_addr = NonNull::new(PAGE_SIZE_4K as *mut u8).unwrap();
        assert_eq!(
            resolve_inplace_dma_addr(
                &unaligned_window,
                DmaCoherency::Coherent,
                DmaConstraints::new(u64::MAX).with_align(PAGE_SIZE_4K),
                page_aligned_addr,
                NonZeroUsize::new(16).unwrap(),
                PAGE_SIZE_4K,
                |_, _| Some(PhysAddr::from_usize(0x1000)),
            ),
            None
        );
        assert_eq!(
            resolve_inplace_dma_addr(
                &unaligned_window,
                DmaCoherency::Coherent,
                DmaConstraints::new(u64::MAX).with_align(PAGE_SIZE_4K),
                NonNull::new(0x1ff0 as *mut u8).unwrap(),
                NonZeroUsize::new(16).unwrap(),
                PAGE_SIZE_4K,
                |_, _| Some(PhysAddr::from_usize(0x1ff0)),
            ),
            Some(DmaAddr::from(0x1000))
        );
        // Boundary and max_segment_size remain enforced for coherent in-place ranges.
        assert_eq!(
            resolve_inplace_dma_addr(
                &windows,
                DmaCoherency::Coherent,
                DmaConstraints::new(u64::MAX).with_boundary(PAGE_SIZE_4K),
                NonNull::new(0x1fe0 as *mut u8).unwrap(),
                NonZeroUsize::new(64).unwrap(),
                PAGE_SIZE_4K,
                |_, _| Some(PhysAddr::from_usize(0x1fe0)),
            ),
            None
        );
        assert_eq!(
            resolve_inplace_dma_addr(
                &windows,
                DmaCoherency::Coherent,
                DmaConstraints::new(u64::MAX).with_max_segment_size(32),
                addr,
                size,
                PAGE_SIZE_4K,
                |_, _| Some(PhysAddr::from_usize(0x1040)),
            ),
            None
        );
    }

    #[test]
    fn unmap_streaming_distinguishes_inplace_from_invalid_bounce_handle() {
        let backend = DirectDma {
            windows: test_windows(),
            coherency: DmaCoherency::Coherent,
            bounds: DmaConstraints::new(0x4fff),
        };
        let mut byte = 0u8;
        let ptr = NonNull::new(&mut byte).unwrap();
        let layout = Layout::from_size_align(1, 1).unwrap();
        let inplace = unsafe { DmaMapHandle::new(ptr, DmaAddr::from(0x1000), layout, None) };
        assert_eq!(unsafe { backend.unmap_streaming(inplace) }, Ok(()));

        let invalid_bounce =
            unsafe { DmaMapHandle::new(ptr, DmaAddr::from(0x1000), layout, Some(ptr)) };
        assert_eq!(
            unsafe { backend.unmap_streaming(invalid_bounce) },
            Err(DmaError::UnmapFailed)
        );
    }

    fn shifted_windows() -> DirectWindows {
        DirectWindows::new(vec![
            DirectWindow::new(
                DmaPhysAddr::new(0x1000),
                DmaAddr::from(0x8000_0000),
                NonZeroU64::new(0x4000).unwrap(),
            )
            .unwrap(),
        ])
        .unwrap()
    }

    fn test_windows() -> DirectWindows {
        DirectWindows::new(vec![
            DirectWindow::new(
                DmaPhysAddr::new(0x1000),
                DmaAddr::from(0x1000),
                NonZeroU64::new(0x4000).unwrap(),
            )
            .unwrap(),
        ])
        .unwrap()
    }
}
