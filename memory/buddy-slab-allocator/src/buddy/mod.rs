//! Buddy page allocator — page-metadata-based with intrusive free lists.
//!
//! The allocator manages one or more contiguous virtual address ranges ("sections").
//! Each section stores its own [`BuddySection`] descriptor and [`PageMeta`] array
//! in the caller-provided region prefix, enabling O(1) free-list operations
//! without any dynamic allocation.
//!
//! A section is registered as one linearly mapped region: the allocator caches
//! the section's physical base once and derives every block's physical address
//! with that offset. Physical-range and physical-alignment requests are
//! therefore evaluated on the cached base plus the section-relative page frame
//! number instead of translating each candidate address.

pub mod page_meta;
mod request;

use core::ptr;

pub use page_meta::{PFN_NONE, PageFlags, PageMeta};
use page_meta::{free_list_remove, link_free_head};
pub use request::{AllocatedBlock, PageConstraints, PhysicalBoundary, PlacementPreference};
use request::{PagePlan, SectionPlan};

#[cfg(target_pointer_width = "64")]
use crate::interface;
use crate::{
    align_up,
    error::{AllocError, AllocResult},
    is_aligned,
};

/// Maximum buddy order. With 4 KiB pages this gives 2^20 × 4 KiB = 4 GiB blocks.
pub const MAX_ORDER: usize = 20;

fn normalize_region(
    region_start: usize,
    region_size: usize,
    granule: usize,
) -> Option<(usize, usize)> {
    if region_size == 0 || !granule.is_power_of_two() {
        return None;
    }
    let region_end = region_start.checked_add(region_size)?;
    let usable_start = align_up(region_start, granule);
    let usable_end = region_end & !(granule - 1);
    if usable_end <= usable_start {
        return None;
    }
    Some((usable_start, usable_end - usable_start))
}

pub(crate) struct RegionLayout {
    pub(crate) section_start: usize,
    pub(crate) meta_start: usize,
    pub(crate) managed_heap_start: usize,
    pub(crate) managed_heap_size: usize,
}

pub(crate) struct SectionInitSpec {
    pub(crate) region_start: usize,
    pub(crate) region_size: usize,
    pub(crate) section_ptr: *mut BuddySection,
    pub(crate) meta_ptr: *mut u8,
    pub(crate) meta_size: usize,
    pub(crate) heap_start: usize,
    pub(crate) heap_size: usize,
}

/// Public read-only summary of a managed section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManagedSection {
    /// Virtual start address of the allocator-managed heap.
    pub start: usize,
    /// Size of the allocator-managed heap in bytes, excluding metadata.
    pub size: usize,
    /// Number of heap pages currently available for allocation.
    pub free_pages: usize,
    /// Total number of heap pages managed by this section.
    pub total_pages: usize,
}

/// Per-region buddy state stored in the region prefix.
#[repr(C)]
pub(crate) struct BuddySection {
    pub(crate) next: *mut BuddySection,
    /// Previous section in physical-address order; null at the head.
    pub(crate) prev: *mut BuddySection,
    pub(crate) region_start: usize,
    pub(crate) region_size: usize,
    /// Physical address of `region_start`; the whole region is linearly mapped.
    pub(crate) phys_region_start: usize,
    /// Physical address of `heap_start`; the whole section is linearly mapped.
    pub(crate) phys_start: usize,
    pub(crate) meta: *mut PageMeta,
    pub(crate) max_pages: usize,
    pub(crate) heap_start: usize,
    pub(crate) heap_size: usize,
    pub(crate) free_lists: [u32; MAX_ORDER + 1],
    /// Bit `order` is set while `free_lists[order]` holds at least one block.
    pub(crate) free_order_bitmap: u32,
    pub(crate) free_pages: usize,
    pub(crate) total_pages: usize,
}

impl BuddySection {
    const fn metadata_align() -> usize {
        let section_align = core::mem::align_of::<BuddySection>();
        let meta_align = core::mem::align_of::<PageMeta>();
        if section_align > meta_align {
            section_align
        } else {
            meta_align
        }
    }

    fn metadata_layout_for_pages(pages: usize) -> Option<(usize, usize)> {
        let meta_offset = align_up(
            core::mem::size_of::<BuddySection>(),
            core::mem::align_of::<PageMeta>(),
        );
        let page_meta_size = pages.checked_mul(core::mem::size_of::<PageMeta>())?;
        let meta_size = meta_offset.checked_add(page_meta_size)?;
        Some((meta_offset, meta_size))
    }

