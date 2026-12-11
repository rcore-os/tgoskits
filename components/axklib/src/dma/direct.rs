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
//! Each published handle carries the owner of what it describes in its private
//! release record: [`WriteBackPages`] for a cacheable contiguous allocation,
//! [`CoherentMapping`] for a non-cacheable coherent allocation and [`BouncePages`]
//! for the independent pages of a streaming mapping. A release looks the record up
//! by its type, so a handle of another path never frees memory through the wrong
//! protocol: an unmatched handle keeps its owner, and those pages stay quarantined.
//!
//! Cache maintenance belongs to the paths that hand cacheable memory to a
//! non-coherent device, namely write-back contiguous allocations and streaming
//! bounce pages. It uses only the platform's real operations
//! ([`crate::Klib::dma_cache_clean`] and its two siblings); a barrier never replaces
//! one. A platform that reports no maintenance is refused on those paths, while a
//! genuine non-cacheable coherent allocation carries its own attributes and is
//! neither maintained nor copied by this backend.

use alloc::{boxed::Box, sync::Arc};
use core::{alloc::Layout, any::Any, mem::MaybeUninit, num::NonZeroUsize, ptr::NonNull};

use ax_alloc::{OwnedPages, PageSegment};
use ax_memory_addr::{PAGE_SIZE_4K, VirtAddr};
use dma_api::{
    DeviceDma, DirectWindows, DmaAddr, DmaAllocHandle, DmaCoherency, DmaConstraints, DmaDeviceInfo,
    DmaDirection, DmaDomainId, DmaError, DmaMapHandle, DmaOp, DmaPhysAddr,
};
use mbarrier::mb;

