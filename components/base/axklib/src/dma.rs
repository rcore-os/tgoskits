use alloc::boxed::Box;
use core::{alloc::Layout, any::Any, num::NonZeroUsize, ptr::NonNull};

use ax_alloc::{
    OwnedPages, PageRequest, PageSegment, PhysicalBoundary, Placement, UsageKind, global_allocator,
};
use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, PhysAddrRange, VirtAddr};
use dma_api::{
    CacheOps, DeviceDma, DmaAddr, DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache,
    DmaCoherency, DmaConstraints, DmaDeviceInfo, DmaDirection, DmaError, DmaMapHandle, DmaPhysAddr,
    DmaStreaming,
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

/// Creates a DMA view for one device using this kernel DMA backend.
pub fn device(info: DmaDeviceInfo) -> DeviceDma {
    DeviceDma::new(info, op())
}

/// Returns the shared DMA operation provider.
pub fn op() -> &'static KlibDma {
    &DMA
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

// SAFETY: successful handles retain their unique backing until retirement;
// failed retirement leaves the backing quarantined instead of reusing it.
unsafe impl DmaAllocation for KlibDma {
    fn page_size(&self) -> usize {
        PAGE_SIZE_4K
    }

    unsafe fn alloc_contiguous(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        if layout.size() == 0 {
            // A zero-sized request owns no page and carries no release record.
            return Ok(empty_handle(layout));
        }
        constraints.validate_range(DmaAddr::from(0), layout.size())?;
        let allocation = allocate_pages(constraints, layout)?;
        let cpu_addr = cpu_pointer(allocation.segment)?;
        let owner: Box<dyn Any + Send> = Box::try_new(WriteBackPages {
            _pages: allocation.pages,
        })
        .map_err(|_| DmaError::NoMemory)?;
        // SAFETY: the record is the only owner of the pages, `cpu_addr` is that
        // owner's CPU mapping and the device address comes from the same allocator
        // segment.
        Ok(unsafe {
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

    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        if handle.size() == 0 {
            // A zero-sized allocation owns no page and no record.
            return Ok(());
        }
        // The record is the only release path: dropping it returns the pages. A
        // handle published by another path matches no record, so it keeps its owner
        // instead of being freed through the wrong protocol.
        // SAFETY: the caller retired access to this backend-owned extent.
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
        constraints.validate_range(DmaAddr::from(0), layout.size())?;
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
                constraints.validate_range(segment_dma_addr(segment), layout.size())?;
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
}

// SAFETY: mappings retain their device backing until retirement, and borrowed
// caller buffers remain separate from any translation retained on failure.
unsafe impl DmaStreaming for KlibDma {
    unsafe fn map_streaming(
        &self,
        constraints: DmaConstraints,
        addr: NonNull<u8>,
        size: NonZeroUsize,
        _direction: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError> {
        let align = direct::normalized_align(constraints.align)?;
        let constraints = DmaConstraints {
            align,
            ..constraints
        };
        if let Some(boundary) = constraints.boundary {
            direct::period(boundary, size.get())?;
        }
        constraints.validate_range(DmaAddr::from(0), size.get())?;
        let layout = Layout::from_size_align(size.get(), align)?;

        // `Klib` exposes neither a physical-contiguity/direct-map proof nor a
        // data-cache line size query, and `DmaStreaming::map_streaming` carries
        // no coherency flag. Borrowed memory therefore cannot be proven safe
        // for in-place DMA here and always uses zeroed bounce pages.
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
        // stays caller-owned for the mapping lifetime by the `DmaStreaming` contract, and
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

    unsafe fn unmap_streaming(&self, handle: DmaMapHandle) -> Result<(), DmaError> {
        // The record is the only release path: a handle that matches no record
        // keeps its pages instead of freeing another backend's storage.
        // SAFETY: the caller retired access to this backend-owned extent.
        unsafe { handle.into_backend_owner::<BouncePages>() }
            .map(drop)
            .map_err(|_| DmaError::UnmapFailed)
    }
}

impl DmaBinding for KlibDma {}

impl DmaCache for KlibDma {
    fn cache_ops(&self) -> Option<&dyn CacheOps> {
        crate::klib::dma_has_cache_maintenance().then_some(self)
    }

    unsafe fn sync_alloc_for_device(
        &self,
        handle: &DmaAllocHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
    ) {
        // SAFETY: forwarded from the `DmaCache::sync_alloc_for_device` contract.
        unsafe {
            sync_alloc_range_for_device(self.cache_ops(), handle, offset, size, direction);
        }
    }

    unsafe fn sync_map_for_device(
        &self,
        handle: &DmaMapHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
        coherency: DmaCoherency,
    ) {
        // SAFETY: forwarded from the `DmaCache::sync_map_for_device` contract.
        unsafe {
            sync_bounce_map_for_device(
                self.cache_ops(),
                handle,
                offset,
                size,
                direction,
                coherency,
                "KlibDma streaming handles always own bounce pages",
            );
        }
    }
}

impl CacheOps for KlibDma {
    unsafe fn flush(&self, addr: NonNull<u8>, size: usize) {
        if size == 0 {
            return;
        }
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

/// Synchronizes one owned write-back allocation sub-range for device access.
///
/// # Safety
/// The caller must satisfy `DmaCache::sync_alloc_for_device`.
pub(super) unsafe fn sync_alloc_range_for_device(
    cache_ops: Option<&dyn CacheOps>,
    handle: &DmaAllocHandle,
    offset: usize,
    size: usize,
    direction: DmaDirection,
) {
    if size == 0 {
        return;
    }
    let ops = cache_ops.expect("admitted DMA backend lost cache maintenance");
    // SAFETY: the caller supplies an in-bounds range of this live handle.
    let addr = unsafe { handle.as_ptr().add(offset) };
    // SAFETY: the caller grants exclusive ownership of this valid handle range.
    unsafe { sync_bytes_for_device(ops, addr, size, direction) };
}

/// Copies and synchronizes one bounce-backed streaming mapping for device access.
///
/// # Safety
/// The caller must satisfy `DmaCache::sync_map_for_device`.
pub(super) unsafe fn sync_bounce_map_for_device(
    cache_ops: Option<&dyn CacheOps>,
    handle: &DmaMapHandle,
    offset: usize,
    size: usize,
    direction: DmaDirection,
    coherency: DmaCoherency,
    missing_bounce_msg: &str,
) {
    if size == 0 {
        return;
    }
    let bounce = handle.bounce_ptr().expect(missing_bounce_msg);
    // SAFETY: the caller supplies an in-bounds range of the owned bounce extent.
    let device_view = unsafe { bounce.add(offset) };
    if matches!(
        direction,
        DmaDirection::ToDevice | DmaDirection::Bidirectional
    ) {
        // SAFETY: the caller keeps the source range live and exclusively owned.
        let source = unsafe { handle.as_ptr().add(offset) };
        // SAFETY: both pointers cover `size` valid bytes of this mapping, and
        // the bounce allocation is separate from the caller's buffer.
        unsafe {
            device_view
                .as_ptr()
                .copy_from_nonoverlapping(source.as_ptr(), size);
        }
    }
    if coherency != DmaCoherency::NonCoherent {
        return;
    }
    let ops = cache_ops.expect("admitted DMA backend lost cache maintenance");
    // SAFETY: the bounce range is valid and exclusively owned for this transition.
    unsafe { sync_bytes_for_device(ops, device_view, size, direction) };
}

/// Issues the cache maintenance operation required before device ownership.
///
/// Write-capable directions clean before invalidating so any CPU-owned bytes
/// sharing a partial cache line reach memory before the line is dropped.
///
/// # Safety
/// `addr..addr + size` must be valid, live, and exclusively owned for DMA.
unsafe fn sync_bytes_for_device(
    ops: &dyn CacheOps,
    addr: NonNull<u8>,
    size: usize,
    direction: DmaDirection,
) {
    if size == 0 {
        return;
    }
    match direction {
        DmaDirection::ToDevice => unsafe { ops.flush(addr, size) },
        DmaDirection::FromDevice | DmaDirection::Bidirectional => unsafe {
            ops.flush_invalidate(addr, size)
        },
    }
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
    constraints.validate_range(segment_dma_addr(segment), layout.size())?;
    Ok(Allocation { pages, segment })
}

/// Apply the same address mask and CPU alignment to WB and NC allocations.
fn page_request(constraints: DmaConstraints, layout: Layout) -> Result<PageRequest, DmaError> {
    let align = layout_align(layout, constraints)?;
    let length = NonZeroUsize::new(layout.size()).ok_or(DmaError::ZeroSizedBuffer)?;
    let mut request = PageRequest::contiguous(layout_page_count(layout)?, UsageKind::Dma)
        .with_physical_alignment(align)
        .with_virtual_alignment(align)
        .with_reclaim(ax_alloc::ReclaimPolicy::OnFailure);
    if let Some(boundary) = constraints.boundary {
        let period = NonZeroUsize::new(direct::period(boundary, layout.size())?)
            .ok_or(DmaError::BoundaryCross {
                addr: DmaAddr::from(0),
                size: layout.size(),
                boundary,
            })?;
        request = request.with_physical_boundary(PhysicalBoundary {
            period,
            offset: 0,
            length,
        });
    }
    // The mask decides where the pages may live. The range is half open and is
    // never widened, so the complete allocated block stays inside the device
    // address range.
    Ok(match placement_for_mask(constraints.max_dma_addr) {
        Placement::Anywhere => request,
        Placement::Within(range) => request.within(range),
    })
}

/// Alignment one allocation has to satisfy on both sides.
///
/// The device alignment and the layout's own alignment hold for the same block
/// start, so the stronger of the two is requested instead of relaxing either, and
/// a block is at least one base page. The page allocator expresses an alignment
/// as a power-of-two mask, so an unexpressible value is refused instead of being
/// rounded into one that no longer describes the request.
fn layout_align(layout: Layout, constraints: DmaConstraints) -> Result<usize, DmaError> {
    let device_align = direct::normalized_align(constraints.align)?;
    Ok(layout.align().max(device_align).max(PAGE_SIZE_4K))
}

/// Number of base pages one nonzero layout needs.
fn layout_page_count(layout: Layout) -> Result<NonZeroUsize, DmaError> {
    NonZeroUsize::new(layout.size().div_ceil(PAGE_SIZE_4K)).ok_or(DmaError::NoMemory)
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
    DmaConstraints::new(constraints.max_dma_addr).validate_range(dma_addr, carrier_bytes)?;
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

fn dma_addr_is_aligned(dma_addr: u64, align: usize) -> bool {
    dma_addr.is_multiple_of(align.max(1) as u64)
}

#[cfg(test)]
mod tests {

    use super::*;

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
            Err(DmaError::AddressOutOfRange {
                addr: DmaAddr::from(0x1000),
                max_dma_addr: 0x1FFF,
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
        assert!(
            DmaConstraints::new(u64::MAX)
                .validate_range(DmaAddr::from(0), PAGE_SIZE_4K)
                .is_ok()
        );
        assert!(dma_addr_is_aligned(0, PAGE_SIZE_4K));
    }

    #[test]
    fn page_request_preserves_device_boundary() {
        let constraints = DmaConstraints::new(u64::MAX).with_boundary(0x1000);
        let layout = Layout::from_size_align(64, 1).unwrap();
        let request = page_request(constraints, layout).expect("power-of-two boundary fits");

        assert_eq!(
            request.physical_boundary,
            Some(ax_alloc::PhysicalBoundary {
                period: NonZeroUsize::new(0x1000).unwrap(),
                offset: 0,
                length: NonZeroUsize::new(64).unwrap(),
            }),
            "KlibDma must propagate the periodic boundary to the page allocator"
        );
    }

    #[test]
    fn page_request_rejects_invalid_boundary_and_align() {
        let layout = Layout::from_size_align(64, 64).unwrap();
        assert_eq!(
            page_request(DmaConstraints::new(u64::MAX).with_align(3), layout).err(),
            Some(DmaError::DirectAlignUnsupported { align: 3 }),
            "a stronger layout alignment must not hide an unexpressible device alignment"
        );
        assert_eq!(
            page_request(DmaConstraints::new(u64::MAX).with_boundary(3000), layout).err(),
            Some(DmaError::BoundaryCross {
                addr: DmaAddr::from(0),
                size: 64,
                boundary: 3000,
            })
        );
        let small_boundary = Layout::from_size_align(128, 1).unwrap();
        assert_eq!(
            page_request(
                DmaConstraints::new(u64::MAX).with_boundary(64),
                small_boundary
            )
            .err(),
            Some(DmaError::BoundaryCross {
                addr: DmaAddr::from(0),
                size: 128,
                boundary: 64,
            })
        );
    }

    #[test]
    fn sync_device_uses_flush_for_to_device_and_flush_invalidate_for_writes() {
        use core::cell::RefCell;

        #[derive(Default)]
        struct RecordingCache {
            ops: RefCell<alloc::vec::Vec<(&'static str, usize, usize)>>,
        }

        impl CacheOps for RecordingCache {
            unsafe fn flush(&self, addr: NonNull<u8>, size: usize) {
                self.ops.borrow_mut().push(("flush", addr.as_ptr() as usize, size));
            }

            unsafe fn invalidate(&self, addr: NonNull<u8>, size: usize) {
                self.ops
                    .borrow_mut()
                    .push(("invalidate", addr.as_ptr() as usize, size));
            }

            unsafe fn flush_invalidate(&self, addr: NonNull<u8>, size: usize) {
                self.ops
                    .borrow_mut()
                    .push(("flush_invalidate", addr.as_ptr() as usize, size));
            }
        }

        let recorder = RecordingCache::default();
        let mut source = [0x11u8, 0x22, 0x33, 0x44];
        let mut bounce = [0xAAu8; 4];
        let source_ptr = NonNull::new(source.as_mut_ptr()).unwrap();
        let bounce_ptr = NonNull::new(bounce.as_mut_ptr()).unwrap();
        let bounce_addr = bounce_ptr.as_ptr() as usize;
        let layout = Layout::from_size_align(4, 1).unwrap();
        let handle = unsafe {
            DmaMapHandle::new(source_ptr, DmaAddr::from(0x1000), layout, Some(bounce_ptr))
        };

        unsafe {
            sync_bounce_map_for_device(
                Some(&recorder),
                &handle,
                0,
                4,
                DmaDirection::ToDevice,
                DmaCoherency::NonCoherent,
                "bounce",
            );
        }
        assert_eq!(
            unsafe { core::slice::from_raw_parts(bounce_ptr.as_ptr(), 4) },
            &[0x11, 0x22, 0x33, 0x44]
        );

        unsafe {
            handle.as_ptr().write_bytes(0x55, 4);
        }
        unsafe {
            sync_bounce_map_for_device(
                Some(&recorder),
                &handle,
                0,
                4,
                DmaDirection::FromDevice,
                DmaCoherency::NonCoherent,
                "bounce",
            );
        }
        assert_eq!(
            unsafe { core::slice::from_raw_parts(bounce_ptr.as_ptr(), 4) },
            &[0x11, 0x22, 0x33, 0x44]
        );

        unsafe {
            sync_bounce_map_for_device(
                Some(&recorder),
                &handle,
                0,
                4,
                DmaDirection::Bidirectional,
                DmaCoherency::Coherent,
                "bounce",
            );
        }
        assert_eq!(
            unsafe { core::slice::from_raw_parts(bounce_ptr.as_ptr(), 4) },
            &[0x55; 4]
        );

        assert_eq!(
            *recorder.ops.borrow(),
            alloc::vec![
                ("flush", bounce_addr, 4),
                ("flush_invalidate", bounce_addr, 4),
            ]
        );
    }

    #[test]
    fn unmap_streaming_rejects_handle_without_bounce_owner() {
        let mut byte = 0u8;
        let layout = Layout::from_size_align(1, 1).unwrap();
        let handle = unsafe {
            DmaMapHandle::new(
                NonNull::new(&mut byte).unwrap(),
                DmaAddr::from(0x1000),
                layout,
                None,
            )
        };
        assert_eq!(
            unsafe { DMA.unmap_streaming(handle) },
            Err(DmaError::UnmapFailed)
        );
    }

    fn segment(physical_start: usize, virtual_start: usize, pages: usize) -> PageSegment {
        PageSegment {
            physical_start: PhysAddr::from_usize(physical_start),
            virtual_start: VirtAddr::from_usize(virtual_start),
            page_count: NonZeroUsize::new(pages).expect("a test segment owns pages"),
        }
    }
}