    fn available_heap_pages<const PAGE_SIZE: usize>(
        region_end: usize,
        section_start: usize,
        meta_size: usize,
        heap_align: usize,
    ) -> Option<usize> {
        let managed_heap_start = align_up(section_start.checked_add(meta_size)?, heap_align);
        if managed_heap_start > region_end {
            return Some(0);
        }
        Some((region_end - managed_heap_start) / PAGE_SIZE)
    }

    fn can_manage_pages<const PAGE_SIZE: usize>(
        region_end: usize,
        section_start: usize,
        pages: usize,
        heap_align: usize,
    ) -> bool {
        let Some((_, meta_size)) = Self::metadata_layout_for_pages(pages) else {
            return false;
        };
        let Some(available_pages) = Self::available_heap_pages::<PAGE_SIZE>(
            region_end,
            section_start,
            meta_size,
            heap_align,
        ) else {
            return false;
        };
        available_pages >= pages
    }

    pub(crate) fn compute_region_layout_with_heap_align<const PAGE_SIZE: usize>(
        region_start: usize,
        region_size: usize,
        heap_align: usize,
    ) -> Option<RegionLayout> {
        if region_size == 0 || !PAGE_SIZE.is_power_of_two() || !heap_align.is_power_of_two() {
            return None;
        }

        let region_end = region_start.checked_add(region_size)?;
        let section_start = align_up(region_start, Self::metadata_align());
        if section_start >= region_end {
            return None;
        }

        let heap_search_start = align_up(
            section_start.checked_add(core::mem::size_of::<BuddySection>())?,
            PAGE_SIZE,
        );
        let max_pages = if heap_search_start >= region_end {
            0
        } else {
            (region_end - heap_search_start) / PAGE_SIZE
        };

        let mut low = 0usize;
        let mut high = max_pages;
        while low < high {
            let mid = low + (high - low).div_ceil(2);
            if Self::can_manage_pages::<PAGE_SIZE>(region_end, section_start, mid, heap_align) {
                low = mid;
            } else {
                high = mid - 1;
            }
        }

        if low == 0 {
            return None;
        }

        let (meta_offset, meta_size) = Self::metadata_layout_for_pages(low)?;
        let meta_start = section_start.checked_add(meta_offset)?;
        let managed_heap_start = align_up(section_start.checked_add(meta_size)?, heap_align);
        let managed_heap_size = low.checked_mul(PAGE_SIZE)?;

        Some(RegionLayout {
            section_start,
            meta_start,
            managed_heap_start,
            managed_heap_size,
        })
    }

    fn compute_region_layout<const PAGE_SIZE: usize>(
        region_start: usize,
        region_size: usize,
    ) -> Option<RegionLayout> {
        Self::compute_region_layout_with_heap_align::<PAGE_SIZE>(
            region_start,
            region_size,
            PAGE_SIZE,
        )
    }

    unsafe fn init_at<const PAGE_SIZE: usize>(
        spec: &SectionInitSpec,
        physical_region_start: usize,
        physical_start: usize,
    ) -> AllocResult {
        unsafe {
            let section_ptr = spec.section_ptr;
            let (region_start, region_size) = (spec.region_start, spec.region_size);
            let (heap_start, heap_size) = (spec.heap_start, spec.heap_size);
            if !PAGE_SIZE.is_power_of_two() {
                return Err(AllocError::InvalidParam);
            }
            if !is_aligned(heap_start, PAGE_SIZE) || heap_size == 0 {
                return Err(AllocError::InvalidParam);
            }

            let total_pages = heap_size / PAGE_SIZE;
            let required = BuddyAllocator::<PAGE_SIZE>::required_meta_size(heap_size);
            if spec.meta_size < required {
                return Err(AllocError::InvalidParam);
            }

            let meta = spec.meta_ptr as *mut PageMeta;
            for i in 0..total_pages {
                meta.add(i).write(PageMeta::new());
            }

            section_ptr.write(BuddySection {
                next: ptr::null_mut(),
                prev: ptr::null_mut(),
                region_start,
                region_size,
                phys_region_start: physical_region_start,
                phys_start: physical_start,
                meta,
                max_pages: total_pages,
                heap_start,
                heap_size,
                free_lists: [PFN_NONE; MAX_ORDER + 1],
                free_order_bitmap: 0,
                free_pages: 0,
                total_pages,
            });

            let section = &mut *section_ptr;
            let mut pfn: usize = 0;
            while pfn < total_pages {
                let mut order = MAX_ORDER;
                loop {
                    let block_pages = 1usize << order;
                    if block_pages <= total_pages - pfn && (pfn & (block_pages - 1)) == 0 {
                        break;
                    }
                    if order == 0 {
                        break;
                    }
                    order -= 1;
                }
                let block_pages = 1usize << order;
                section.push_free(pfn, order);
                section.free_pages += block_pages;
                pfn += block_pages;
            }

            Ok(())
        }
    }

