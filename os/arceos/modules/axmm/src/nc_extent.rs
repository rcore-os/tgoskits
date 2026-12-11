//! Extent of non-cacheable pages leased in contiguous runs, one bit per page.
//!
//! An already converted non-cacheable leaf cannot be converted again for one more
//! device, so a device that needs only part of it leases a run from the extent. The
//! extent owns the single [`NonCacheablePages`] of that run and keeps the occupancy
//! next to it — one bit per base page plus a leased-page count in writable-back
//! memory. It allocates nothing, takes no lock and needs no maintenance, and serves
//! `1..=`[`MAX_EXTENT_PAGES`] base pages of one contiguous run with base-page
//! granularity; a wider buffer needs its own conversion. It also serves only one usage:
//! its pages stay accounted against the request that produced them, so a run of another
//! usage needs an extent of its own instead of being reported as the wrong kind of memory.
//!
//! A lease reserves addresses only: the device constraints arrive as a
//! [`PageRequest`] and no user mapping, device address or registration record is
//! created here. An [`ExtentClaim`] is the only proof of a lease — neither `Copy` nor
//! `Clone`, released only through [`NonCacheableExtent::release_claim`] once every
//! CPU and device access stopped, and never by raw address. A leaked token keeps its
//! pages occupied, so [`NonCacheableExtent::take_idle_pages`] hands the owner back
//! only when nothing is leased, which is why extents need no generation tag.

use core::num::NonZeroUsize;

use ax_alloc::{PageLayout, PageRequest, PageSegment, Placement, UsageKind};
use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, VirtAddr};

use crate::{MmError, MmResult, NonCacheablePages};

/// Largest number of base pages a single extent serves, and the bitmap width.
pub(crate) const MAX_EXTENT_PAGES: usize = 512;

/// Number of bits in one bitmap word.
const WORD_BITS: usize = u64::BITS as usize;

/// Number of `u64` words covering [`MAX_EXTENT_PAGES`] bits.
const BITMAP_WORDS: usize = MAX_EXTENT_PAGES / WORD_BITS;

/// One run of base pages leased from a [`NonCacheableExtent`].
///
/// The claim is the only proof that its pages are leased, it keeps no reference to
/// the extent, and [`Self::segment`] answers from the recorded addresses alone — which
/// prove nothing on their own.
#[must_use = "an unreleased claim keeps its pages occupied; return it to its extent"]
#[derive(Debug)]
pub(crate) struct ExtentClaim {
    /// Physical start of the whole extent, which is the extent's identity.
    owner_start: PhysAddr,
    /// Physical start of the leased run.
    physical_start: PhysAddr,
    /// Virtual start of the leased run.
    virtual_start: VirtAddr,
    /// Number of base pages in the leased run.
    page_count: NonZeroUsize,
}

impl ExtentClaim {
    /// Addresses of the leased run for a device or the kernel, with no release
    /// obligation of their own.
    pub(crate) const fn segment(&self) -> PageSegment {
        PageSegment {
            physical_start: self.physical_start,
            virtual_start: self.virtual_start,
            page_count: self.page_count,
        }
    }
}

/// Occupancy of one extent's base pages.
///
/// It stands apart from the owner so its rules can be exercised on a synthetic run.
/// `claimed_pages` is the only input of the idle decision, so a leaked claim keeps the
/// extent busy without a second counter.
struct ExtentState {
    /// Physical start of the first page.
    physical_start: PhysAddr,
    /// Virtual start of the first page.
    virtual_start: VirtAddr,
    /// Number of base pages from the first one on; bits above it stay unused.
    page_count: usize,
    /// Usage the owner's pages are accounted against; one extent serves one usage.
    usage: UsageKind,
    /// One bit per base page, set while that page is leased.
    claimed: [u64; BITMAP_WORDS],
    /// Number of leased pages.
    claimed_pages: usize,
}

