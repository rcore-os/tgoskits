//! Page requests and the move-only pages they produce.

use core::{mem::ManuallyDrop, num::NonZeroUsize};

use ax_memory_addr::{PhysAddr, PhysAddrRange, VirtAddr};

#[cfg(buddy_slab)]
use crate::buddy_slab::PagesStorage;
#[cfg(not(buddy_slab))]
use crate::stub_impl::PagesStorage;
use crate::{AllocError, AllocResult, GlobalAllocator, PAGE_SIZE, UsageKind};

/// Where the physical memory of a request may be placed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// The allocator chooses the placement. It first tries to serve the request
    /// from high physical memory and only then allocates anywhere; an explicit
    /// [`Placement::Within`] is never widened.
    Anywhere,
    /// Every block must lie inside this half-open physical address range.
    Within(PhysAddrRange),
}

/// How a request may be spread over physical blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageLayout {
    /// One physically contiguous block covering the whole request.
    Contiguous,
    /// Any number of physically contiguous blocks.
    Scatter,
}

/// One page allocation request.
///
/// Both alignments are byte alignments and must be powers of two of at least
/// one base page. Allocated pages start uninitialized.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageRequest {
    /// Number of base pages requested.
    pub count: NonZeroUsize,
    /// Placement constraint applied to every block.
    pub placement: Placement,
    /// Required byte alignment of every block's physical start address.
    pub physical_alignment: usize,
    /// Required byte alignment of every block's virtual start address.
    pub virtual_alignment: usize,
    /// Whether a single block must cover the request.
    pub layout: PageLayout,
    /// Usage the allocation is accounted against.
    pub usage: UsageKind,
}

impl PageRequest {
    /// A contiguous request for `count` base pages aligned to one base page.
    pub const fn contiguous(count: NonZeroUsize, usage: UsageKind) -> Self {
        Self {
            count,
            placement: Placement::Anywhere,
            physical_alignment: PAGE_SIZE,
            virtual_alignment: PAGE_SIZE,
            layout: PageLayout::Contiguous,
            usage,
        }
    }

    /// Rejects requests that the page allocator cannot represent exactly.
    ///
    /// The page count is converted with checked arithmetic, alignments must be
    /// powers of two of at least one base page, and an explicit placement range
    /// must be a non-empty page-aligned half-open interval. Nothing is rounded
    /// or truncated on behalf of the caller.
    pub(crate) fn validate(&self) -> AllocResult {
        self.count
            .get()
            .checked_mul(PAGE_SIZE)
            .ok_or(AllocError::InvalidParam)?;
        validate_alignment(self.physical_alignment)?;
        validate_alignment(self.virtual_alignment)?;
        if let Placement::Within(range) = self.placement {
            let start = range.start.as_usize();
            let end = range.end.as_usize();
            if start >= end || !start.is_multiple_of(PAGE_SIZE) || !end.is_multiple_of(PAGE_SIZE) {
                return Err(AllocError::InvalidParam);
            }
        }
        Ok(())
    }
}

fn validate_alignment(alignment: usize) -> AllocResult {
    if alignment < PAGE_SIZE || !alignment.is_power_of_two() {
        return Err(AllocError::InvalidParam);
    }
    Ok(())
}

/// A run of pages inside an [`OwnedPages`] allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageSegment {
    /// Physical address of the first page.
    pub physical_start: PhysAddr,
    /// Virtual address of the first page.
    pub virtual_start: VirtAddr,
    /// Number of requested pages in the run.
    pub page_count: NonZeroUsize,
}

/// Move-only owner of the pages allocated for a [`PageRequest`].
///
/// Dropping the owner releases every block back to the allocator that handed it
/// out; there is no other way to build one, so pages cannot be released twice
/// and cannot be invented from raw addresses. The contents are uninitialized:
/// the owner deliberately exposes neither slices nor references over the pages,
/// because neither the allocator nor a shared page can prove initialization.
/// [`OwnedPages::zero`] is the explicit initialization step for an owner that
/// is still exclusively accessing its pages.
#[must_use = "dropping the owner releases the pages"]
pub struct OwnedPages {
    allocator: &'static GlobalAllocator,
    usage: UsageKind,
    requested_pages: usize,
    storage: ManuallyDrop<PagesStorage>,
}