    #[inline]
    fn contains_heap_addr(&self, addr: usize) -> bool {
        // A registered section cannot wrap around the address space.
        addr.wrapping_sub(self.heap_start) < self.heap_size
    }

    /// Attach a free block to its order list and mark the bucket non-empty.
    ///
    /// # Safety
    /// `pfn` must index an initialized entry in this section, with both links
    /// clear and no free list pointing to it.
    unsafe fn push_free(&mut self, pfn: usize, order: usize) {
        // SAFETY: the caller supplies an initialized, unlinked entry.
        unsafe { self.link_free(pfn, order) };
        self.free_order_bitmap |= 1u32 << order;
    }

    /// Publish an unlinked block's metadata and link it in its order bucket.
    ///
    /// # Safety
    /// `pfn` must index an initialized, unlinked entry in this section with
    /// both links cleared. The caller must update the bitmap.
    #[inline]
    unsafe fn link_free(&mut self, pfn: usize, order: usize) {
        // SAFETY: the caller guarantees an initialized, unlinked entry; the
        // current head, if any, is a valid PFN in this section.
        unsafe {
            let entry = &mut *self.meta.add(pfn);
            entry.flags = PageFlags::Free;
            entry.order = order as u8;
            link_free_head(self.meta, &mut self.free_lists[order], pfn as u32);
        }
    }

    /// Detach a free block, returning whether its list became empty.
    /// The caller must restore the bitmap before exposing the section state.
    ///
    /// # Safety
    /// `pfn` must currently be linked in `free_lists[order]`.
    #[inline]
    unsafe fn unlink_free(&mut self, pfn: usize, order: usize) -> bool {
        // SAFETY: a PFN linked in this section names an initialized entry.
        let meta = unsafe { &*self.meta.add(pfn) };
        if meta.prev & meta.next == PFN_NONE {
            // A singleton already has both links cleared.
            self.free_lists[order] = PFN_NONE;
            true
        } else {
            // SAFETY: the caller guarantees `pfn` is linked at this order.
            unsafe { free_list_remove(self.meta, &mut self.free_lists, pfn as u32, order) };
            false
        }
    }

    /// Pop the known head, returning whether its list became empty.
    ///
    /// # Safety
    /// `pfn` must be the head of the nonempty list at `order`.
    #[inline]
    unsafe fn unlink_free_head(&mut self, pfn: usize, order: usize) -> bool {
        debug_assert_eq!(self.free_lists[order], pfn as u32);
        // SAFETY: the head and its next link are valid PFNs in this section
        // (or the next link is the list sentinel).
        unsafe {
            let head = &mut *self.meta.add(pfn);
            let next = head.next;
            self.free_lists[order] = next;
            if next == PFN_NONE {
                true
            } else {
                head.next = PFN_NONE;
                (*self.meta.add(next as usize)).prev = PFN_NONE;
                false
            }
        }
    }

    /// Non-empty order buckets that can hold a block of at least `order`.
    #[inline]
    fn free_buckets(&self, order: usize) -> u32 {
        self.free_order_bitmap & (!0u32 << order)
    }

    #[inline]
    fn summary(&self) -> ManagedSection {
        ManagedSection {
            start: self.heap_start,
            size: self.heap_size,
            free_pages: self.free_pages,
            total_pages: self.total_pages,
        }
    }
}

/// Page-metadata-based buddy allocator.
///
/// `PAGE_SIZE` must be a power of two (commonly 0x1000 = 4 KiB).
pub struct BuddyAllocator<const PAGE_SIZE: usize = 0x1000> {
    sections_head: *mut BuddySection,
    sections_tail: *mut BuddySection,
    section_count: usize,
}

// SAFETY: The allocator is designed to be wrapped in a SpinMutex.
// All section pointers point into caller-provided regions whose lifetime is managed externally.
unsafe impl<const PAGE_SIZE: usize> Send for BuddyAllocator<PAGE_SIZE> {}

impl<const PAGE_SIZE: usize> BuddyAllocator<PAGE_SIZE> {
    /// Calculate the metadata-region size (in bytes) required for `heap_size` bytes.
    pub const fn required_meta_size(heap_size: usize) -> usize {
        let pages = heap_size / PAGE_SIZE;
        pages * core::mem::size_of::<PageMeta>()
    }

    /// Create an uninitialised allocator. Call [`init`](Self::init) before use.
    pub const fn new() -> Self {
        Self {
            sections_head: ptr::null_mut(),
            sections_tail: ptr::null_mut(),
            section_count: 0,
        }
    }
}

