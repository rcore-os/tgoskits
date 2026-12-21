//! Page requests and the move-only pages they produce.

use core::{mem::ManuallyDrop, num::NonZeroUsize};

use ax_memory_addr::{PhysAddr, PhysAddrRange, VirtAddr};

#[cfg(not(buddy_slab))]
use crate::stub_impl::PagesStorage;
use crate::{AllocError, AllocResult, PAGE_SIZE, PhysicalBoundary, UsageKind};
#[cfg(buddy_slab)]
use crate::{GlobalAllocator, buddy_slab::PagesStorage};

/// Where the physical memory of a request may be placed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// The allocator chooses the placement. It first tries to serve the request
    /// from high physical memory and only then allocates anywhere; an explicit
    /// [`Placement::Within`] is never widened.
    Anywhere,
    /// Every block must lie inside this half-open physical byte range.
    ///
    /// The bounds need not be page aligned: a hardware window may start or end
    /// inside a page. The range reaches the backend unchanged, which only insets
    /// candidates into it and verifies that the whole allocated block lies
    /// inside; it is never widened.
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

/// Whether a failed placement may initiate global page reclaim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReclaimPolicy {
    /// Retry a complete allocation after bounded reclaim.
    OnFailure,
    /// Probe one candidate without evicting unrelated cached pages.
    Never,
}

/// One page allocation request.
///
/// Both alignments are byte alignments and must be powers of two of at least
/// one base page. The physical alignment may carry a remainder, which lets a
/// caller ask for a start inside the aligned grid; the virtual alignment always
/// has a zero remainder. Allocated pages start uninitialized.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageRequest {
    /// Number of base pages requested.
    pub count: NonZeroUsize,
    /// Placement constraint applied to every block.
    pub placement: Placement,
    /// Required byte alignment of every block's physical start address.
    pub physical_alignment: usize,
    /// Required remainder `physical_start % physical_alignment`.
    ///
    /// Zero asks for an aligned start. A non-zero value asks for a start on the
    /// same grid shifted by that many bytes, which is how a hardware window that
    /// begins inside an aligned span is described. It must be a multiple of the
    /// base page and smaller than `physical_alignment`: buddy blocks start on
    /// whole pages, so an in-page remainder is not representable and is
    /// rejected instead of being rounded.
    pub physical_alignment_offset: usize,
    /// Required byte alignment of every block's virtual start address.
    pub virtual_alignment: usize,
    /// Periodic start window of a contiguous block's physical start.
    ///
    /// `None` places no boundary. The boundary covers only the transfer that
    /// starts at the block, so it may be shorter than a page and shorter than
    /// the request, while the whole block still has to satisfy the placement and
    /// both alignments. Only [`PageLayout::Contiguous`] accepts one: a scatter
    /// request is filled from several independent blocks, and each of them has
    /// to be planned against its own transfer by its caller.
    pub physical_boundary: Option<PhysicalBoundary>,
    /// Whether a single block must cover the request.
    pub layout: PageLayout,
    /// Usage the allocation is accounted against.
    pub usage: UsageKind,
    /// Reclaim belongs to the entire search when a request has alternatives.
    pub reclaim: ReclaimPolicy,
}

impl PageRequest {
    /// A contiguous request for `count` base pages aligned to one base page.
    pub const fn contiguous(count: NonZeroUsize, usage: UsageKind) -> Self {
        Self {
            count,
            placement: Placement::Anywhere,
            physical_alignment: PAGE_SIZE,
            physical_alignment_offset: 0,
            virtual_alignment: PAGE_SIZE,
            physical_boundary: None,
            layout: PageLayout::Contiguous,
            usage,
            reclaim: ReclaimPolicy::OnFailure,
        }
    }

    /// A scatter request for `count` base pages with the default constraints.
    pub const fn scatter(count: NonZeroUsize, usage: UsageKind) -> Self {
        let mut request = Self::contiguous(count, usage);
        request.layout = PageLayout::Scatter;
        request
    }

    /// Restricts every allocated block to `range`.
    pub const fn within(mut self, range: PhysAddrRange) -> Self {
        self.placement = Placement::Within(range);
        self
    }

    /// Requires a zero-remainder physical alignment.
    pub const fn with_physical_alignment(mut self, alignment: usize) -> Self {
        self.physical_alignment = alignment;
        self.physical_alignment_offset = 0;
        self
    }

    /// Requires a physical alignment and its exact byte remainder.
    pub const fn with_physical_alignment_offset(mut self, alignment: usize, offset: usize) -> Self {
        self.physical_alignment = alignment;
        self.physical_alignment_offset = offset;
        self
    }