impl OwnedPages {
    #[cfg(buddy_slab)]
    pub(crate) fn new(
        allocator: &'static GlobalAllocator,
        usage: UsageKind,
        requested_pages: usize,
        storage: PagesStorage,
    ) -> Self {
        Self {
            allocator,
            usage,
            requested_pages,
            storage: ManuallyDrop::new(storage),
        }
    }

    /// Number of pages the request asked for.
    pub const fn requested_pages(&self) -> usize {
        self.requested_pages
    }

    /// Number of pages the allocator actually holds, including the rounding of
    /// the last block. This is the page count the allocation is accounted for.
    pub fn allocated_pages(&self) -> usize {
        self.storage.allocated_pages()
    }

    /// Usage this allocation is accounted against.
    pub const fn usage(&self) -> UsageKind {
        self.usage
    }

    /// Iterates the segments serving the request, in allocation order.
    ///
    /// Each segment is cut at the requested page count, so the rounded padding
    /// of the last block is never exposed.
    pub fn segments(&self) -> impl Iterator<Item = PageSegment> + '_ {
        self.storage.segments(self.requested_pages)
    }

    /// Returns the segment covering the whole request when the allocator served
    /// it from a single real block, and `None` when several blocks were used.
    pub fn contiguous_segment(&self) -> Option<PageSegment> {
        self.storage.contiguous_segment(self.requested_pages)
    }

    /// Writes zeros over the requested pages.
    ///
    /// The owner exclusively accesses its pages through `&mut self`, so this is
    /// the initialization step for a fresh allocation. Only the requested pages
    /// are written; the rounded padding of the last block keeps its contents.
    pub fn zero(&mut self) {
        self.storage.zero(self.requested_pages);
    }

    /// Converts a single-block allocation into a raw segment whose release
    /// obligation moves to the caller.
    ///
    /// This is the narrow hand-off for callers that must own bare addresses,
    /// such as page-table and other mature raw frameworks; ordinary owners
    /// release through `Drop`. The segment carries the requested page count,
    /// not the rounded block size. A layout spread over several blocks is
    /// returned unchanged instead of leaking its descriptors.
    pub fn into_raw_contiguous(self) -> Result<PageSegment, Self> {
        // Without a page backend no block can be owned, so there is nothing to
        // hand over and the allocation is returned unchanged.
        #[cfg(not(buddy_slab))]
        {
            Err(self)
        }

        #[cfg(buddy_slab)]
        {
            let mut this = self;
            // SAFETY: `storage` is taken exactly once. It is consumed here and
            // `this` is forgotten on success, or it is put back before `this`
            // is returned, so `Drop` never runs on a second take.
            let storage = unsafe { ManuallyDrop::take(&mut this.storage) };
            match storage.into_single_segment(this.requested_pages) {
                Ok(segment) => {
                    // The block and its release obligation now belong to the
                    // returned segment.
                    core::mem::forget(this);
                    Ok(segment)
                }
                Err(storage) => {
                    this.storage = ManuallyDrop::new(storage);
                    Err(this)
                }
            }
        }
    }
}

impl Drop for OwnedPages {
    fn drop(&mut self) {
        // A build without a page backend cannot own blocks to release.
        #[cfg(buddy_slab)]
        {
            // SAFETY: `storage` is taken exactly once, here or in
            // `into_raw_contiguous`, which forgets `self` after a successful
            // take, so it is never taken twice.
            let storage = unsafe { ManuallyDrop::take(&mut self.storage) };
            storage.release(self.allocator, self.usage);
        }
    }
}