impl<const PAGE_SIZE: usize> Default for BuddyAllocator<PAGE_SIZE> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const PAGE_SIZE: usize> BuddyAllocator<PAGE_SIZE> {
    pub(crate) fn reset(&mut self) {
        self.sections_head = ptr::null_mut();
        self.sections_tail = ptr::null_mut();
        self.section_count = 0;
    }

    /// Initialise the allocator over the first section.
    ///
    /// # Safety
    /// - `region` must be writable and remain valid for the lifetime of this allocator.
    /// - The whole region must be linearly mapped by
    ///   [`interface::virt_to_phys`]: registration caches one physical base and
    ///   derives every block address from it.
    /// - Bytes consumed by metadata become unavailable for allocation.
    pub unsafe fn init(&mut self, region: &mut [u8]) -> AllocResult {
        unsafe {
            self.reset();
            self.add_region(region)
        }
    }

    /// Add a new managed region after initialisation.
    ///
    /// # Safety
    /// - `region` must be writable and remain valid for the lifetime of this allocator.
    /// - The whole region must be linearly mapped by [`interface::virt_to_phys`].
    /// - The region must not overlap any existing managed region, virtually or
    ///   physically; overlapping spans are rejected with
    ///   [`AllocError::MemoryOverlap`].
    pub unsafe fn add_region(&mut self, region: &mut [u8]) -> AllocResult {
        unsafe {
            let region_start = region.as_mut_ptr() as usize;
            let region_size = region.len();
            let (region_start, region_size) =
                normalize_region(region_start, region_size, PAGE_SIZE)
                    .ok_or(AllocError::InvalidParam)?;
            let layout =
                BuddySection::compute_region_layout::<PAGE_SIZE>(region_start, region_size)
                    .ok_or(AllocError::InvalidParam)?;
            self.add_region_raw(SectionInitSpec {
                region_start,
                region_size,
                section_ptr: layout.section_start as *mut BuddySection,
                meta_ptr: layout.meta_start as *mut u8,
                meta_size: Self::required_meta_size(layout.managed_heap_size),
                heap_start: layout.managed_heap_start,
                heap_size: layout.managed_heap_size,
            })
        }
    }

    pub(crate) unsafe fn add_region_raw(&mut self, spec: SectionInitSpec) -> AllocResult {
        unsafe {
            let region_size = spec.region_size;
            let region_end = spec
                .region_start
                .checked_add(region_size)
                .ok_or(AllocError::InvalidParam)?;
            let heap_end = spec
                .heap_start
                .checked_add(spec.heap_size)
                .ok_or(AllocError::InvalidParam)?;
            if heap_end > region_end {
                return Err(AllocError::InvalidParam);
            }

            if !is_aligned(spec.heap_start, PAGE_SIZE)
                || spec.heap_size == 0
                || !spec.heap_size.is_multiple_of(PAGE_SIZE)
            {
                return Err(AllocError::InvalidParam);
            }
            // PFNs are `u32` and `PFN_NONE` is the list sentinel, so a section
            // may never contain `PFN_NONE` as a valid page frame.
            let total_pages = spec.heap_size / PAGE_SIZE;
            if total_pages > PFN_NONE as usize {
                return Err(AllocError::InvalidParam);
            }

            // Direct-map contract: the platform reports one physical address per
            // virtual address, and a section is one linearly mapped region. The
            // cached base plus the page offset is therefore the physical address
            // of every block. Checking both ends keeps a non-linear region from
            // silently producing wrong physical addresses; it is a consistency
            // check on the platform contract, not a proof that every page table
            // entry inside the region is contiguous.
            let physical_start = interface::virt_to_phys(spec.heap_start);
            let physical_last = interface::virt_to_phys(heap_end - 1);
            let physical_end = physical_last
                .checked_add(1)
                .ok_or(AllocError::InvalidParam)?;
            if !is_aligned(physical_start, PAGE_SIZE)
                || physical_end.checked_sub(physical_start) != Some(spec.heap_size)
            {
                return Err(AllocError::InvalidParam);
            }

            // The region is one linearly mapped span, so the physical base of
            // the region prefix follows from the heap base and their offset.
            // Metadata and padding therefore take part in overlap checks exactly
            // like the heap instead of being treated as virtual-only memory.
            let prefix_size = spec
                .heap_start
                .checked_sub(spec.region_start)
                .ok_or(AllocError::InvalidParam)?;
            let physical_region_start = physical_start
                .checked_sub(prefix_size)
                .ok_or(AllocError::InvalidParam)?;
            let physical_region_end = physical_region_start
                .checked_add(region_size)
                .ok_or(AllocError::InvalidParam)?;

            // One pass over the list does three things: reject virtual overlap,
            // reject physical overlap of the whole regions, and locate the
            // insertion point that keeps the list ordered by physical base. The
            // walk never stops early, so neither overlap check is weakened.
            let mut insert_before: *mut BuddySection = ptr::null_mut();
            let mut section = self.sections_head;
            while !section.is_null() {
                let existing = &*section;
                let existing_end = existing
                    .region_start
                    .checked_add(existing.region_size)
                    .ok_or(AllocError::InvalidParam)?;
                if spec.region_start < existing_end && existing.region_start < region_end {
                    return Err(AllocError::MemoryOverlap);
                }
                let existing_physical_end = existing
                    .phys_region_start
                    .checked_add(existing.region_size)
                    .ok_or(AllocError::InvalidParam)?;
                if physical_region_start < existing_physical_end
                    && existing.phys_region_start < physical_region_end
                {
                    return Err(AllocError::MemoryOverlap);
                }
                if insert_before.is_null() && existing.phys_start > physical_start {
                    insert_before = section;
                }
                section = existing.next;
            }

            // Metadata is written only after every pre-check passed, then the
            // section is linked into the physical-address order.
            BuddySection::init_at::<PAGE_SIZE>(&spec, physical_region_start, physical_start)?;
            self.link_section(spec.section_ptr, insert_before);

            log::debug!(
                "BuddyAllocator: add section region {:#x}+{:#x}, heap {:#x}..{:#x} (physical \
                 {:#x}), {} pages",
                spec.region_start,
                spec.region_size,
                spec.heap_start,
                heap_end,
                physical_start,
                spec.heap_size / PAGE_SIZE,
            );

            Ok(())
        }
    }

