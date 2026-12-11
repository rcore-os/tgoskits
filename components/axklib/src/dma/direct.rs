//! Direct DMA backend bound to one verified set of physical windows.
//!
//! A direct device consumes physical addresses, but the platform bus may expose
//! them through several windows that translate physical ranges into device
//! ranges. This backend owns one complete, verified window set together with the
//! coherency and the constraint ceiling that were reported for one DMA requester.
//! Nothing here guesses a translation: an identity window exists only when the
//! caller built one, and a buffer is never treated as contiguous because its CPU
//! pointer looks contiguous.
//!
//! Every buffer is planned by [`DirectPagePlan`], which places whole blocks of
//! pages inside a single window and translates the result through that same
//! window. The device address of an extent therefore comes from the window, while
//! its physical address comes from the owner the page allocator returned; the two
//! spaces are never substituted for each other.
//!
//! A streaming mapping is always served by its own bounce pages, so the borrowed
//! buffer is never reachable by the device and its lifetime never has to survive a
//! failed release. Those pages start fully defined, and the direction rules keep the
//! bytes a device does not write intact.
//!
//! Each published handle carries the owner of what it describes in its private
//! release record: [`WriteBackPages`] for a cacheable contiguous allocation,
//! [`CoherentMapping`] for a non-cacheable coherent allocation and [`BouncePages`]
//! for the independent pages of a streaming mapping. A release looks the record up
//! by its type, so a handle of another path can never be freed through the wrong
//! protocol. A handle whose record cannot be recovered keeps its owner instead of
//! returning memory a device may still reference: the pages stay quarantined and
//! the caller receives an error.
//!
//! Cache ownership is transferred only through the platform's real cache
//! maintenance ([`crate::Klib::dma_cache_clean`] and its two siblings); a barrier
//! is never used in place of a maintenance operation. A non-coherent device on a
//! platform that reports no maintenance at all is refused instead of being handed
//! cacheable memory whose ownership no operation could enforce. The same operations
//! run unchanged on a non-cacheable extent, which owns no cache line for them to
//! act on.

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
use crate::KlibResult;

/// Owner of one non-cacheable CPU mapping of direct DMA pages.
///
/// A platform provides this owner through
/// [`crate::Klib::dma_alloc_non_cacheable`]. It owns the real memory attributes
/// and the page extent of the mapping, so the DMA backend neither remaps nor
/// invalidates those pages itself.
///
/// Dropping an owner must not restore the CPU attributes and must not return the
/// extent: [`Self::release`] is the only operation that gives the pages back, so a
/// quarantined owner can never be recycled by an accidental `Drop`.
pub trait NonCacheableDmaOwner: Send + 'static {
    /// Returns the non-cacheable run backing the allocation.
    ///
    /// The run must be the canonical non-cacheable CPU mapping of those pages,
    /// page aligned, physically contiguous over the whole run, and it must own
    /// both the page extent and the memory attributes it describes.
    fn segment(&self) -> PageSegment;

    /// Gives the run back to the platform.
    ///
    /// # Safety
    ///
    /// The device, the CPU and every other mapping must have stopped accessing the
    /// pages: the device that used them must already be stopped, and no published
    /// handle of the extent may be left. A failure has to be reported instead of
    /// being retried here, because the runtime isolates the failed release.
    unsafe fn release(self: Box<Self>) -> KlibResult;
}

/// Binds one direct DMA backend to the complete, verified window set of a
/// requester.
///
/// The returned capability owns the only backend instance and reserves one unique
/// device scope. Further capabilities are derived by cloning it or by restricting
/// it with [`DeviceDma::with_constraints`], which keeps that scope; two separately
/// bound capabilities stay distinct devices even when their descriptions are
/// identical, so a capability can never be recognised by its metadata alone.
///
/// # Safety
///
/// The caller must have probed the requester itself:
///
/// - `windows` must contain every window through which that requester can reach
///   memory, with the real translation of each window. A missing window hides
///   memory from the backend, and an invented or identity window lets the device
///   reach memory that is not described by the platform, so both are unsound.
/// - `coherency` must state the real snooping behaviour of the requester, because
///   it decides whether CPU ownership transitions are performed at all.
/// - `constraints` must hold the real upper bounds of the requester. Every
///   allocation keeps them even when a caller asks for more room through
///   `with_constraints`, so a bound that is too wide here cannot be repaired later.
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