    /// Requires the virtual start of every block to use `alignment`.
    pub const fn with_virtual_alignment(mut self, alignment: usize) -> Self {
        self.virtual_alignment = alignment;
        self
    }

    /// Requires each contiguous transfer to start in `boundary`.
    pub const fn with_physical_boundary(mut self, boundary: PhysicalBoundary) -> Self {
        self.physical_boundary = Some(boundary);
        self
    }

    /// Selects whether a failed placement may reclaim unrelated pages.
    pub const fn with_reclaim(mut self, reclaim: ReclaimPolicy) -> Self {
        self.reclaim = reclaim;
        self
    }

    /// Changes only the accounting category, preserving all placement constraints.
    pub const fn with_usage(mut self, usage: UsageKind) -> Self {
        self.usage = usage;
        self
    }

    /// Rejects requests that the page allocator cannot represent exactly.
    ///
    /// The page count is converted with checked arithmetic, alignments must be
    /// powers of two of at least one base page, and an explicit placement range
    /// must be non-empty. Its byte bounds are passed on unchanged, aligning no
    /// page and rounding no bound on behalf of the caller: the backend decides
    /// which candidates fit and verifies the whole block inside the range.
    ///
    /// A physical alignment remainder must be a base-page multiple smaller than
    /// its alignment; every other remainder is unrepresentable and rejected.
    ///
    /// A periodic boundary must name a power-of-two period with its offset
    /// inside it, and it may not describe more bytes than the request asks for.
    /// It is refused for a [`PageLayout::Scatter`] request, which is spread over
    /// blocks that are planned one by one.
    #[inline]
    pub(crate) fn validate(&self) -> AllocResult {
        self.count
            .get()
            .checked_mul(PAGE_SIZE)
            .ok_or(AllocError::InvalidParam)?;
        if self.physical_alignment != PAGE_SIZE
            || self.virtual_alignment != PAGE_SIZE
            || self.physical_alignment_offset != 0
        {
            validate_alignment(self.physical_alignment)?;
            validate_alignment(self.virtual_alignment)?;
            validate_physical_alignment_offset(
                self.physical_alignment_offset,
                self.physical_alignment,
            )?;
        }
        if let Placement::Within(range) = self.placement {
            // Only emptiness is checkable here. A hardware window may begin or
            // end inside a page, so the byte bounds stay as requested and the
            // backend both insets candidates and verifies the whole block.
            if range.start >= range.end {
                return Err(AllocError::InvalidParam);
            }
        }
        if let Some(boundary) = self.physical_boundary.as_ref() {
            // A scatter request spans several blocks, and each block's own
            // transfer decides its window, so one boundary cannot describe the
            // request.
            if matches!(self.layout, PageLayout::Scatter) {
                return Err(AllocError::InvalidParam);
            }
            // The page count was just checked against this multiplication, and
            // the transfer may not describe more bytes than the request owns.
            if !boundary.is_valid_for(self.count.get() * PAGE_SIZE) {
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

/// Rejects a physical alignment remainder that the page-level backend cannot
/// represent.
///
/// Blocks are handed out on whole pages, so the remainder has to be a multiple
/// of the base page, and it is only meaningful below the alignment it is taken
/// modulo. A value at or above the alignment would silently describe a
/// different grid, so it is a parameter error rather than a constraint.
fn validate_physical_alignment_offset(offset: usize, alignment: usize) -> AllocResult {
    if offset >= alignment || !offset.is_multiple_of(PAGE_SIZE) {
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
/// is still exclusively accessing its pages. Publishing a [`PageSegment`] to a
/// device, a page table or a user mapping moves the pages out of that exclusive
/// control: zero first, and stop initializing once another agent can write.
#[must_use = "dropping the owner releases the pages"]
pub struct OwnedPages {
    #[cfg(buddy_slab)]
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
    /// of the last block is never exposed. Handing these addresses to another
    /// writing agent ends this owner's exclusive access, so
    /// [`OwnedPages::zero`] belongs before that hand-off.
    pub fn segments(&self) -> impl Iterator<Item = PageSegment> + '_ {
        self.storage.segments(self.requested_pages)
    }

    /// Returns the segment covering the whole request when the allocator served
    /// it from a single real block, and `None` when several blocks were used.
    pub fn contiguous_segment(&self) -> Option<PageSegment> {
        self.storage.contiguous_segment(self.requested_pages)
    }

    /// Returns the requested extent if all owned blocks form one linear view.
    ///
    /// Unlike [`Self::contiguous_segment`], this does not imply that the extent
    /// can be released as one block. The original owner retains every block.
    pub fn linear_extent(&self) -> Option<PageSegment> {
        let first = self.segments().min_by_key(|part| part.physical_start)?;
        let start = first.physical_start.as_usize();
        let base = first.virtual_start.as_usize();
        let size = self.requested_pages.checked_mul(PAGE_SIZE)?;
        start.checked_add(size)?;
        base.checked_add(size)?;
        let mut covered = 0usize;
        // The allocator owns disjoint blocks. Equal offsets in both views,
        // containment and the total length therefore prove there are no holes,
        // independent of the order in which the blocks were acquired.
        for part in self.segments() {
            let offset = part.physical_start.as_usize().checked_sub(start)?;
            let len = part.page_count.get().checked_mul(PAGE_SIZE)?;
            if offset.checked_add(len)? > size || part.virtual_start.as_usize() != base + offset {
                return None;
            }
            covered = covered.checked_add(len)?;
        }
        if covered != size {
            return None;
        }
        Some(PageSegment {
            page_count: NonZeroUsize::new(self.requested_pages)?,
            ..first
        })
    }

    /// Writes zeros over the requested pages.
    ///
    /// This is the initialization step for a fresh allocation. `&mut self` makes
    /// the write exclusive in Rust terms and the owner hands out no slice or
    /// reference, so zeroing cannot invalidate a borrow on its own.
    ///
    /// It is only sound while this owner is the sole writer. Once the pages are
    /// published to another writer — a device, a page table, a user mapping or
    /// another CPU — the allocator cannot notice the sharing, and a later call
    /// would race that writer; zero before publication instead of after. Only
    /// the requested pages are written, and the rounded padding of the last
    /// block keeps its contents.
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
    #[inline]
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

#[cfg(test)]
mod tests {
    use super::*;

    const OFFSET_ALIGN: usize = 4 * PAGE_SIZE;

    fn request_with_offset(offset: usize) -> PageRequest {
        PageRequest::contiguous(NonZeroUsize::MIN, UsageKind::Global)
            .with_physical_alignment_offset(OFFSET_ALIGN, offset)
    }

    #[test]
    fn unrepresentable_physical_remainder_is_rejected() {
        // A whole number of pages below the alignment names a reachable shifted
        // grid; an in-page or at-the-alignment remainder cannot be a whole-page
        // block start and must be refused instead of rounded.
        assert_eq!(request_with_offset(0).validate(), Ok(()));
        assert_eq!(request_with_offset(PAGE_SIZE).validate(), Ok(()));
        assert_eq!(
            request_with_offset(PAGE_SIZE / 2).validate(),
            Err(AllocError::InvalidParam)
        );
        assert_eq!(
            request_with_offset(OFFSET_ALIGN).validate(),
            Err(AllocError::InvalidParam)
        );
    }

    #[test]
    fn periodic_boundary_must_fit_one_contiguous_request() {
        // A two-page transfer inside a four-page period, translated one page up:
        // exactly the requested two pages, so the request is representable.
        let boundary = PhysicalBoundary {
            period: NonZeroUsize::new(4 * PAGE_SIZE).expect("the period is not zero"),
            offset: PAGE_SIZE,
            length: NonZeroUsize::new(2 * PAGE_SIZE).expect("the transfer is not zero"),
        };
        let mut request = PageRequest::contiguous(
            NonZeroUsize::new(2).expect("a two-page request"),
            UsageKind::Dma,
        )
        .with_physical_boundary(boundary);
        assert_eq!(request.validate(), Ok(()));

        // A scatter request is filled from several independent blocks, and each
        // block's own transfer decides its window, so one boundary cannot
        // describe the request.
        request.layout = PageLayout::Scatter;
        assert_eq!(request.validate(), Err(AllocError::InvalidParam));

        // The transfer may not describe more bytes than the request owns, even
        // though those bytes would still fit the period.
        request.layout = PageLayout::Contiguous;
        request.count = NonZeroUsize::MIN;
        assert_eq!(request.validate(), Err(AllocError::InvalidParam));

        // A period that is not a power of two has no exact mask, and an offset of
        // one whole period only names the same window again.
        request.count = NonZeroUsize::new(2).expect("a two-page request");
        request.physical_boundary = Some(PhysicalBoundary {
            period: NonZeroUsize::new(3 * PAGE_SIZE).expect("the period is not zero"),
            ..boundary
        });
        assert_eq!(request.validate(), Err(AllocError::InvalidParam));
        request.physical_boundary = Some(PhysicalBoundary {
            offset: 4 * PAGE_SIZE,
            ..boundary
        });
        assert_eq!(request.validate(), Err(AllocError::InvalidParam));
    }
}