    /// Link a freshly initialised section into the physical-address order.
    ///
    /// `insert_before` is the first section whose physical base is higher than
    /// the new one, or null to append at the tail. The caller runs this only
    /// after the new region passed every pre-check, so a rejected region never
    /// reaches the list.
    ///
    /// # Safety
    /// `section` must point at initialised metadata that is not linked yet, and
    /// `insert_before` must be an element of this allocator's list (or null).
    unsafe fn link_section(
        &mut self,
        section: *mut BuddySection,
        insert_before: *mut BuddySection,
    ) {
        unsafe {
            if insert_before.is_null() {
                (*section).prev = self.sections_tail;
                (*section).next = ptr::null_mut();
                if self.sections_tail.is_null() {
                    self.sections_head = section;
                } else {
                    (*self.sections_tail).next = section;
                }
                self.sections_tail = section;
            } else {
                let previous = (*insert_before).prev;
                (*section).prev = previous;
                (*section).next = insert_before;
                (*insert_before).prev = section;
                if previous.is_null() {
                    self.sections_head = section;
                } else {
                    (*previous).next = section;
                }
            }
            self.section_count += 1;
        }
    }

    /// Number of managed sections.
    pub fn section_count(&self) -> usize {
        self.section_count
    }

    /// Read-only summary for a managed section by physical address order.
    ///
    /// Index `0` is the section with the lowest physical base address, which is
    /// not necessarily the first registered one.
    pub fn section(&self, index: usize) -> Option<ManagedSection> {
        let mut current = self.sections_head;
        let mut i = 0usize;
        while !current.is_null() {
            if i == index {
                return Some(unsafe { (&*current).summary() });
            }
            current = unsafe { (*current).next };
            i += 1;
        }
        None
    }

    /// Total number of pages managed across all sections.
    pub fn total_pages(&self) -> usize {
        let mut total = 0usize;
        let mut current = self.sections_head;
        while !current.is_null() {
            total += unsafe { (*current).total_pages };
            current = unsafe { (*current).next };
        }
        total
    }

    /// Total managed heap bytes across all sections.
    ///
    /// This counts only bytes in allocatable heaps, excluding region-prefix metadata.
    pub fn managed_bytes(&self) -> usize {
        let mut total = 0usize;
        let mut current = self.sections_head;
        while !current.is_null() {
            total += unsafe { (*current).heap_size };
            current = unsafe { (*current).next };
        }
        total
    }

    /// Number of currently free pages across all sections.
    pub fn free_pages(&self) -> usize {
        let mut total = 0usize;
        let mut current = self.sections_head;
        while !current.is_null() {
            total += unsafe { (*current).free_pages };
            current = unsafe { (*current).next };
        }
        total
    }

    /// Allocated backend bytes across all sections.
    ///
    /// This is computed as managed heap bytes minus currently free page bytes.
    /// It reflects page-level occupancy, so it includes slab pages, alignment
    /// amplification, and internal fragmentation.
    pub fn allocated_bytes(&self) -> usize {
        self.managed_bytes()
            .saturating_sub(self.free_pages().saturating_mul(PAGE_SIZE))
    }