/// One direct DMA backend bound to a verified window set.
struct DirectDma {
    /// Complete window set of the requester, never extended after binding.
    windows: DirectWindows,
    /// Cache coherency reported for the requester.
    coherency: DmaCoherency,
    /// Constraint ceiling captured at bind time.
    ///
    /// The device constraints can be replaced later by
    /// [`DeviceDma::with_constraints`], which may describe a wider device, so every
    /// request is intersected with this ceiling instead of trusting the request.
    bounds: DmaConstraints,
}

impl DirectDma {
    /// Intersects one request with the constraint ceiling captured at binding.
    ///
    /// The intersection keeps both sides of every limit: the stronger alignment,
    /// the narrower address mask, and the shorter of two periodic boundaries,
    /// segment sizes and segment counts. Each alignment and each boundary is
    /// validated on its own before the two are combined, because combining first
    /// would rewrite an unexpressible bound into an expressible one and then check
    /// the rewritten value instead of the requested one.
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

    /// Refuses cacheable memory for a device whose platform cannot maintain it.
    ///
    /// A non-coherent device takes ownership of a cacheable buffer only through
    /// cache maintenance. When the platform reports none, the backend has no way to
    /// transfer that ownership, so the request fails here instead of publishing a
    /// buffer whose contents and the device's view may diverge.
    fn require_cache_maintenance(&self) -> Result<(), DmaError> {
        if self.coherency == DmaCoherency::NonCoherent && !crate::klib::dma_has_cache_maintenance()
        {
            // `DmaError` has no dedicated variant for a missing platform
            // capability, so this is reported as a mapping failure and documented
            // here: the mapping could not be established for this device.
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
            // The planner only returns single-block owners, so a scattered owner
            // cannot describe this plan. Dropping it returns the pages instead of
            // publishing an extent that was never translated.
            return Err(DmaError::NoMemory);
        };
        let cpu_addr = cpu_pointer(segment)?;
        let physical_addr = DmaPhysAddr::new(segment.physical_start.as_usize() as u64);
        // The release record is reserved before the handle is published: it is the
        // only thing that can return these pages afterwards, so it must exist
        // before any device address becomes visible.
        let mut record: Box<MaybeUninit<WriteBackPages>> =
            Box::try_new_uninit().map_err(|_| DmaError::NoMemory)?;
        record.write(WriteBackPages(pages));
        // SAFETY: the record was initialized exactly once and owns the pages the
        // planner allocated for this complete layout.
        let owner: Box<dyn Any + Send> = unsafe { record.assume_init() };
        // SAFETY: the handle publishes live pages of `layout` whose single owner is
        // the record moved into it. `cpu_addr` is that owner's CPU mapping and
        // `physical_addr` is its proven physical start, both taken from the segment
        // instead of from the device address; `dma_addr` is the translation of
        // exactly those physical pages through the window that contains them.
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

    /// Allocates one non-cacheable allocation for a non-coherent device.
    fn allocate_non_cacheable(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        let plan = DirectPagePlan::new(&self.windows, constraints, layout)?;
        // The record is reserved first: once the platform has installed the
        // non-cacheable mapping, losing the record would leave an extent that no
        // release path can find, so no allocation may fail after that point.
        let mut record: Box<MaybeUninit<CoherentMapping>> =
            Box::try_new_uninit().map_err(|_| DmaError::NoMemory)?;
        let owner = crate::klib::dma_alloc_non_cacheable(&self.windows, constraints, layout)
            .map_err(|_| DmaError::NoMemory)?;
        let segment = owner.segment();
        // The platform allocated the extent, so its shape is revalidated against
        // the plan instead of being trusted: a shorter, discontiguous or unaligned
        // run cannot carry this transfer through this window.
        let dma_addr = match plan.map_segment(segment) {
            Ok(dma_addr) => dma_addr,
            // Nothing was published to a device yet, so the platform can still take
            // the extent back.
            Err(error) => return Err(release_unpublished(owner, error)),
        };
        let cpu_addr = match cpu_pointer(segment) {
            Ok(cpu_addr) => cpu_addr,
            Err(error) => return Err(release_unpublished(owner, error)),
        };
        let physical_addr = DmaPhysAddr::new(segment.physical_start.as_usize() as u64);
        // A non-cacheable mapping holds no dirty line, so clearing the caller's
        // range straight in memory keeps the initial contents independent of
        // whoever owned the extent before.
        // SAFETY: `cpu_addr` is the non-cacheable CPU mapping of the extent that
        // `owner` still owns exclusively, and only the requested bytes are written.
        unsafe { cpu_addr.write_bytes(0, layout.size()) };
        record.write(CoherentMapping(owner));
        // SAFETY: the record was initialized exactly once and owns the platform
        // mapping, which is the only thing that can restore the extent.
        let owner: Box<dyn Any + Send> = unsafe { record.assume_init() };
        // SAFETY: the handle publishes the non-cacheable extent of `layout` whose
        // single owner is the record moved into it, with the physical start and the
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

    /// Allocates the independent bounce pages of one streaming mapping.
    ///
    /// The pages belong to this backend, not to the borrowed buffer: the mapping is
    /// never a guess about the physical pages behind the caller's pointer.
    fn allocate_bounce(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<(NonNull<u8>, DmaAddr, Box<dyn Any + Send>), DmaError> {
        let plan = DirectPagePlan::new(&self.windows, constraints, layout)?;
        let (mut pages, dma_addr) = plan.allocate()?;
        let Some(segment) = pages.contiguous_segment() else {
            return Err(DmaError::NoMemory);
        };
        let bounce = cpu_pointer(segment)?;
        let mut record: Box<MaybeUninit<BouncePages>> =
            Box::try_new_uninit().map_err(|_| DmaError::NoMemory)?;
        // Every byte of the transfer gets defined contents: a device that only
        // writes part of the mapping must not read a previous owner's data through
        // the rest of it.
        pages.zero();
        record.write(BouncePages(pages));
        // SAFETY: the record was initialized exactly once and owns the bounce pages.
        let owner: Box<dyn Any + Send> = unsafe { record.assume_init() };
        Ok((bounce, dma_addr, owner))
    }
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
        // The record is the only release path, so a handle that cannot be matched
        // is left quarantined; there is no second chance to take it back.
        let _ = unsafe { self.try_dealloc_contiguous(handle) };
    }

    unsafe fn try_dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        if handle.size() == 0 {
            // A zero-sized handle owns no page and no record, so there is nothing
            // to release and nothing to quarantine.
            return Ok(());
        }
        // SAFETY: the handle was created by `allocate_write_back`, which stored the
        // only release record of these pages. Recovering it by type keeps a handle
        // of another path from releasing them through the wrong protocol.
        match unsafe { handle.into_backend_owner::<WriteBackPages>() } {
            Ok(pages) => {
                // Dropping the record returns the pages to the allocator that handed
                // them out.
                drop(pages);
                Ok(())
            }
            Err(handle) => {
                // The owner type is unknown, so nothing here can prove how to
                // release it. Keeping the handle leaks its storage instead of
                // returning pages a device may still reference.
                core::mem::forget(handle);
                Err(DmaError::UnmapFailed)
            }
        }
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
        self.require_cache_maintenance()?;
        let constraints = self.constrain(constraints, layout.size())?;
        self.allocate_non_cacheable(constraints, layout)
    }

    unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        if handle.size() == 0 {
            return Ok(());
        }
        // SAFETY: the handle was created by `allocate_non_cacheable`, which stored
        // the only owner of these pages. That owner releases explicitly, because a
        // non-cacheable extent is not returned by `Drop`.
        match unsafe { handle.into_backend_owner::<CoherentMapping>() } {
            Ok(record) => {
                let CoherentMapping(owner) = *record;
                // SAFETY: the device has stopped and every handle of these pages is
                // gone, because this record was the only remaining one.
                unsafe { owner.release() }.map_err(|_| DmaError::CoherentReleaseFailed)
            }
            Err(handle) => {
                core::mem::forget(handle);
                Err(DmaError::CoherentReleaseFailed)
            }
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
        // A mapping is a device range like any other, so the boundaries from
        // binding still cap it: a restricted capability cannot obtain a wider mask,
        // alignment or boundary by mapping a borrowed buffer.
        let constraints = self.constrain(constraints, size.get())?;
        self.require_cache_maintenance()?;
        let (bounce, dma_addr, owner) = self.allocate_bounce(constraints, layout)?;
        // SAFETY: `bounce` is the CPU mapping of the bounce owner moved into this
        // handle, and `addr` stays caller-owned for the mapping lifetime by the
        // `DmaOp` contract. The handle publishes the bounce pages as its device
        // buffer, so the borrowed source is never reachable by the device and its
        // lifetime never has to survive an invalidation failure.
        Ok(unsafe { DmaMapHandle::new_with_owner(addr, dma_addr, layout, Some(bounce), owner) })
    }

    unsafe fn unmap_streaming(&self, handle: DmaMapHandle) {
        // Once the record is gone nothing else can return the bounce pages, so a
        // failed release stays quarantined.
        let _ = unsafe { self.try_unmap_streaming(handle) };
    }

    unsafe fn try_unmap_streaming(&self, handle: DmaMapHandle) -> Result<(), DmaError> {
        // A mapping never copies data here: the sync protocol already moved the
        // bytes in the direction the caller declared, so releasing only returns the
        // bounce pages.
        //
        // SAFETY: the handle was created by `map_streaming`, which stored the only
        // owner of its bounce pages.
        match unsafe { handle.into_backend_owner::<BouncePages>() } {
            Ok(pages) => {
                drop(pages);
                Ok(())
            }
            Err(handle) => {
                core::mem::forget(handle);
                Err(DmaError::UnmapFailed)
            }
        }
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
        // The range starts inside a page-owned allocation that is aligned to a whole
        // page, so every cache line it touches belongs to this allocation: an
        // invalidate can never discard another owner's dirty data.
        let addr = unsafe { handle.as_ptr().add(offset) };
        match direction {
            // A device that only reads the buffer cannot replace memory, so writing
            // the CPU's dirty lines back is enough and discarding them would only
            // cost the CPU its copy.
            DmaDirection::ToDevice => self.flush(addr, size),
            // A write-capable device may replace any byte of the range. The range can
            // start or end inside a cache line whose remaining bytes are still
            // CPU-owned, so the line reaches memory before it is dropped with the
            // rest of the range.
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
        let source = unsafe { handle.as_ptr().add(offset) };
        // Every mapping of this backend publishes its own bounce pages, so the
        // device view is a separate buffer. The fallback keeps the protocol defined
        // for a handle that carries no bounce buffer at all.
        let device_view = match handle.bounce_ptr() {
            Some(bounce) => unsafe { bounce.add(offset) },
            None => source,
        };
        // The copy happens for both coherencies, because a bounce buffer is never
        // the caller's memory.
        if matches!(
            direction,
            DmaDirection::ToDevice | DmaDirection::Bidirectional
        ) && device_view != source
        {
            // SAFETY: both pointers cover `size` valid bytes of this mapping:
            // `source` is the caller-owned buffer of the mapping and `device_view`
            // is the bounce allocation of the same layout, and the ranges cannot
            // overlap because they are separate allocations.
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
            // The device only reads, so publishing the bytes the CPU wrote is
            // enough.
            self.flush(device_view, size);
        } else {
            // A write-capable device may replace any byte of the range, and the
            // remaining bytes have to keep the contents this mapping gave them. They
            // reach memory before the lines are dropped for the device's writes.
            self.flush_invalidate(device_view, size);
        }
    }
}

/// Release record of one cacheable contiguous allocation.
///
/// The pages belong to the allocator that served the plan, so `Drop` returns them;
/// the record exists to be recovered by type, never by address.
struct WriteBackPages(OwnedPages);

/// Release record of one non-cacheable coherent allocation.
///
/// The platform owner releases explicitly, because a non-cacheable extent cannot be
/// returned by `Drop`.
struct CoherentMapping(Box<dyn NonCacheableDmaOwner>);

/// Release record of the bounce pages of one streaming mapping.
struct BouncePages(OwnedPages);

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

/// Gives a rejected non-cacheable allocation back and reports what happened.
///
/// The extent was never published to a device, so releasing it is legal. A failed
/// release is quarantined: the platform keeps the extent and the caller learns that
/// the pages cannot be reused, which is the only remaining option.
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

/// Normalizes and validates one periodic boundary of a [`DmaConstraints`] value.
///
/// Only a power-of-two period has an exact mask, so anything else is refused instead
/// of being approximated. A zero period becomes one, the strictest value the older
/// constraint values can express.
fn period(boundary: usize, transfer: usize) -> Result<usize, DmaError> {
    let period = boundary.max(1);
    if !period.is_power_of_two() {
        return Err(DmaError::BoundaryCross {
            addr: DmaAddr::from(0),
            size: transfer,
            boundary: period,
        });
    }
    Ok(period)
}

/// Keeps the narrower of two optional limits.
fn narrower<T: Ord>(bounds: Option<T>, requested: Option<T>) -> Option<T> {
    match (bounds, requested) {
        (Some(bounds), Some(requested)) => Some(bounds.min(requested)),
        (Some(limit), None) | (None, Some(limit)) => Some(limit),
        (None, None) => None,
    }
}
