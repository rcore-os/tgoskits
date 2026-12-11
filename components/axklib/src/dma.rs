use alloc::boxed::Box;
use core::{alloc::Layout, any::Any, mem::MaybeUninit, num::NonZeroUsize, ptr::NonNull};

use ax_alloc::{
    OwnedPages, PageLayout, PageRequest, PageSegment, Placement, UsageKind, global_allocator,
};
use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, PhysAddrRange, VirtAddr};
use dma_api::{
    DeviceDma, DmaAddr, DmaAllocHandle, DmaConstraints, DmaDeviceInfo, DmaDirection, DmaError,
    DmaMapHandle, DmaOp, DmaPhysAddr,
};
use mbarrier::mb;

use crate::DmaCoherentMappingOutcome;

#[path = "dma/direct.rs"]
mod direct;

#[path = "dma/placement.rs"]
mod placement;

pub use direct::{NonCacheableDmaOwner, bind_direct};
pub use placement::DirectPagePlan;

pub struct KlibDma;

static DMA: KlibDma = KlibDma;

pub fn op() -> &'static KlibDma {
    &DMA
}

pub fn device(info: DmaDeviceInfo) -> DeviceDma {
    DeviceDma::new(info, op())
}

/// Release record of one cacheable contiguous allocation.
///
/// The pages are only dropped: the page allocator that served the request takes
/// them back, and the record exists to be recovered by type, never by address.
struct WriteBackPages {
    _pages: OwnedPages,
}

/// Release record of one coherent allocation.
///
/// The uncached alias and the allocator mapping describe the same pages, so a
/// release has to remove the alias before the owner may return them. Only this
/// record knows the alias, which is why no other path can release the extent.
///
/// The alias is kept as a plain address because the record travels in the
/// type-erased owner box, which requires `Send`, while ownership of the record
/// stays exclusive: the address never outlives the mapping it describes.
struct CoherentPages {
    pages: OwnedPages,
    alias: usize,
    num_pages: usize,
}

impl CoherentPages {
    /// Removes the uncached alias and then returns the pages to the allocator.
    ///
    /// A failed alias removal keeps the pages quarantined: without proof that the
    /// alias is gone, handing them to a new owner would let the cacheable and the
    /// uncached mapping race.
    fn release(self) -> Result<(), DmaError> {
        let Self {
            pages,
            alias,
            num_pages,
        } = self;
        let mut pages = Some(pages);
        let released = release_coherent_pages(
            || CoherentDmaPolicy::unmap_alias(alias, num_pages),
            || {
                // The alias is gone, so the pages may return to the allocator.
                drop(pages.take());
            },
        );
        // Whatever the release closure did not take stays out of the allocator.
        core::mem::forget(pages);
        released
    }
}

/// Release record of the independent bounce pages of one streaming mapping.
struct BouncePages {
    _pages: OwnedPages,
}

/// One allocation the page backend proved it can carry.
///
/// The owner is the only release path while nothing is published, and the segment
/// is the allocator's own description of the same pages, so no address has to be
/// reconstructed later.
struct Allocation {
    /// Owner of the pages.
    pages: OwnedPages,
    /// Allocator-provided physical and virtual start of those pages.
    segment: PageSegment,
    /// Alignment the request was built from and the allocation proves.
    ///
    /// A second mapping of the same pages, such as a coherent alias, is checked
    /// against this value instead of a weaker one computed again.
    align: usize,
}