    /// Allocate `count` contiguous pages, returning the virtual address.
    ///
    /// `count` is rounded up to the next power of two and `align` (when not
    /// zero) is the start alignment of the virtual address. This is the
    /// unconstrained baseline entry; constrained requests use
    /// [`alloc_block`](Self::alloc_block).
    pub fn alloc_pages(&mut self, count: usize, align: usize) -> AllocResult<usize> {
        if count == 0 {
            return Err(AllocError::InvalidParam);
        }
        let order = count
            .checked_next_power_of_two()
            .ok_or(AllocError::InvalidParam)?
            .trailing_zeros() as usize;
        let align = if align == 0 { PAGE_SIZE } else { align };
        let block = self.alloc_block(
            order,
            PageConstraints {
                physical_range: None,
                physical_alignment: PAGE_SIZE,
                physical_alignment_offset: 0,
                virtual_alignment: align,
                physical_boundary: None,
            },
            PlacementPreference::LowestPhysical,
        )?;
        Ok(block.virtual_start())
    }

    /// Allocate one block of `1 << order` contiguous pages under `req`.
    ///
    /// The section list is kept sorted by physical base, so sections are visited
    /// from the head for [`PlacementPreference::LowestPhysical`] and from the tail
    /// for [`PlacementPreference::HighestPhysical`]; the walk stops once it passes
    /// the requested range. The first section that holds a free block with a legal
    /// start serves the request, and inside it the smallest order that can satisfy
    /// the request is taken first. Within one free block the chosen start is the
    /// lowest or the highest legal page frame, so candidates are never limited to
    /// the block's first page.
    ///
    /// # Errors
    /// - [`AllocError::InvalidParam`] for an order above [`MAX_ORDER`], an
    ///   alignment that is not a power of two of at least one page, a physical
    ///   alignment remainder that is not a whole number of pages below its
    ///   alignment, an empty physical range, or a periodic boundary whose period
    ///   is not a power of two, whose offset is not below that period, or whose
    ///   transfer is longer than the period or the allocated block.
    /// - [`AllocError::NoMemory`] when no free block satisfies the request,
    ///   including requests whose range and alignments cannot overlap.
    #[inline]
    pub fn alloc_block(
        &mut self,
        order: usize,
        req: PageConstraints,
        preference: PlacementPreference,
    ) -> AllocResult<AllocatedBlock> {
        let plan = PagePlan::new::<PAGE_SIZE>(order, req)?;

        // The list is sorted by physical base, so a single walk in preference
        // order reaches every section; disjoint spans let it stop as soon as it
        // has passed the requested range.
        let mut cursor = match preference {
            PlacementPreference::LowestPhysical => self.sections_head,
            PlacementPreference::HighestPhysical => self.sections_tail,
        };
        while !cursor.is_null() {
            // SAFETY: `cursor` comes from this allocator's section list, which is
            // not modified during the walk.
            let section = unsafe { &mut *cursor };
            let next = match preference {
                PlacementPreference::LowestPhysical => section.next,
                PlacementPreference::HighestPhysical => section.prev,
            };

            let whole_section_in_range = if let Some(range) = plan.physical_range() {
                let start = section.phys_start;
                // Registration checks the physical end once for this span.
                let end = start + section.heap_size;
                if end <= range.start || start >= range.end {
                    let passed_range = match preference {
                        PlacementPreference::LowestPhysical => start >= range.end,
                        PlacementPreference::HighestPhysical => end <= range.start,
                    };
                    if passed_range {
                        break;
                    }
                    cursor = next;
                    continue;
                }
                range.start <= start && end <= range.end
            } else {
                true
            };

            let buckets = section.free_buckets(order);
            if buckets == 0 {
                cursor = next;
                continue;
            }
            let candidate = if whole_section_in_range
                && plan.fits_every_aligned_block(section.phys_start, section.heap_start)
            {
                let free_order = buckets.trailing_zeros() as usize;
                let head = section.free_lists[free_order];
                debug_assert_ne!(head, PFN_NONE);
                Some((free_order, head as usize, head as usize))
            } else {
                Self::search_section(section, &plan, buckets, preference)
            };
            if let Some((free_order, block_pfn, target_pfn)) = candidate {
                // SAFETY: `block_pfn` names the nonempty list's head or a
                // linked block found by the search. `target_pfn` is its first
                // sub-block or a valid aligned sub-block selected by the search.
                return Ok(unsafe {
                    Self::take_block(section, free_order, block_pfn, order, target_pfn)
                });
            }
            cursor = next;
        }

        Err(AllocError::NoMemory)
    }