impl ExtentState {
    /// Describes one contiguous, page-aligned run of one usage, or `None` when it is
    /// wider than the bitmap, unaligned, or ends past the top of the address space.
    fn new(segment: PageSegment, usage: UsageKind) -> Option<Self> {
        let page_count = segment.page_count.get();
        let physical_start = segment.physical_start.as_usize();
        let virtual_start = segment.virtual_start.as_usize();
        // The count is at most 512, so the span itself cannot overflow: only a base
        // near the top of the address space can make the last page wrap.
        let span = page_count * PAGE_SIZE_4K;
        let wrap =
            physical_start.checked_add(span).is_none() || virtual_start.checked_add(span).is_none();
        if page_count > MAX_EXTENT_PAGES
            || !physical_start.is_multiple_of(PAGE_SIZE_4K)
            || !virtual_start.is_multiple_of(PAGE_SIZE_4K)
            || wrap
        {
            return None;
        }
        Some(Self {
            physical_start: segment.physical_start,
            virtual_start: segment.virtual_start,
            page_count,
            usage,
            claimed: [0; BITMAP_WORDS],
            claimed_pages: 0,
        })
    }

    /// Leases a contiguous run for one DMA request.
    ///
    /// `Ok(None)` means a well-formed request finds no free run; a request the extent
    /// cannot represent is an error, see [`extent_pages`]. The search keeps the length
    /// of the free run ending at the current page, so every start is judged once in
    /// one bounded pass, and the run is committed only after it satisfied everything.
    fn try_claim(&mut self, request: &PageRequest) -> MmResult<Option<ExtentClaim>> {
        let pages = extent_pages(request)?;
        // One extent serves the usage its pages are accounted against: leasing them
        // to a request of another usage would misreport what that memory is spent on.
        if request.usage != self.usage {
            return Ok(None);
        }
        if self.page_count - self.claimed_pages < pages {
            return Ok(None);
        }
        let Some(start) = self.first_legal_start(request, pages) else {
            return Ok(None);
        };

        let offset = start * PAGE_SIZE_4K;
        for index in start..start + pages {
            self.set_claimed(index);
        }
        self.claimed_pages += pages;
        Ok(Some(ExtentClaim {
            owner_start: self.physical_start,
            physical_start: PhysAddr::from_usize(self.physical_start.as_usize() + offset),
            virtual_start: VirtAddr::from_usize(self.virtual_start.as_usize() + offset),
            // Exactly the requested count, never a rounded block.
            page_count: request.count,
        }))
    }

    /// Frees the pages of a claim of this extent.
    ///
    /// The token has to name an occupied run of this extent — owner start, page-aligned
    /// offset, matching virtual start and every page still leased — so anything else is
    /// refused and leaves the occupancy untouched.
    fn release(&mut self, claim: &ExtentClaim) -> MmResult<()> {
        if !self.owns(claim) {
            return Err(MmError::InvalidInput("claim of another extent"));
        }
        // A token is only built by `try_claim`, so its run starts a whole number of
        // pages past this extent's first page and the subtraction cannot underflow. The
        // end is checked rather than assumed, so a token that is no longer this extent's
        // run is refused before the bitmap is indexed.
        let offset = claim.physical_start.as_usize() - self.physical_start.as_usize();
        let start = offset / PAGE_SIZE_4K;
        let pages = claim.page_count.get();
        let end = start + pages;
        if end > self.page_count
            || claim.virtual_start.as_usize() != self.virtual_start.as_usize() + offset
        {
            return Err(MmError::InvalidInput("claim does not match the run"));
        }
        if !(start..end).all(|index| self.is_claimed(index)) {
            return Err(MmError::BadState("claim no longer occupied"));
        }

        for index in start..end {
            self.clear_claimed(index);
        }
        self.claimed_pages -= pages;
        Ok(())
    }

    /// Whether no page is leased.
    fn is_idle(&self) -> bool {
        self.claimed_pages == 0
    }

    /// Whether `claim` was issued by this extent, judged by the token's own record and
    /// never by an address of the caller's choosing.
    fn owns(&self, claim: &ExtentClaim) -> bool {
        claim.owner_start == self.physical_start
    }

    /// First start of a free run of `pages` pages that satisfies `request`.
    fn first_legal_start(&self, request: &PageRequest, pages: usize) -> Option<usize> {
        let mut run = 0;
        for index in 0..self.page_count {
            if self.is_claimed(index) {
                run = 0;
                continue;
            }
            run += 1;
            if run >= pages {
                let start = index + 1 - pages;
                if self.start_satisfies(request, start, pages) {
                    return Some(start);
                }
            }
        }
        None
    }