/// Allocates the pages of one layout and proves they can carry it.
///
/// The request describes placement, both alignments and the usage to the page
/// allocator, which hands back an owner together with its own description of the
/// pages. Nothing here translates a device address back into a physical one,
/// invents a window, or reconstructs ownership from a virtual address.
fn allocate_pages(constraints: DmaConstraints, layout: Layout) -> Result<Allocation, DmaError> {
    let align = layout_align(layout, constraints)?;
    let request = PageRequest {
        count: layout_page_count(layout)?,
        // The mask decides where the pages may live. The range is half open and
        // is never widened, so the complete allocated block, not only the
        // transfer, stays inside the addresses the device can reach.
        placement: placement_for_mask(constraints.addr_mask),
        physical_alignment: align,
        physical_alignment_offset: 0,
        virtual_alignment: align,
        physical_boundary: None,
        layout: PageLayout::Contiguous,
        usage: UsageKind::Dma,
    };
    let pages = global_allocator()
        .allocate_pages(request)
        .map_err(|_| DmaError::NoMemory)?;
    // A contiguous request is served by one block, and only a real single
    // segment describes this layout; any other owner returns its pages when it is
    // dropped.
    let segment = pages.contiguous_segment().ok_or(DmaError::NoMemory)?;
    validate_allocated_segment(segment, constraints, align)?;
    Ok(Allocation {
        pages,
        segment,
        align,
    })
}

/// Proves that a CPU mapping of an allocation keeps the alignment it was planned
/// with.
///
/// A platform installs a coherent alias for the page-aligned extent, which is
/// weaker than the alignment this request was planned with, while callers receive
/// the alias as the typed buffer of the allocation. An alias below that alignment
/// therefore cannot be published: writing through it would break the alignment the
/// allocation promised.
fn require_alias_alignment(alias: NonNull<u8>, align: usize) -> Result<(), DmaError> {
    let address = alias.as_ptr() as usize;
    if address.is_multiple_of(align) {
        return Ok(());
    }
    Err(DmaError::AlignMismatch {
        required: align,
        // The reported value is a plain CPU address here, not a device address: the
        // caller writes through this alias.
        address: DmaAddr::from(address as u64),
    })
}

/// Number of base pages one nonzero layout needs.
fn layout_page_count(layout: Layout) -> Result<NonZeroUsize, DmaError> {
    NonZeroUsize::new(layout.size().div_ceil(PAGE_SIZE_4K)).ok_or(DmaError::NoMemory)
}

/// Alignment one allocation has to satisfy on both sides.
///
/// The device alignment and the layout's own alignment hold for the same block
/// start, so the stronger of the two is requested instead of relaxing either, and
/// a block is at least one base page. The page allocator expresses an alignment
/// as a power-of-two mask, so an unexpressible value is refused instead of being
/// rounded into one that no longer describes the request.
fn layout_align(layout: Layout, constraints: DmaConstraints) -> Result<usize, DmaError> {
    let align = layout.align().max(constraints.align).max(PAGE_SIZE_4K);
    if !align.is_power_of_two() {
        return Err(DmaError::DirectAlignUnsupported { align });
    }
    Ok(align)
}

/// Placement the device address mask allows.
///
/// A mask that covers the complete address space places no requirement at all.
/// Every other mask becomes the half-open physical range of the addresses it
/// admits, which keeps the DMA32 upper bound of the previous allocator entry
/// point: a mask of `u32::MAX` still means "below 4 GiB", and the range ends one
/// byte past the last address that mask admits.
fn placement_for_mask(dma_mask: u64) -> Placement {
    match dma_mask
        .checked_add(1)
        .and_then(|end| usize::try_from(end).ok())
    {
        Some(end) => Placement::Within(PhysAddrRange::new(
            PhysAddr::from_usize(0),
            PhysAddr::from_usize(end),
        )),
        None => Placement::Anywhere,
    }
}

/// Re-checks the addresses the allocator reported against the device limits.
///
/// The allocation already obeys the request, but the backend publishes the result
/// to a device, so a page allocator that deviates from its own contract has to
/// fail here instead of handing out an unusable buffer.
fn validate_allocated_segment(
    segment: PageSegment,
    constraints: DmaConstraints,
    align: usize,
) -> Result<(), DmaError> {
    let dma_addr = segment_dma_addr(segment);
    let carrier_bytes = segment.page_count.get() * PAGE_SIZE_4K;
    // The complete carrier, not only the transfer, has to stay inside the mask: a
    // rounded block that runs past it would place device-visible memory outside
    // the window the device can address.
    if !dma_range_fits_mask(dma_addr.as_u64(), carrier_bytes, constraints.addr_mask) {
        return Err(DmaError::DmaMaskNotMatch {
            addr: dma_addr,
            mask: constraints.addr_mask,
        });
    }
    if !dma_addr_is_aligned(dma_addr.as_u64(), align) {
        return Err(DmaError::AlignMismatch {
            required: align,
            address: dma_addr,
        });
    }
    let virtual_start = segment.virtual_start.as_usize();
    if !virtual_start.is_multiple_of(align) {
        // The reported value is a plain virtual address here, not a device
        // address: the caller writes through this pointer, so the layout's own
        // alignment has to hold on the CPU side as well.
        return Err(DmaError::AlignMismatch {
            required: align,
            address: DmaAddr::from(virtual_start as u64),
        });
    }
    Ok(())
}