    /// Keep the congruence solver and candidate walk out of the head fast path.
    #[inline(never)]
    fn search_section(
        section: &BuddySection,
        plan: &PagePlan,
        mut buckets: u32,
        preference: PlacementPreference,
    ) -> Option<(usize, usize, usize)> {
        let section_plan =
            SectionPlan::resolve::<PAGE_SIZE>(plan, section.phys_start, section.heap_start)?;
        while buckets != 0 {
            let free_order = buckets.trailing_zeros() as usize;
            buckets &= buckets - 1;
            if let Some((block_pfn, target_pfn)) =
                Self::search_block_list(section, plan, &section_plan, free_order, preference)
            {
                return Some((free_order, block_pfn, target_pfn));
            }
        }
        None
    }

    /// Remove a selected free block and return the unused sub-blocks.
    ///
    /// # Safety
    /// `block_pfn` must be linked in `free_lists[free_order]`. `target_pfn`
    /// must head a sub-block of `order <= free_order` inside that free block.
    #[inline]
    unsafe fn take_block(
        section: &mut BuddySection,
        free_order: usize,
        block_pfn: usize,
        order: usize,
        target_pfn: usize,
    ) -> AllocatedBlock {
        // SAFETY: the caller guarantees the free block is linked at this order.
        let emptied = if section.free_lists[free_order] as usize == block_pfn {
            unsafe { section.unlink_free_head(block_pfn, free_order) }
        } else {
            unsafe { section.unlink_free(block_pfn, free_order) }
        };
        if emptied {
            section.free_order_bitmap &= !(1u32 << free_order);
        }

        let allocated_pages = 1usize << order;
        let mut pages = allocated_pages;
        let mut ancestor = target_pfn;
        // Each split edits a different bucket, so walk up from the target
        // rather than recalculating its ancestor from scratch at every order.
        for split_order in order..free_order {
            let free_pfn = ancestor ^ pages;
            ancestor &= !pages;
            pages <<= 1;
            // SAFETY: the sibling is inside the unlinked block and has no
            // links: they are clear at initialization and after every unlink.
            unsafe { section.link_free(free_pfn, split_order) };
        }
        // Every order from `order` (inclusive) to `free_order` received a sibling.
        section.free_order_bitmap |= (pages - allocated_pages) as u32;

        // SAFETY: the target is inside the section, in the unlinked block;
        // its head is disjoint from the siblings returned above.
        unsafe {
            let head = &mut *section.meta.add(target_pfn);
            head.flags = PageFlags::Allocated;
            head.order = order as u8;
        }
        section.free_pages -= allocated_pages;

        AllocatedBlock::new(
            section.phys_start + target_pfn * PAGE_SIZE,
            section.heap_start + target_pfn * PAGE_SIZE,
            order,
        )
    }

    /// Find one free block of `search_order` that has a legal start for `plan`.
    fn search_block_list(
        section: &BuddySection,
        plan: &PagePlan,
        section_plan: &SectionPlan,
        search_order: usize,
        preference: PlacementPreference,
    ) -> Option<(usize, usize)> {
        let mut pfn_u32 = section.free_lists[search_order];
        while pfn_u32 != PFN_NONE {
            let block_pfn = pfn_u32 as usize;
            if let Some(target_pfn) = plan.candidate_in_block::<PAGE_SIZE>(
                section.phys_start,
                section.heap_start,
                section_plan,
                block_pfn,
                search_order,
                preference,
            ) {
                return Some((block_pfn, target_pfn));
            }
            // SAFETY: `block_pfn` is linked in this section's free list, so its
            // metadata entry belongs to this section.
            pfn_u32 = unsafe { (*section.meta.add(block_pfn)).next };
        }
        None
    }

    /// Release a block obtained from [`alloc_block`](Self::alloc_block).
    ///
    /// The order recorded in the block and in the page metadata is used; the
    /// block size is never re-derived from a page count.
    ///
    /// # Safety
    /// - `block` must have been returned by this allocator instance and must
    ///   not have been released already.
    /// - No mapping, reference, or other access may still reach the block.
    pub unsafe fn dealloc_block(&mut self, block: AllocatedBlock) {
        let addr = block.virtual_start();
        let Some(section) = self.find_section_by_addr_mut(addr) else {
            debug_assert!(
                false,
                "dealloc_block called with address outside all sections"
            );
            return;
        };
        debug_assert!(is_aligned(addr, PAGE_SIZE));

        let pfn = (addr - section.heap_start) / PAGE_SIZE;
        debug_assert!(pfn < section.max_pages);
        // SAFETY: `pfn` is inside this section's metadata array.
        let stored = unsafe { &*section.meta.add(pfn) };
        debug_assert!(
            stored.flags == PageFlags::Allocated || stored.flags == PageFlags::Slab,
            "dealloc_block called on non-allocated block"
        );
        debug_assert_eq!(
            stored.order as usize,
            block.order(),
            "dealloc_block order disagrees with page metadata"
        );
        Self::dealloc_in_section(section, pfn, block.order());
    }