    /// Whether a run of `pages` pages starting at page `start` may be leased.
    ///
    /// The whole run must lie in the requested half-open physical window, the physical
    /// start must carry that window's remainder modulo its alignment, and the virtual
    /// start keeps its own zero remainder on an independent grid. The periodic boundary
    /// only judges the transfer starting at the run, so an accepted run is leased in
    /// full even when it continues past a period.
    fn start_satisfies(&self, request: &PageRequest, start: usize, pages: usize) -> bool {
        let offset = start * PAGE_SIZE_4K;
        let physical_start = self.physical_start.as_usize() + offset;
        if physical_start % request.physical_alignment != request.physical_alignment_offset {
            return false;
        }
        if !(self.virtual_start.as_usize() + offset).is_multiple_of(request.virtual_alignment) {
            return false;
        }
        if let Placement::Within(range) = request.placement {
            // The extent span was bounded when it was described and a run never leaves
            // it, so this end is representable; the window bounds the whole N-page
            // sub-allocation, not just its first page.
            let end = physical_start + pages * PAGE_SIZE_4K;
            if physical_start < range.start.as_usize() || end > range.end.as_usize() {
                return false;
            }
        }
        request
            .physical_boundary
            .as_ref()
            .is_none_or(|boundary| boundary.contains_start(physical_start))
    }

    /// Whether one page is leased.
    fn is_claimed(&self, index: usize) -> bool {
        self.claimed[index / WORD_BITS] & (1u64 << (index % WORD_BITS)) != 0
    }

    /// Marks one page as leased.
    fn set_claimed(&mut self, index: usize) {
        debug_assert!(index < self.page_count);
        self.claimed[index / WORD_BITS] |= 1u64 << (index % WORD_BITS);
    }

    /// Marks one page as free again.
    fn clear_claimed(&mut self, index: usize) {
        debug_assert!(index < self.page_count);
        self.claimed[index / WORD_BITS] &= !(1u64 << (index % WORD_BITS));
    }
}

/// A non-cacheable run leased to one contiguous DMA request at a time.
///
/// The extent owns its [`NonCacheablePages`] until [`Self::take_idle_pages`] hands it
/// back and keeps the occupancy next to it, so the bookkeeping lives in ordinary
/// writable-back memory and never in the non-cacheable pages. It neither allocates,
/// locks nor maintains anything.
pub(crate) struct NonCacheableExtent {
    /// Owner of the run, or `None` once it was taken back.
    pages: Option<NonCacheablePages>,
    state: ExtentState,
}

impl NonCacheableExtent {
    /// Takes ownership of `pages` as one extent.
    ///
    /// A refusal returns the owner untouched, so a caller that expected one extent
    /// keeps its real owner: the extent never splits, merges or releases it. The
    /// extent keeps the usage the pages are accounted against and never leases them
    /// to another usage.
    pub(crate) fn new(pages: NonCacheablePages) -> Result<Self, NonCacheablePages> {
        let Some(state) = ExtentState::new(pages.segment(), pages.usage()) else {
            return Err(pages);
        };
        Ok(Self {
            pages: Some(pages),
            state,
        })
    }

    /// Leases a contiguous run of the extent's own usage.
    ///
    /// An extent whose owner was taken back holds nothing to lease and refuses with
    /// [`MmError::BadState`] without touching its state.
    pub(crate) fn try_claim(&mut self, request: &PageRequest) -> MmResult<Option<ExtentClaim>> {
        if self.pages.is_none() {
            return Err(MmError::BadState("extent holds no pages"));
        }
        self.state.try_claim(request)
    }

    /// Returns a leased run once nothing reaches it any more.
    ///
    /// The token is consumed, so one lease is never released twice, and it has to be the
    /// token this extent issued; anything else is refused and frees nothing.
    ///
    /// # Safety
    ///
    /// Every CPU and device access and every mapping of the leased run has to be stopped
    /// before this is called. The extent cannot observe either: a free page may be leased
    /// to another device while a stale access still writes it, and only the caller and
    /// its device registration know when the run was unmapped and the device quiesced.
    pub(crate) unsafe fn release_claim(&mut self, claim: ExtentClaim) -> MmResult<()> {
        self.state.release(&claim)
    }