/// Device address of one allocated segment.
///
/// This backend programs no translation, so the device sees the physical pages
/// themselves. The value comes from the allocator's own segment and never from
/// the CPU pointer.
fn segment_dma_addr(segment: PageSegment) -> DmaAddr {
    DmaAddr::from(segment.physical_start.as_usize() as u64)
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

struct CoherentDmaPolicy;

impl CoherentDmaPolicy {
    /// Installs the uncached alias of one freshly allocated extent.
    ///
    /// The extent is a nonzero allocation, so the platform is always asked for a
    /// real alias and is never handed a numerical zero as if it were a mapping.
    fn map_uncached(allocation: NonNull<u8>, num_pages: usize) -> DmaCoherentMappingOutcome {
        crate::klib::mem_map_dma_coherent_uncached(allocation, num_pages * PAGE_SIZE_4K)
    }

    /// Removes the uncached alias before its pages are returned.
    ///
    /// A coherent record only exists for a nonzero allocation, so the alias
    /// describes at least one page. No other path may release these pages, so a
    /// failed removal is reported as a coherent release failure.
    fn unmap_alias(alias: usize, num_pages: usize) -> Result<(), DmaError> {
        // A coherent record only exists for a nonzero allocation and only after
        // the platform returned a non-null alias, so this address is a real
        // mapping; a missing one keeps the pages quarantined.
        let alias = NonNull::new(alias as *mut u8).ok_or(DmaError::CoherentReleaseFailed)?;
        crate::klib::mem_unmap_dma_coherent(alias, num_pages * PAGE_SIZE_4K)
            .map_err(|_| DmaError::CoherentReleaseFailed)
    }
}

/// Runs one coherent release: the alias is removed first, and the pages are handed
/// back only when no alias remains.
///
/// A failed alias removal returns its error unchanged and never calls
/// `release_pages`, so the caller still owns the pages and keeps them quarantined.
fn release_coherent_pages(
    unmap_alias: impl FnOnce() -> Result<(), DmaError>,
    release_pages: impl FnOnce(),
) -> Result<(), DmaError> {
    unmap_alias()?;
    release_pages();
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CoherentMappingFailure {
    Reclaim,
    Quarantine,
}

fn finish_coherent_mapping(
    outcome: DmaCoherentMappingOutcome,
) -> Result<NonNull<u8>, CoherentMappingFailure> {
    match outcome {
        DmaCoherentMappingOutcome::Mapped(alias) => Ok(alias),
        DmaCoherentMappingOutcome::NotStarted(_) => Err(CoherentMappingFailure::Reclaim),
        // The PTE update may already be visible on only part of the CPU set.
        // Returning these pages to the allocator could let cached and uncached
        // aliases race with a new owner, so quarantine them permanently.
        DmaCoherentMappingOutcome::StateUncertain(_) => Err(CoherentMappingFailure::Quarantine),
    }
}

/// # Safety
///
/// The handle's CPU pointer must be writable for its full layout and must not
/// yet be observable by another owner.
unsafe fn initialize_coherent_handle(handle: DmaAllocHandle) -> DmaAllocHandle {
    unsafe { handle.as_ptr().write_bytes(0, handle.size()) };
    handle
}

impl DmaOp for KlibDma {
    fn page_size(&self) -> usize {
        PAGE_SIZE_4K
    }

    unsafe fn alloc_contiguous(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Option<DmaAllocHandle> {
        if layout.size() == 0 {
            // A zero-sized request owns no page and carries no release record.
            return Some(empty_handle(layout));
        }
        let allocation = allocate_pages(constraints, layout).ok()?;
        let cpu_addr = cpu_pointer(allocation.segment).ok()?;
        let owner: Box<dyn Any + Send> = Box::try_new(WriteBackPages {
            _pages: allocation.pages,
        })
        .ok()?;
        // SAFETY: the record is the only owner of the pages, `cpu_addr` is that
        // owner's CPU mapping and the device address comes from the same allocator
        // segment.
        Some(unsafe {
            DmaAllocHandle::new_contiguous_physical_with_owner(
                cpu_addr,
                cpu_addr,
                DmaPhysAddr::new(allocation.segment.physical_start.as_usize() as u64),
                segment_dma_addr(allocation.segment),
                layout,
                owner,
            )
        })
    }

    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) {
        if handle.size() == 0 {
            // A zero-sized allocation owns no page and no record.
            return;
        }
        // The record is the only release path: dropping it returns the pages. A
        // handle published by another path matches no record, so it keeps its owner
        // instead of being freed through the wrong protocol.
        let _ = unsafe { handle.into_backend_owner::<WriteBackPages>() }.map(drop);
    }

    unsafe fn alloc_coherent(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Option<DmaAllocHandle> {
        if layout.size() == 0 {
            return Some(empty_handle(layout));
        }
        let allocation = allocate_pages(constraints, layout).ok()?;
        let allocation_ptr = cpu_pointer(allocation.segment).ok()?;
        let num_pages = allocation.segment.page_count.get();
        // The record is reserved before the platform installs the alias: no
        // allocation may fail after that point, because losing the record would
        // leave an extent that no release path can find.
        let mut record: Box<MaybeUninit<CoherentPages>> = Box::try_new_uninit().ok()?;
        let alias = match finish_coherent_mapping(CoherentDmaPolicy::map_uncached(
            allocation_ptr,
            num_pages,
        )) {
            Ok(alias) => alias,
            // The mapping transaction never started, so the owner can still return
            // the pages to the allocator.
            Err(CoherentMappingFailure::Reclaim) => return None,
            // The final alias state cannot be proven, so the pages stay quarantined
            // instead of returning to the allocator while a mapping may still reach
            // them.
            Err(CoherentMappingFailure::Quarantine) => {
                core::mem::forget(allocation.pages);
                return None;
            }
        };
        // The runtime only page-aligns the alias, while this allocation was planned
        // with a stronger CPU alignment that its callers rely on, so the alias is
        // checked before anything is published.
        if require_alias_alignment(alias, allocation.align).is_err() {
            // The alias is installed but was never published. It is released through
            // the same record a published handle uses, so the unmap runs before the
            // pages return to the allocator, and a release whose unmap cannot be
            // confirmed keeps the owner instead of dropping the pages.
            record.write(CoherentPages {
                pages: allocation.pages,
                alias: alias.as_ptr() as usize,
                num_pages,
            });
            // SAFETY: the record was initialized exactly once and owns the pages and
            // the alias of this unpublished allocation.
            let unpublished: Box<CoherentPages> = unsafe { record.assume_init() };
            let _ = (*unpublished).release();
            return None;
        }
        record.write(CoherentPages {
            pages: allocation.pages,
            alias: alias.as_ptr() as usize,
            num_pages,
        });
        // SAFETY: the record was initialized exactly once and now owns the allocator
        // pages together with the alias that maps them.
        let owner: Box<dyn Any + Send> = unsafe { record.assume_init() };
        // SAFETY: the handle publishes the uncached alias as its CPU mapping, keeps
        // the allocator mapping privately for the release, and reports the physical
        // start of those same pages.
        let handle = unsafe {
            DmaAllocHandle::new_contiguous_physical_with_owner(
                alias,
                allocation_ptr,
                DmaPhysAddr::new(allocation.segment.physical_start.as_usize() as u64),
                segment_dma_addr(allocation.segment),
                layout,
                owner,
            )
        };
        Some(unsafe { initialize_coherent_handle(handle) })
    }

    unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        if handle.size() == 0 {
            // A zero-sized allocation owns no page, no alias and no record.
            return Ok(());
        }
        // SAFETY: the handle was created by `alloc_coherent`, which owns the only
        // release record of these pages and of their alias.
        match unsafe { handle.into_backend_owner::<CoherentPages>() } {
            Ok(record) => (*record).release(),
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
        let dma_addr = direct_dma_addr(addr);

        // A caller buffer that already fits the device range is mapped in place.
        // This backend programs no translation, so it only owns storage when the
        // buffer has to be bounced.
        if dma_mapping_can_be_direct(dma_addr.as_u64(), size.get(), constraints) {
            return Ok(unsafe { DmaMapHandle::new(addr, dma_addr, layout, None) });
        }

        let mut allocation = allocate_pages(constraints, layout)?;
        let bounce = cpu_pointer(allocation.segment)?;
        // Every byte of the bounce extent gets defined contents while the CPU is its
        // only owner: a device that writes only part of a `FromDevice` mapping must
        // not hand another owner's previous bytes to the copied-back range.
        allocation.pages.zero();
        let owner: Box<dyn Any + Send> = Box::try_new(BouncePages {
            _pages: allocation.pages,
        })
        .map_err(|_| DmaError::NoMemory)?;
        // SAFETY: `bounce` is the CPU mapping of the pages moved into `owner`, `addr`
        // stays caller-owned for the mapping lifetime by the `DmaOp` contract, and
        // the device address comes from the same segment.
        Ok(unsafe {
            DmaMapHandle::new_with_owner(
                addr,
                segment_dma_addr(allocation.segment),
                layout,
                Some(bounce),
                owner,
            )
        })
    }

    unsafe fn unmap_streaming(&self, handle: DmaMapHandle) {
        if handle.bounce_ptr().is_none() {
            // A mapping of the caller's own buffer owns no storage here.
            return;
        }
        // The record is the only release path: a handle that matches no record
        // keeps its pages instead of freeing another backend's storage.
        let _ = unsafe { handle.into_backend_owner::<BouncePages>() }.map(drop);
    }

    fn flush(&self, addr: NonNull<u8>, size: usize) {
        mb();
        crate::klib::dma_cache_clean(VirtAddr::from_usize(addr.as_ptr() as usize), size);
    }

    fn invalidate(&self, addr: NonNull<u8>, size: usize) {
        crate::klib::dma_cache_invalidate(VirtAddr::from_usize(addr.as_ptr() as usize), size);
        mb();
    }

    fn flush_invalidate(&self, addr: NonNull<u8>, size: usize) {
        mb();
        crate::klib::dma_cache_clean_invalidate(VirtAddr::from_usize(addr.as_ptr() as usize), size);
        mb();
    }
}

fn phys_addr_from_ptr(ptr: NonNull<u8>) -> DmaPhysAddr {
    let virt = VirtAddr::from_usize(ptr.as_ptr() as usize);
    DmaPhysAddr::new(crate::klib::mem_virt_to_phys(virt).as_usize() as u64)
}

/// Direct devices consume physical addresses, so one translation of the CPU
/// pointer also yields the device address of a buffer without a window between
/// the two spaces.
fn direct_dma_addr(ptr: NonNull<u8>) -> DmaAddr {
    DmaAddr::from(phys_addr_from_ptr(ptr).as_u64())
}

fn dma_range_fits_mask(dma_addr: u64, size: usize, dma_mask: u64) -> bool {
    if size == 0 {
        dma_addr <= dma_mask
    } else {
        dma_addr
            .checked_add(size.saturating_sub(1) as u64)
            .map(|end| end <= dma_mask)
            .unwrap_or(false)
    }
}

fn dma_addr_is_aligned(dma_addr: u64, align: usize) -> bool {
    dma_addr.is_multiple_of(align.max(1) as u64)
}

fn dma_mapping_can_be_direct(dma_addr: u64, size: usize, constraints: DmaConstraints) -> bool {
    let align = constraints.align.max(1);
    // A direct streaming mapping transfers cache-line ownership to the device.
    // Keep both ends aligned so unrelated heap objects cannot share that range.
    dma_range_fits_mask(dma_addr, size, constraints.addr_mask)
        && dma_addr_is_aligned(dma_addr, align)
        && size.is_multiple_of(align)
}

#[cfg(test)]
mod tests {
    use alloc::{rc::Rc, vec::Vec};
    use core::cell::RefCell;

    use super::*;
    use crate::KlibError;

    fn segment(physical_start: usize, virtual_start: usize, pages: usize) -> PageSegment {
        PageSegment {
            physical_start: PhysAddr::from_usize(physical_start),
            virtual_start: VirtAddr::from_usize(virtual_start),
            page_count: NonZeroUsize::new(pages).expect("a test segment owns pages"),
        }
    }

    #[test]
    fn coherent_release_unmaps_alias_before_freeing_original_pages() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let unmap_events = events.clone();
        let free_events = events.clone();

        let result = release_coherent_pages(
            move || {
                unmap_events.borrow_mut().push("unmap_alias");
                Ok(())
            },
            move || free_events.borrow_mut().push("free"),
        );

        assert_eq!(result, Ok(()));
        assert_eq!(*events.borrow(), ["unmap_alias", "free"]);
    }

    #[test]
    fn coherent_release_quarantines_pages_when_alias_unmap_fails() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let unmap_events = events.clone();
        let free_events = events.clone();

        let result = release_coherent_pages(
            move || {
                unmap_events.borrow_mut().push("unmap_alias");
                Err(DmaError::CoherentReleaseFailed)
            },
            move || free_events.borrow_mut().push("free"),
        );

        assert_eq!(result, Err(DmaError::CoherentReleaseFailed));
        assert_eq!(*events.borrow(), ["unmap_alias"]);
    }

    #[test]
    fn coherent_mapping_marks_not_started_pages_as_reclaimable() {
        let result = finish_coherent_mapping(DmaCoherentMappingOutcome::NotStarted(
            KlibError::Unsupported,
        ));

        assert_eq!(result, Err(CoherentMappingFailure::Reclaim));
    }

    #[test]
    fn unaligned_coherent_alias_is_never_published_and_unmaps_before_reclaim() {
        let alias = NonNull::new(0x1000 as *mut u8).unwrap();

        // A platform installs the page-aligned alias, which does not satisfy the
        // stronger alignment this allocation was planned with, so it must not reach a
        // typed handle.
        assert_eq!(
            require_alias_alignment(alias, 0x2000),
            Err(DmaError::AlignMismatch {
                required: 0x2000,
                address: DmaAddr::from(0x1000),
            })
        );
        assert_eq!(require_alias_alignment(alias, PAGE_SIZE_4K), Ok(()));

        // Releasing that unpublished alias reuses the coherent sequence: the unmap
        // runs first, and only then may the pages be reclaimed.
        let events = Rc::new(RefCell::new(Vec::new()));
        let unmap_events = events.clone();
        let reclaim_events = events.clone();
        let released = release_coherent_pages(
            move || {
                unmap_events.borrow_mut().push("unmap_alias");
                Ok(())
            },
            move || reclaim_events.borrow_mut().push("reclaim_pages"),
        );

        assert_eq!(released, Ok(()));
        assert_eq!(*events.borrow(), ["unmap_alias", "reclaim_pages"]);
    }

    #[test]
    fn coherent_mapping_marks_uncertain_pages_for_quarantine() {
        let result = finish_coherent_mapping(DmaCoherentMappingOutcome::StateUncertain(
            KlibError::TimedOut,
        ));

        assert_eq!(result, Err(CoherentMappingFailure::Quarantine));
    }

    #[test]
    fn device_mask_becomes_a_half_open_placement() {
        assert_eq!(
            placement_for_mask(0xFFF),
            Placement::Within(PhysAddrRange::new(
                PhysAddr::from_usize(0),
                PhysAddr::from_usize(0x1000),
            )),
            "a mask admits its own addresses, so the range ends one byte past the last of them"
        );
        assert_eq!(
            placement_for_mask(u64::MAX),
            Placement::Anywhere,
            "a mask covering the whole address space places no requirement"
        );
    }

    #[test]
    fn allocation_alignment_is_tightened_to_a_page_power_of_two() {
        let constraints = DmaConstraints::new(u64::MAX);
        let one_byte = Layout::from_size_align(1, 1).unwrap();

        assert_eq!(layout_align(one_byte, constraints), Ok(PAGE_SIZE_4K));
        assert_eq!(
            layout_align(one_byte, constraints.with_align(0x2000)),
            Ok(0x2000),
            "the stronger alignment wins instead of either side being relaxed"
        );
        assert_eq!(
            layout_align(one_byte, constraints.with_align(0x3000)),
            Err(DmaError::DirectAlignUnsupported { align: 0x3000 }),
            "an alignment without an exact page mask is refused instead of rounded"
        );
    }

    #[test]
    fn device_mask_covers_the_complete_carrier_not_only_the_transfer() {
        let constraints = DmaConstraints::new(0x1FFF);

        assert_eq!(
            validate_allocated_segment(segment(0, 0x1000, 2), constraints, PAGE_SIZE_4K),
            Ok(()),
            "the complete two-page block ends exactly on the last admitted byte"
        );
        assert_eq!(
            validate_allocated_segment(segment(0x1000, 0x2000, 2), constraints, PAGE_SIZE_4K),
            Err(DmaError::DmaMaskNotMatch {
                addr: DmaAddr::from(0x1000),
                mask: 0x1FFF,
            }),
            "a block that runs past the mask is rejected even when its transfer would fit"
        );
    }

    #[test]
    fn allocation_keeps_the_alignment_on_both_sides() {
        let constraints = DmaConstraints::new(u64::MAX);

        assert_eq!(
            validate_allocated_segment(segment(0x1000, 0x1000, 1), constraints, 0x2000),
            Err(DmaError::AlignMismatch {
                required: 0x2000,
                address: DmaAddr::from(0x1000),
            })
        );
        assert_eq!(
            validate_allocated_segment(segment(0x2000, 0x1000, 1), constraints, 0x2000),
            Err(DmaError::AlignMismatch {
                required: 0x2000,
                address: DmaAddr::from(0x1000),
            }),
            "the caller writes through the CPU pointer, so the layout alignment holds there too"
        );
    }

    #[test]
    fn coherent_allocation_publishes_the_independent_cpu_alias() {
        let alias = NonNull::new(0x8000 as *mut u8).unwrap();
        let mapped = finish_coherent_mapping(DmaCoherentMappingOutcome::Mapped(alias));

        assert_eq!(mapped, Ok(alias));
    }

    #[test]
    fn coherent_allocation_is_zeroed_through_the_published_alias() {
        let mut allocation = [0_u8; 8];
        let mut alias_bytes = [0xa5_u8; 8];
        let allocation_ptr = NonNull::from_mut(&mut allocation[0]);
        let alias = NonNull::from_mut(&mut alias_bytes[0]);
        let layout = Layout::from_size_align(alias_bytes.len(), 1).unwrap();
        let handle =
            unsafe { DmaAllocHandle::new(alias, allocation_ptr, 0x1000_u64.into(), layout) };

        let handle = unsafe { initialize_coherent_handle(handle) };

        assert_eq!(handle.as_ptr(), alias);
        assert_eq!(alias_bytes, [0; 8]);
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
    fn zero_device_dma_address_remains_a_valid_numerical_address() {
        assert!(dma_range_fits_mask(0, PAGE_SIZE_4K, u64::MAX));
        assert!(dma_addr_is_aligned(0, PAGE_SIZE_4K));
    }

    #[test]
    fn direct_streaming_mapping_requires_an_isolated_aligned_range() {
        let constraints = DmaConstraints::new(u32::MAX as u64).with_align(64);

        assert!(dma_mapping_can_be_direct(0x1000, 64, constraints));
        assert!(dma_mapping_can_be_direct(0x1000, 128, constraints));
        assert!(!dma_mapping_can_be_direct(0x1000, 9, constraints));
        assert!(!dma_mapping_can_be_direct(0x1001, 64, constraints));
    }
}