    /// Free pages previously obtained via [`alloc_pages`](Self::alloc_pages).
    ///
    /// `addr` must be the exact address returned by alloc. The allocator frees
    /// the full block size recorded in page metadata, which may be larger than
    /// `count` if the original allocation was rounded up for buddy order or alignment.
    pub fn dealloc_pages(&mut self, addr: usize, count: usize) {
        let Some(section) = self.find_section_by_addr_mut(addr) else {
            debug_assert!(
                false,
                "dealloc_pages called with address outside all sections"
            );
            return;
        };

        debug_assert!(is_aligned(addr, PAGE_SIZE));
        debug_assert!(count > 0);

        let pfn = (addr - section.heap_start) / PAGE_SIZE;
        debug_assert!(pfn < section.max_pages);
        let stored = unsafe { &*section.meta.add(pfn) };
        debug_assert!(
            stored.flags == PageFlags::Allocated || stored.flags == PageFlags::Slab,
            "dealloc_pages called on non-allocated block"
        );

        let expected_order = count.next_power_of_two().trailing_zeros() as usize;
        let order = stored.order as usize;
        debug_assert!(
            expected_order <= order,
            "dealloc_pages count implies larger order than the allocated block"
        );
        Self::dealloc_in_section(section, pfn, order);
    }

    /// Mark the page at `addr` with the given flags (used by slab to tag pages).
    ///
    /// # Safety
    /// The caller must ensure `addr` is valid and properly allocated.
    pub unsafe fn set_page_flags(&mut self, addr: usize, flags: PageFlags) -> AllocResult {
        unsafe {
            let section = self
                .find_section_by_addr_mut(addr)
                .ok_or(AllocError::NotFound)?;
            let pfn = (addr - section.heap_start) / PAGE_SIZE;
            (*section.meta.add(pfn)).flags = flags;
            Ok(())
        }
    }

    /// Read the flags of the page containing `addr`.
    pub fn page_flags(&self, addr: usize) -> AllocResult<PageFlags> {
        let section = self
            .find_section_by_addr(addr)
            .ok_or(AllocError::NotFound)?;
        let pfn = (addr - section.heap_start) / PAGE_SIZE;
        Ok(unsafe { (*section.meta.add(pfn)).flags })
    }

    fn dealloc_in_section(section: &mut BuddySection, mut pfn: usize, mut order: usize) {
        let freed_pages = 1usize << order;
        let mut pages = freed_pages;
        let mut emptied_orders = 0;

        // Coalescing stops at the first empty bucket, regardless of its
        // neighbors. It cannot continue beyond the maximum order either.
        let merge_limit =
            (order + (section.free_order_bitmap >> order).trailing_ones() as usize).min(MAX_ORDER);
        while order < merge_limit {
            let buddy_pfn = pfn ^ pages;
            let emptied = if section.free_lists[order] as usize == buddy_pfn {
                // SAFETY: the buddy is the head of this nonempty list.
                unsafe { section.unlink_free_head(buddy_pfn, order) }
            } else {
                if buddy_pfn >= section.max_pages {
                    break;
                }
                // SAFETY: this PFN indexes the section's metadata array.
                let buddy = unsafe { &*section.meta.add(buddy_pfn) };
                if buddy.flags != PageFlags::Free || buddy.order as usize != order {
                    break;
                }
                // SAFETY: this buddy is free and linked at this order.
                unsafe { section.unlink_free(buddy_pfn, order) }
            };
            if emptied {
                emptied_orders |= pages as u32;
            }
            pfn &= !pages;
            pages <<= 1;
            order += 1;
        }

        // SAFETY: the merged head is the allocated head or a removed buddy;
        // both are unlinked with clear links.
        unsafe { section.link_free(pfn, order) };
        // Publish the final bitmap after all list edits under the same lock.
        section.free_order_bitmap = (section.free_order_bitmap & !emptied_orders) | pages as u32;
        section.free_pages += freed_pages;
    }

    fn find_section_by_addr(&self, addr: usize) -> Option<&BuddySection> {
        let mut section = self.sections_head;
        while !section.is_null() {
            let current = unsafe { &*section };
            if current.contains_heap_addr(addr) {
                return Some(current);
            }
            section = current.next;
        }
        None
    }

    fn find_section_by_addr_mut(&mut self, addr: usize) -> Option<&mut BuddySection> {
        let mut section = self.sections_head;
        while !section.is_null() {
            let current = unsafe { &mut *section };
            if current.contains_heap_addr(addr) {
                return Some(current);
            }
            section = current.next;
        }
        None
    }
}