    /// Hands the owner back when nothing is leased, or `None` when the extent is still
    /// busy or its owner was already taken.
    ///
    /// An active claim and a claim that was dropped instead of released look the same
    /// here and both refuse, because a leaked token would otherwise get pages it may
    /// still access. The owner is not released here — the pool removes the retired entry
    /// under the same lock and calls the explicit release after the lock is gone, and a
    /// taken extent is never published again.
    pub(crate) fn take_idle_pages(&mut self) -> Option<NonCacheablePages> {
        if !self.state.is_idle() {
            return None;
        }
        self.pages.take()
    }

    /// Whether `claim` names a run of this extent that still has its pages, which is how
    /// a pool holding the lock finds the extent a token belongs to.
    pub(crate) fn owns(&self, claim: &ExtentClaim) -> bool {
        self.pages.is_some() && self.state.owns(claim)
    }
}

/// Checks the fields every request of this module has to satisfy, returning its pages.
///
/// Only a contiguous request is answered. The page allocator checks the same fields but
/// its check is private to it and this path never reaches that allocator, so every field
/// is validated here too — with nothing rounded or reduced modulo anything. The usage is
/// not part of a shape: it is accounted against the owner, never matched here.
pub(crate) fn validate_request(request: &PageRequest) -> MmResult<usize> {
    if !matches!(request.layout, PageLayout::Contiguous) {
        return Err(MmError::InvalidInput("request is not contiguous"));
    }
    let pages = request.count.get();
    // A caller outside the bitmap may still ask for more pages than a byte length can
    // express, and the boundary below is judged against that length.
    let run_bytes = pages
        .checked_mul(PAGE_SIZE_4K)
        .ok_or(MmError::InvalidInput("request size overflows"))?;
    validate_alignment(request.physical_alignment)?;
    validate_alignment(request.virtual_alignment)?;
    validate_remainder(request)?;
    if let Placement::Within(range) = request.placement
        && range.start >= range.end
    {
        return Err(MmError::InvalidInput("request placement window"));
    }
    if let Some(boundary) = request.physical_boundary.as_ref()
        && !boundary.is_valid_for(run_bytes)
    {
        return Err(MmError::InvalidInput("request boundary"));
    }
    Ok(pages)
}

/// Checks a request against the shape one extent can serve, returning its pages.
fn extent_pages(request: &PageRequest) -> MmResult<usize> {
    let pages = validate_request(request)?;
    if pages > MAX_EXTENT_PAGES {
        return Err(MmError::InvalidInput("request exceeds one extent"));
    }
    Ok(pages)
}

/// Whether one extent of exactly `segment`'s shape, accounted against `request`'s
/// usage, could lease `request` while it is still empty.
///
/// This judges shapes only: it proves nothing about the pages, and its purpose is to
/// rule out a conversion whose result could never carry the run. A request the shape
/// cannot even express answers `false` as well, so a caller can treat it like "no free
/// run" instead of propagating an error.
pub(crate) fn shape_admits(segment: PageSegment, request: &PageRequest) -> bool {
    ExtentState::new(segment, request.usage)
        .is_some_and(|mut state| matches!(state.try_claim(request), Ok(Some(_))))
}

/// Checks one start alignment: a power of two of at least one base page.
fn validate_alignment(alignment: usize) -> MmResult<()> {
    if alignment < PAGE_SIZE_4K || !alignment.is_power_of_two() {
        return Err(MmError::InvalidInput("request alignment"));
    }
    Ok(())
}