use super::DirectPagePlan;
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
        let boundary = match (self.bounds.boundary, requested.boundary) {
            (Some(bounds), Some(requested)) => {
                Some(period(bounds, transfer)?.min(period(requested, transfer)?))
            }
            (Some(bounds), None) => Some(period(bounds, transfer)?),
            (None, Some(requested)) => Some(period(requested, transfer)?),
            (None, None) => None,
        };
        Ok(DmaConstraints {
            addr_mask: self.bounds.addr_mask & requested.addr_mask,
            align,
            boundary,
            max_segment_size: narrower(self.bounds.max_segment_size, requested.max_segment_size),
            max_segments: narrower(self.bounds.max_segments, requested.max_segments),
        })
    }

    /// Refuses cacheable memory for a non-coherent device without real maintenance.
    ///
    /// Only the paths that hand cacheable memory to such a device call this: a
    /// non-cacheable allocation carries its own attributes and needs no transition,
    /// so its readiness is the platform mapping owner's responsibility.
    fn require_cache_maintenance(&self) -> Result<(), DmaError> {
        if self.coherency == DmaCoherency::NonCoherent && !crate::klib::dma_has_cache_maintenance()
        {
            // `DmaError` has no variant for a missing platform capability, so the
            // request is reported as a mapping failure: no mapping could be
            // established for this device.
            return Err(DmaError::MappingFailed);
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
        // The record is reserved before the platform installs the mapping: no
        // allocation may fail after that point, because losing the record would leave
        // an extent that no release path can find.
        let mut record: Box<MaybeUninit<CoherentMapping>> =
            Box::try_new_uninit().map_err(|_| DmaError::NoMemory)?;
        let owner = plan
            .page_requests()
            .find_map(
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

/// Unpublished streaming storage and the addresses derived from its owner.
struct BounceAllocation {
    cpu: NonNull<u8>,
    device: DmaAddr,
    owner: Box<BouncePages>,
}

impl DmaOp for DirectDma {
    fn page_size(&self) -> usize {
        PAGE_SIZE_4K
    }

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

    unsafe fn alloc_contiguous(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Option<DmaAllocHandle> {
        unsafe { self.try_alloc_contiguous(constraints, layout) }.ok()
    }

    unsafe fn try_alloc_contiguous(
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

    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) {
        // The record is the only release path, so a handle that cannot be matched is
        // left quarantined; there is no second chance to take it back.
        let _ = unsafe { self.try_dealloc_contiguous(handle) };
    }

    unsafe fn try_dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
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
    ) -> Option<DmaAllocHandle> {
        unsafe { self.try_alloc_coherent(constraints, layout) }.ok()
    }

    unsafe fn try_alloc_coherent(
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

    unsafe fn map_streaming(
        &self,
        constraints: DmaConstraints,
        addr: NonNull<u8>,
        size: NonZeroUsize,
        _direction: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError> {
        let align = constraints.align.max(1);
        let layout = Layout::from_size_align(size.get(), align)?;
        // A mapping is a device range like any other, so the bounds from binding still
        // cap it: a restricted capability cannot obtain a wider mask, alignment or
        // boundary by mapping a borrowed buffer.
        let constraints = self.constrain(constraints, size.get())?;
        self.require_cache_maintenance()?;
        let BounceAllocation {
            cpu: bounce,
            device: dma_addr,
            owner,
        } = self.allocate_bounce(constraints, layout)?;
        // SAFETY: `bounce` is the CPU mapping of the bounce owner moved into this
        // handle, and `addr` stays caller-owned for the mapping lifetime by the
        // `DmaOp` contract. The handle publishes the bounce pages as its device
        // buffer, so the borrowed source never reaches the device and never has to
        // survive a failed release.
        Ok(unsafe { DmaMapHandle::new_with_owner(addr, dma_addr, layout, Some(bounce), owner) })
    }

    unsafe fn unmap_streaming(&self, handle: DmaMapHandle) {
        // Once the record is gone nothing else can return the bounce pages, so a
        // failed release stays quarantined.
        let _ = unsafe { self.try_unmap_streaming(handle) };
    }

    unsafe fn try_unmap_streaming(&self, handle: DmaMapHandle) -> Result<(), DmaError> {
        // A mapping is released without copying: the sync protocol already moved the
        // bytes in the declared direction.
        //
        // SAFETY: the handle was created by `map_streaming`, which owns the only
        // release record of its bounce pages.
        unsafe { handle.into_backend_owner::<BouncePages>() }
            .map(drop)
            .map_err(|_| DmaError::UnmapFailed)
    }

    fn flush(&self, addr: NonNull<u8>, size: usize) {
        if size == 0 {
            return;
        }
        // The barrier orders this CPU's earlier stores before the maintenance
        // operation; the write-back itself is the platform's real cache operation.
        mb();
        crate::klib::dma_cache_clean(VirtAddr::from_usize(addr.as_ptr() as usize), size);
    }

    fn invalidate(&self, addr: NonNull<u8>, size: usize) {
        if size == 0 {
            return;
        }
        crate::klib::dma_cache_invalidate(VirtAddr::from_usize(addr.as_ptr() as usize), size);
        mb();
    }

    fn flush_invalidate(&self, addr: NonNull<u8>, size: usize) {
        if size == 0 {
            return;
        }
        mb();
        crate::klib::dma_cache_clean_invalidate(VirtAddr::from_usize(addr.as_ptr() as usize), size);
        mb();
    }

    fn sync_alloc_for_device(
        &self,
        handle: &DmaAllocHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
    ) {
        if size == 0 {
            return;
        }
        // The range starts inside a page-owned allocation aligned to a whole page, so
        // every cache line it touches belongs to this allocation and an invalidate
        // can never discard another owner's dirty data.
        let addr = unsafe { handle.as_ptr().add(offset) };
        match direction {
            // A device that only reads cannot replace memory, so writing the CPU's
            // dirty lines back is enough and discarding them would only cost the CPU
            // its copy.
            DmaDirection::ToDevice => self.flush(addr, size),
            // A write-capable device may replace any byte of the range, and the range
            // can start or end inside a line whose remaining bytes are still
            // CPU-owned, so the line reaches memory before it is dropped.
            DmaDirection::FromDevice | DmaDirection::Bidirectional => {
                self.flush_invalidate(addr, size)
            }
        }
    }

    fn sync_map_for_device(
        &self,
        handle: &DmaMapHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
        coherency: DmaCoherency,
    ) {
        if size == 0 {
            return;
        }
        // Every streaming mapping of this backend is served by its own bounce pages.
        // A handle without them breaks that invariant, and maintaining the caller's
        // buffer instead would move data no device ever reads.
        let bounce = handle
            .bounce_ptr()
            .expect("direct DMA streaming handles always own bounce pages");
        let device_view = unsafe { bounce.add(offset) };
        if matches!(
            direction,
            DmaDirection::ToDevice | DmaDirection::Bidirectional
        ) {
            let source = unsafe { handle.as_ptr().add(offset) };
            // SAFETY: both pointers cover `size` valid bytes of this mapping, and the
            // bounce allocation is separate from the caller's buffer.
            unsafe {
                device_view
                    .as_ptr()
                    .copy_from_nonoverlapping(source.as_ptr(), size);
            }
        }
        if coherency != DmaCoherency::NonCoherent {
            return;
        }
        if matches!(direction, DmaDirection::ToDevice) {
            // The device only reads, so publishing the bytes the CPU wrote is enough.
            self.flush(device_view, size);
        } else {
            // A write-capable device may replace any byte of the range, so the
            // remaining bytes reach memory before the lines are dropped for the
            // device's writes.
            self.flush_invalidate(device_view, size);
        }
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

/// Converts the CPU address of one planned segment into a non-null pointer.
///
/// An allocator that hands out a null mapping has not provided a usable allocation,
/// so the request fails before anything is published.
fn cpu_pointer(segment: PageSegment) -> Result<NonNull<u8>, DmaError> {
    NonNull::new(segment.virtual_start.as_usize() as *mut u8).ok_or(DmaError::NoMemory)
}

/// Builds the handle of a zero-sized request.
///
/// A zero-sized layout describes no byte, so the allocation owns no page, needs no
/// translation and publishes device address zero. The CPU pointer is dangling but
/// satisfies the layout's alignment, and no release record exists because there is
/// nothing to release.
fn empty_handle(layout: Layout) -> DmaAllocHandle {
    let cpu_addr =
        NonNull::new(layout.align() as *mut u8).expect("a layout alignment is never zero");
    // SAFETY: no byte is described by the layout, so no allocation, mapping or owner
    // exists that a later deallocation could release.
    unsafe { DmaAllocHandle::new(cpu_addr, cpu_addr, DmaAddr::from(0), layout) }
}

/// Maps a platform refusal onto the error the caller can act on.
///
/// Out of memory stays out of memory; every other refusal means the non-cacheable
/// mapping could not be established, which is a mapping failure rather than a memory
/// shortage. The platform owner keeps its own quarantine record for the extent.
fn non_cacheable_error(error: KlibError) -> DmaError {
    match error {
        KlibError::NoMemory => DmaError::NoMemory,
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

/// Normalizes and validates one alignment of a [`DmaConstraints`] value.
///
/// A zero alignment keeps the older meaning of "no requirement", so it becomes one;
/// every other value has to be a power of two, because the page planner expresses an
/// alignment as a mask.
fn normalized_align(align: usize) -> Result<usize, DmaError> {
    let align = align.max(1);
    if !align.is_power_of_two() {
        return Err(DmaError::DirectAlignUnsupported { align });
    }
    Ok(align)
}

/// Validates one periodic boundary of a [`DmaConstraints`] value.
///
/// Only a power-of-two period has an exact mask, so a raw zero and every other
/// unrepresentable value is refused here, exactly as [`DirectPagePlan`] refuses it,
/// instead of being normalized into an expressible period. A constraint value built
/// through `DmaConstraints::with_boundary` normalizes its own zero argument, so a zero
/// reaching this function was never a valid period.
fn period(boundary: usize, transfer: usize) -> Result<usize, DmaError> {
    if !boundary.is_power_of_two() {
        return Err(DmaError::BoundaryCross {
            addr: DmaAddr::from(0),
            size: transfer,
            boundary,
        });
    }
    Ok(boundary)
}

/// Keeps the narrower of two optional limits.
fn narrower<T: Ord>(bounds: Option<T>, requested: Option<T>) -> Option<T> {
    match (bounds, requested) {
        (Some(bounds), Some(requested)) => Some(bounds.min(requested)),
        (Some(limit), None) | (None, Some(limit)) => Some(limit),
        (None, None) => None,
    }
}
