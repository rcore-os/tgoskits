use alloc::boxed::Box;
use core::{alloc::Layout, any::Any, num::NonZeroUsize, ptr::NonNull};

use ax_alloc::{
    OwnedPages, PageLayout, PageRequest, PageSegment, Placement, UsageKind, global_allocator,
};
use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, PhysAddrRange, VirtAddr};
use dma_api::{
    DeviceDma, DmaAddr, DmaAllocHandle, DmaConstraints, DmaDeviceInfo, DmaDirection, DmaError,
    DmaMapHandle, DmaOp, DmaPhysAddr,
};
use mbarrier::mb;

#[path = "dma/direct.rs"]
mod direct;

#[path = "dma/placement.rs"]
mod placement;

pub use direct::{NonCacheableDmaOwner, bind_direct};
pub use placement::DirectPagePlan;

/// DMA operation provider that allocates and maps buffers through [`crate::Klib`].
pub struct KlibDma;

static DMA: KlibDma = KlibDma;

/// Returns the shared DMA operation provider.
pub fn op() -> &'static KlibDma {
    &DMA
}

/// Creates a DMA view for one device using this kernel DMA backend.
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
}

/// Apply the same address mask and CPU alignment to WB and NC allocations.
fn page_request(constraints: DmaConstraints, layout: Layout) -> Result<PageRequest, DmaError> {
    let align = layout_align(layout, constraints)?;
    Ok(PageRequest {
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
        reclaim: ax_alloc::ReclaimPolicy::OnFailure,
    })
}

fn allocate_pages(constraints: DmaConstraints, layout: Layout) -> Result<Allocation, DmaError> {
    let request = page_request(constraints, layout)?;
    let align = request.physical_alignment;
    let pages = global_allocator()
        .allocate_pages(request)
        .map_err(|_| DmaError::NoMemory)?;
    // A contiguous request is served by one block, and only a real single
    // segment describes this layout; any other owner returns its pages when it is
    // dropped.
    let segment = pages.contiguous_segment().ok_or(DmaError::NoMemory)?;
    validate_allocated_segment(segment, constraints, align)?;
    Ok(Allocation { pages, segment })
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
        // SAFETY: forwards the same allocation contract.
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
        let request = page_request(constraints, layout)?;
        let count = request.count;
        let align = request.physical_alignment;
        let handle = direct::allocate_nc(
            layout,
            || [request],
            |segment| {
                if segment.page_count != count {
                    return Err(DmaError::MappingFailed);
                }
                validate_allocated_segment(segment, constraints, align)?;
                Ok(segment_dma_addr(segment))
            },
        )?;
        // SAFETY: the validated run is exclusive and has not been published.
        unsafe { handle.as_ptr().write_bytes(0, layout.size()) };
        Ok(handle)
    }

    unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        // SAFETY: the caller has retired all CPU and device access.
        unsafe { direct::release_nc(handle) }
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

    use super::*;

    fn segment(physical_start: usize, virtual_start: usize, pages: usize) -> PageSegment {
        PageSegment {
            physical_start: PhysAddr::from_usize(physical_start),
            virtual_start: VirtAddr::from_usize(virtual_start),
            page_count: NonZeroUsize::new(pages).expect("a test segment owns pages"),
        }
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