/// Checks the physical start remainder: one inside a page cannot be represented and one
/// at or above its alignment names another grid, so both are refused rather than rounded
/// or reduced.
fn validate_remainder(request: &PageRequest) -> MmResult<()> {
    let offset = request.physical_alignment_offset;
    if offset >= request.physical_alignment || !offset.is_multiple_of(PAGE_SIZE_4K) {
        return Err(MmError::InvalidInput("request alignment remainder"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use ax_alloc::PhysicalBoundary;
    use ax_memory_addr::PhysAddrRange;

    use super::*;

    /// Virtual base of the synthetic runs, aligned to two base pages.
    const VIRT: usize = 0x8000_0000;

    fn nz(value: usize) -> NonZeroUsize {
        NonZeroUsize::new(value).expect("a test value covers at least one page")
    }

    fn segment(physical_start: usize, virtual_start: usize, page_count: usize) -> PageSegment {
        PageSegment {
            physical_start: PhysAddr::from_usize(physical_start),
            virtual_start: VirtAddr::from_usize(virtual_start),
            page_count: nz(page_count),
        }
    }

    fn state(physical_start: usize, virtual_start: usize, page_count: usize) -> ExtentState {
        ExtentState::new(
            segment(physical_start, virtual_start, page_count),
            UsageKind::Dma,
        )
        .expect("the synthetic run fits one extent")
    }

    fn page_request(page_count: usize) -> PageRequest {
        PageRequest::contiguous(nz(page_count), UsageKind::Dma)
    }

    fn attempt(extent: &mut ExtentState, request: &PageRequest) -> Option<ExtentClaim> {
        extent
            .try_claim(request)
            .expect("the request is well formed")
    }

    /// Whether a well-formed request finds no place in `extent`.
    fn unplaceable(extent: &mut ExtentState, request: &PageRequest) -> bool {
        attempt(extent, request).is_none()
    }

    /// Whether the extent rejects a request it cannot represent.
    fn refused(extent: &mut ExtentState, request: &PageRequest) -> bool {
        matches!(extent.try_claim(request), Err(MmError::InvalidInput(_)))
    }

    fn claim(extent: &mut ExtentState, page_count: usize) -> ExtentClaim {
        attempt(extent, &page_request(page_count)).expect("the extent serves the run")
    }

    fn free(extent: &mut ExtentState, claim: &ExtentClaim) {
        extent.release(claim).expect("a live claim of this extent");
    }

    #[test]
    fn claim_follows_the_window_remainder_and_virtual_grid() {
        let mut extent = state(0x10_0000, VIRT, 8);
        let mut request = page_request(2);
        request.placement = Placement::Within(PhysAddrRange::new(
            PhysAddr::from_usize(0x10_2000),
            PhysAddr::from_usize(0x10_6000),
        ));
        request.physical_alignment = 0x2000;
        request.physical_alignment_offset = 0x1000;
        let run = attempt(&mut extent, &request)
            .expect("the window holds one legal run")
            .segment();
        assert_eq!(run.physical_start.as_usize(), 0x10_3000);
        assert_eq!(run.virtual_start.as_usize(), VIRT + 0x3000);
        assert_eq!(run.page_count, nz(2), "the run is not rounded up");

        // The same physical remainder lands on an odd page, whose virtual start a
        // 0x2000 alignment refuses: the virtual grid is judged on its own.
        let mut request = page_request(1);
        request.physical_alignment = 0x2000;
        request.physical_alignment_offset = 0x1000;
        request.virtual_alignment = 0x2000;
        assert!(unplaceable(&mut extent, &request));
    }

    #[test]
    fn a_claim_leases_exactly_the_requested_pages() {
        let mut extent = state(0x10_0000, VIRT, 4);
        assert_eq!(claim(&mut extent, 2).segment().page_count, nz(2));
        let second = claim(&mut extent, 2);
        assert_eq!(
            second.segment().physical_start.as_usize(),
            0x10_2000,
            "the first run kept exactly two pages instead of a whole block"
        );
        assert!(unplaceable(&mut extent, &page_request(1)), "it is full");

        free(&mut extent, &second);
        assert_eq!(
            claim(&mut extent, 1).segment().physical_start.as_usize(),
            0x10_2000
        );
    }

    #[test]
    fn one_extent_serves_only_the_usage_its_pages_are_accounted_against() {
        let mut extent = state(0x10_0000, VIRT, 2);
        let mut foreign = page_request(1);
        foreign.usage = UsageKind::VirtMem;

        assert!(unplaceable(&mut extent, &foreign));
        assert!(extent.is_idle(), "a foreign usage reserves nothing");
        assert!(attempt(&mut extent, &page_request(1)).is_some());
    }

    #[test]
    fn the_periodic_boundary_moves_the_start_or_claims_nothing() {
        let mut extent = state(0x10_1000, VIRT, 2);
        let mut request = page_request(2);
        request.physical_boundary = Some(PhysicalBoundary {
            period: nz(0x4000),
            offset: 0x2000,
            length: nz(0x2000),
        });
        assert_eq!(
            attempt(&mut extent, &request)
                .expect("the second page starts inside the window")
                .segment()
                .physical_start
                .as_usize(),
            0x10_2000,
            "a transfer from the first page would cross the period end"
        );

        // A sub-page translation leaves every page start too close to the period end,
        // and a failed search reserves nothing.
        let mut extent = state(0x10_0000, VIRT, 2);
        let mut request = page_request(1);
        request.physical_boundary = Some(PhysicalBoundary {
            period: nz(0x1000),
            offset: 0x800,
            length: nz(0x1000),
        });
        assert!(unplaceable(&mut extent, &request));
        assert!(extent.is_idle());
        assert!(attempt(&mut extent, &page_request(2)).is_some());
    }

    #[test]
    fn a_claim_that_goes_out_of_scope_keeps_its_pages() {
        let mut extent = state(0x10_0000, VIRT, 2);
        {
            assert_eq!(claim(&mut extent, 2).segment().page_count, nz(2));
        }
        assert!(!extent.is_idle(), "leaving the scope releases nothing");
        assert!(unplaceable(&mut extent, &page_request(1)));
    }

    #[test]
    fn a_claim_names_its_own_extent() {
        let mut first = state(0x10_0000, VIRT, 2);
        let mut second = state(0x20_0000, VIRT + 0x10_0000, 2);
        let claim = claim(&mut first, 2);

        assert!(first.owns(&claim));
        assert!(!second.owns(&claim), "the token knows its own extent");
        assert!(
            second.release(&claim).is_err(),
            "a foreign token frees nothing"
        );
        assert!(unplaceable(&mut first, &page_request(1)));
        assert!(attempt(&mut second, &page_request(2)).is_some());
    }

    #[test]
    fn shapes_that_are_not_one_extent_or_not_one_run_are_refused() {
        let dma = UsageKind::Dma;
        assert!(ExtentState::new(segment(0x10_0000, VIRT, MAX_EXTENT_PAGES), dma).is_some());
        assert!(ExtentState::new(segment(0x10_0000, VIRT, MAX_EXTENT_PAGES + 1), dma).is_none());
        assert!(
            ExtentState::new(segment(0x10_0500, VIRT, 1), dma).is_none(),
            "a run starts on a whole page"
        );
        assert!(
            ExtentState::new(segment(0x10_0000, usize::MAX - 0xFFF, 2), dma).is_none(),
            "a last page past the top of the address space would wrap"
        );

        let mut extent = state(0x10_0000, VIRT, 4);
        assert!(refused(&mut extent, &page_request(MAX_EXTENT_PAGES + 1)));

        // Scatter, an alignment below a page, an in-page remainder, a remainder at its
        // own alignment and an empty window. A foreign usage is not a shape error; it
        // is a run this extent simply does not serve, see the usage test above.
        let mut requests = [page_request(2); 5];
        requests[0].layout = PageLayout::Scatter;
        requests[1].physical_alignment = 0x800;
        requests[2].physical_alignment = 0x2000;
        requests[2].physical_alignment_offset = 0x800;
        requests[3].physical_alignment = 0x2000;
        requests[3].physical_alignment_offset = 0x2000;
        requests[4].placement = Placement::Within(PhysAddrRange::new(
            PhysAddr::from_usize(0x10_0000),
            PhysAddr::from_usize(0x10_0000),
        ));
        for request in requests {
            assert!(refused(&mut extent, &request));
        }

        // A transfer longer than the run it would be carried by.
        let mut long = page_request(1);
        long.physical_boundary = Some(PhysicalBoundary {
            period: nz(0x2000),
            offset: 0,
            length: nz(0x2000),
        });
        assert!(refused(&mut extent, &long));
        assert!(extent.is_idle(), "a refused request reserves nothing");
    }
}
