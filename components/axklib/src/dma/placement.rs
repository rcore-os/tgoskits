//! Placement planning for direct DMA page allocations.
//!
//! A direct device consumes physical addresses through the windows of a
//! [`DirectWindows`] set, so one buffer has to be allocated where its window
//! translates the pages into device addresses that satisfy the device
//! constraints. This module turns one window set, one [`DmaConstraints`] and one
//! [`Layout`] into the page requests for the page allocator, and it hands the
//! resulting allocation back together with its device address. It is a planner
//! only: it programs no device and initializes no page.

use core::{
    alloc::Layout,
    num::{NonZeroU64, NonZeroUsize},
};

use ax_alloc::{
    AllocError, OwnedPages, PageLayout, PageRequest, PageSegment, PhysicalBoundary, Placement,
    UsageKind, global_allocator,
};
use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, PhysAddrRange};
use dma_api::{DirectCandidate, DirectWindows, DmaAddr, DmaConstraints, DmaError, DmaPhysAddr};

/// Narrows a platform address to the 64-bit value the DMA types carry.
///
/// Every supported target has an `usize` of at most 64 bits, so this widening
/// never loses a bit.
fn dma_value(address: usize) -> u64 {
    address as u64
}

/// One planned direct DMA page allocation.
///
/// The plan fixes what every request may do: whole base pages, physically
/// contiguous, placed inside one window candidate, aligned to both the layout
/// and the device alignment, and cut by the device's periodic boundary in the
/// device address space rather than in the physical one. Nothing here is tied to
/// a device or a bus: the plan is described by pure addresses, and it borrows the
/// window set instead of taking ownership of it.
#[derive(Debug)]
pub struct DirectPagePlan<'a> {
    windows: &'a DirectWindows,
    /// Device constraints with the alignment tightened to the layout's.
    ///
    /// `new` validated the requested device alignment as a power of two before
    /// tightening, so the tightened value is a multiple of it and checking an
    /// address against the tightened alignment also proves the requested one.
    constraints: DmaConstraints,
    layout: Layout,
    /// Layout size as the device-side range check expresses it.
    transfer: NonZeroU64,
    /// Periodic device boundary in physical addresses, when one is required.
    boundary: Option<NonZeroUsize>,
}

impl<'a> DirectPagePlan<'a> {
    /// Plans one layout inside `windows` under `constraints`.
    ///
    /// Every constraint that decides the shape of a request is checked here, so
    /// a rejected plan never produces a request that the page allocator would
    /// refuse or silently round:
    ///
    /// - a zero-sized layout owns no page and has no device range, so it is
    ///   refused instead of becoming an empty allocation;
    /// - the device alignment is validated on its own with the rule the window set
    ///   already uses — a power of two, with a zero default normalized to one —
    ///   and only then tightened to `max(layout.align(), constraints.align)`,
    ///   because one block start has to satisfy both;
    /// - the transfer has to fit the device's maximum segment size;
    /// - a periodic boundary is only usable with a power-of-two period and a
    ///   transfer no longer than that period.
    pub fn new(
        windows: &'a DirectWindows,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<Self, DmaError> {
        let transfer =
            NonZeroU64::new(dma_value(layout.size())).ok_or(DmaError::ZeroSizedBuffer)?;
        // The caller's device alignment is judged before the layout alignment can
        // strengthen it: taking the stronger one first would turn an
        // unexpressible device alignment into an expressible one and then check
        // every later address against that rewritten constraint instead of the
        // requested one.
        let device_align = constraints.align.max(1);
        if !device_align.is_power_of_two() {
            return Err(DmaError::DirectAlignUnsupported {
                align: device_align,
            });
        }
        // Both alignments hold for one block start, so the request asks for the
        // stronger of the two instead of relaxing either.
        let align = device_align.max(layout.align());
        let constraints = DmaConstraints {
            align,
            ..constraints
        };
        // A contiguous request is served by one block of the next power-of-two
        // page count, and the page backend multiplies that block by the base page
        // size. Proving that product here keeps an unrepresentable block out of
        // the allocator instead of surfacing it as a parameter error there.
        NonZeroUsize::new(layout.size().div_ceil(PAGE_SIZE_4K))
            .and_then(|pages| pages.get().checked_next_power_of_two())
            .and_then(|block_pages| block_pages.checked_mul(PAGE_SIZE_4K))
            .ok_or(DmaError::DirectLengthTooLarge {
                len: transfer.get(),
            })?;
        if let Some(max) = constraints.max_segment_size
            && layout.size() > max
        {
            return Err(DmaError::SegmentTooLarge {
                size: layout.size(),
                max,
            });
        }
        let boundary = constraints
            .boundary
            .map(|period| boundary_period(period, layout.size()))
            .transpose()?;
        Ok(Self {
            windows,
            constraints,
            layout,
            transfer,
            boundary,
        })
    }

    /// Iterates the page requests that can serve this plan, in window order.
    ///
    /// Every request is one complete allocation attempt: a caller that only wants
    /// to place the pages itself can allocate them directly, and one that wants
    /// the device address as well can use [`Self::allocate`]. A window that
    /// cannot satisfy the page-level part of the plan is skipped rather than
    /// widened, so an empty iterator means no window can carry the transfer.
    pub fn page_requests(&self) -> impl Iterator<Item = PageRequest> + '_ {
        // `new` already proved this alignment expressible, so a rejected
        // candidate list only repeats a rejected alignment; answering with an
        // empty iterator keeps that impossible path panic-free.
        self.windows
            .physical_candidates(self.constraints)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|candidate| self.request_for(candidate))
    }

    /// Translates one segment of this plan into its device address.
    ///
    /// The segment has to own at least the planned pages: a contiguous request is
    /// served by a whole block, and the allocator may round it up, so a larger
    /// segment still carries the complete layout while a smaller one cannot. The
    /// translated range is `layout.size()` bytes, because the page padding of the
    /// block is allocator capacity and never a transfer the device sees; the
    /// window set rechecks that same transfer against the owning window, the
    /// device address limit, the alignment, the segment size and the periodic
    /// boundary, so the checks here stay limited to what a segment proves about
    /// itself.
    pub fn map_segment(&self, segment: PageSegment) -> Result<DmaAddr, DmaError> {
        let segment_bytes =
            dma_value(segment.page_count.get()).saturating_mul(dma_value(PAGE_SIZE_4K));
        if segment_bytes < self.transfer.get() {
            // Insufficient allocation rather than a malformed request: the pages
            // exist, but they cannot describe the planned transfer.
            return Err(DmaError::NoMemory);
        }
        let physical_start = segment.physical_start.as_usize();
        let virtual_alignment = self.layout.align().max(PAGE_SIZE_4K);
        // A block start is a whole page, and the CPU side has to keep the
        // layout's own alignment; neither can be rounded to the next legal
        // address. The reported address carries the rejected value, which is a
        // plain address here and not a device address.
        if !physical_start.is_multiple_of(PAGE_SIZE_4K) {
            return Err(DmaError::AlignMismatch {
                required: PAGE_SIZE_4K,
                address: DmaAddr::from(dma_value(physical_start)),
            });
        }
        if !segment
            .virtual_start
            .as_usize()
            .is_multiple_of(virtual_alignment)
        {
            return Err(DmaError::AlignMismatch {
                required: virtual_alignment,
                address: DmaAddr::from(dma_value(segment.virtual_start.as_usize())),
            });
        }
        self.windows.map_range(
            DmaPhysAddr::new(dma_value(physical_start)),
            self.transfer,
            self.constraints,
        )
    }

    /// Allocates the planned pages and returns their owner with the device
    /// address of the first transferred byte.
    ///
    /// Every window that can serve the transfer is tried once, in candidate
    /// order. A contiguous request is served by one block, and an attempt only
    /// counts when that block is a real contiguous segment and the window set
    /// accepts its device address; otherwise the owner of that attempt is
    /// dropped, which returns its pages to the allocator, before the next window
    /// is tried. There is no unbounded retry, the owner is never turned into bare
    /// addresses, and a rejection found while translating a block is kept as the
    /// result.
    ///
    /// When no window yields a legal request at all, the result is
    /// [`DmaError::NoMemory`]: an empty candidate list is not diagnosed further,
    /// so "no window could carry the transfer" and "the pages are exhausted"
    /// both end there.
    ///
    /// The returned pages are uninitialized: this planner allocates and
    /// translates, but the device ownership and the initialization belong to the
    /// caller, which must initialize the pages before publishing them.
    pub fn allocate(&self) -> Result<(OwnedPages, DmaAddr), DmaError> {
        let allocator = global_allocator();
        let mut rejected = None;
        for request in self.page_requests() {
            match allocator.allocate_pages(request) {
                Ok(pages) => {
                    // A contiguous request is served by one block, and only a
                    // contiguous segment describes the planned transfer.
                    let Some(segment) = pages.contiguous_segment() else {
                        continue;
                    };
                    match self.map_segment(segment) {
                        // The owner is handed over untouched, so the caller keeps
                        // the release duty that `Drop` implements.
                        Ok(dma_addr) => return Ok((pages, dma_addr)),
                        Err(error) => rejected = Some(error),
                    }
                }
                // Out of pages, or no page backend at all: another window may
                // still have memory for this transfer.
                Err(AllocError::NoMemory | AllocError::NotInitialized) => {}
                Err(_) => {
                    // Every request this planner builds satisfies the checks in
                    // `new` and in the page request itself, but the page backend
                    // also refuses a block order above its own maximum. That is a
                    // length limit rather than a shortage, so it is not reported
                    // as out-of-memory.
                    return Err(DmaError::DirectLengthTooLarge {
                        len: self.transfer.get(),
                    });
                }
            }
        }
        // A rejection found while translating a block is the useful diagnostic.
        // Without one the planner only knows that it obtained no DMA memory.
        Err(rejected.unwrap_or(DmaError::NoMemory))
    }

    /// Builds the request for one window candidate, or `None` when the candidate
    /// cannot hold a page-aligned block.
    fn request_for(&self, candidate: DirectCandidate) -> Option<PageRequest> {
        let physical_start = usize::try_from(candidate.phys_start().as_u64()).ok()?;
        // `phys_last` is inclusive and the page backend takes an exclusive end. A
        // candidate that reaches the top of the address space has no
        // representable end past it, so the range stops at the last expressible
        // byte instead of wrapping into a shorter, wrong window.
        let physical_end =
            usize::try_from(candidate.phys_last().as_u64().saturating_add(1)).ok()?;
        if physical_start >= physical_end {
            return None;
        }
        // The window translation itself need not be page aligned. What a block
        // start can express is the residue of the alignment it has to satisfy: the
        // translation taken modulo the requested alignment. A block start is a
        // whole page, so only a whole-page residue is reachable; a window whose
        // residue lands inside a page is skipped rather than rounded to a page
        // start, which would break the alignment it was derived from.
        let align_offset = candidate.align_offset();
        if !align_offset.is_multiple_of(PAGE_SIZE_4K) {
            return None;
        }
        let physical_alignment = self.constraints.align.max(PAGE_SIZE_4K);
        // The residue is taken modulo the tightened alignment, so it stays below
        // the requested one; the check documents that rather than letting an
        // unrepresentable remainder reach the allocator.
        if align_offset >= physical_alignment {
            return None;
        }
        let boundary = match self.boundary {
            Some(period) => Some(PhysicalBoundary {
                period,
                offset: translation_phase(candidate, period)?,
                // The boundary acts on the effective transfer, not on the rounded
                // page block: the device only ever sees these bytes.
                length: NonZeroUsize::new(self.layout.size())?,
            }),
            None => None,
        };
        Some(PageRequest {
            count: NonZeroUsize::new(self.layout.size().div_ceil(PAGE_SIZE_4K))?,
            // Half open and never widened: the rounded block has to lie completely
            // inside this candidate, so the page padding around the effective
            // transfer stays inside the window as well.
            placement: Placement::Within(PhysAddrRange::new(
                PhysAddr::from_usize(physical_start),
                PhysAddr::from_usize(physical_end),
            )),
            physical_alignment,
            physical_alignment_offset: align_offset,
            virtual_alignment: self.layout.align().max(PAGE_SIZE_4K),
            physical_boundary: boundary,
            layout: PageLayout::Contiguous,
            usage: UsageKind::Dma,
        })
    }
}

/// Validates a periodic device boundary for one transfer.
///
/// Only a power-of-two period has an exact mask, and a transfer longer than its
/// own period can never be placed, so both are refused instead of being
/// approximated. No candidate start exists yet, which is why the diagnostic
/// reports device address zero together with the period that cannot be
/// satisfied.
fn boundary_period(period: usize, transfer: usize) -> Result<NonZeroUsize, DmaError> {
    if let Some(period) = NonZeroUsize::new(period)
        && period.get().is_power_of_two()
        && transfer <= period.get()
    {
        return Ok(period);
    }
    Err(DmaError::BoundaryCross {
        addr: DmaAddr::from(0),
        size: transfer,
        boundary: period,
    })
}

/// Position of a candidate's first device address inside one boundary period.
///
/// Both window sides keep their distance, so subtracting the candidate's first
/// physical address from its first device address yields that distance. Wrapping
/// is intended: only the position inside one period matters, and a power-of-two
/// period has an exact mask.
fn translation_phase(candidate: DirectCandidate, period: NonZeroUsize) -> Option<usize> {
    let translation = candidate
        .dma_start()
        .as_u64()
        .wrapping_sub(candidate.phys_start().as_u64());
    usize::try_from(translation & (dma_value(period.get()) - 1)).ok()
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;
    use core::num::{NonZeroU64, NonZeroUsize};

    use ax_memory_addr::VirtAddr;
    use dma_api::DirectWindow;

    use super::*;

    fn nz(value: usize) -> NonZeroUsize {
        NonZeroUsize::new(value).expect("test value must be non-zero")
    }

    fn layout(size: usize, align: usize) -> Layout {
        Layout::from_size_align(size, align).expect("test layout must be valid")
    }

    fn window(phys_start: u64, dma_start: u64, len: usize) -> DirectWindow {
        DirectWindow::new(
            DmaPhysAddr::new(phys_start),
            DmaAddr::from(dma_start),
            NonZeroU64::new(dma_value(len)).expect("test window must be non-empty"),
        )
        .expect("test window must be representable")
    }

    /// Two non-identity windows whose translations shift the periodic boundary
    /// differently, and one window whose residue cannot be a page start.
    fn windows() -> DirectWindows {
        DirectWindows::new(Vec::from([
            window(0x10_0000, 0x8000_1000, 0x4000),
            window(0x20_0000, 0x9000_2000, 0x4000),
            // This window's translation requires a physical start `0x1800` into
            // its `0x2000` grid, which no whole page can express.
            window(0x30_0000, 0x7000_0800, 0x4000),
        ]))
        .expect("the test windows are disjoint")
    }

    fn constraints() -> DmaConstraints {
        DmaConstraints::new(u64::MAX)
            .with_align(0x2000)
            .with_boundary(0x2000)
            .with_max_segment_size(PAGE_SIZE_4K)
    }

    #[test]
    fn page_requests_follow_window_bounds_residue_and_translation() {
        let windows = windows();
        let plan = DirectPagePlan::new(&windows, constraints(), layout(PAGE_SIZE_4K, PAGE_SIZE_4K))
            .expect("the plan fits the window set");
        let requests = plan.page_requests().collect::<Vec<_>>();

        assert_eq!(
            requests.len(),
            2,
            "a window whose residue is not a whole page cannot serve a page block"
        );

        let first = requests[0];
        assert_eq!(first.count, nz(1));
        assert_eq!(
            first.placement,
            Placement::Within(PhysAddrRange::new(
                PhysAddr::from_usize(0x10_0000),
                PhysAddr::from_usize(0x10_4000),
            )),
            "the requested range is half open and ends past the inclusive last byte"
        );
        assert_eq!(first.physical_alignment, 0x2000);
        assert_eq!(
            first.physical_alignment_offset, 0x1000,
            "the device alignment comes from the window translation, not from the physical address"
        );
        assert_eq!(first.virtual_alignment, PAGE_SIZE_4K);
        assert_eq!(first.layout, PageLayout::Contiguous);
        assert_eq!(first.usage, UsageKind::Dma);
        assert_eq!(
            first.physical_boundary,
            Some(PhysicalBoundary {
                period: nz(0x2000),
                offset: 0x1000,
                length: nz(PAGE_SIZE_4K),
            }),
            "the boundary phase is the device translation inside one period"
        );

        let second = requests[1];
        assert_eq!(second.physical_alignment_offset, 0);
        assert_eq!(
            second.physical_boundary.map(|boundary| boundary.offset),
            Some(0),
            "each window keeps its own translation instead of reusing the first one"
        );

        // The device address limit trims the candidate end, and the exclusive end
        // follows the trimmed inclusive last byte instead of the window length.
        let trimmed = DirectPagePlan::new(
            &windows,
            DmaConstraints {
                addr_mask: 0x8000_1FFF,
                ..constraints()
            },
            layout(PAGE_SIZE_4K, PAGE_SIZE_4K),
        )
        .expect("the plan fits the masked window set");
        let requests = trimmed.page_requests().collect::<Vec<_>>();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].placement,
            Placement::Within(PhysAddrRange::new(
                PhysAddr::from_usize(0x10_0000),
                PhysAddr::from_usize(0x10_1000),
            ))
        );
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn page_requests_clamp_the_top_of_the_address_space_without_wrapping() {
        let top = DirectWindows::new(Vec::from([window(u64::MAX - 0xFFF, 0, PAGE_SIZE_4K)]))
            .expect("the top window is representable");
        let plan = DirectPagePlan::new(
            &top,
            DmaConstraints::new(u64::MAX).with_align(PAGE_SIZE_4K),
            layout(PAGE_SIZE_4K, PAGE_SIZE_4K),
        )
        .expect("the top window can serve one page");
        let requests = plan.page_requests().collect::<Vec<_>>();

        assert_eq!(
            requests.len(),
            1,
            "the last page of the address space still yields one request"
        );
        assert_eq!(
            requests[0].placement,
            Placement::Within(PhysAddrRange::new(
                PhysAddr::from_usize(
                    usize::try_from(u64::MAX - 0xFFF).expect("a 64-bit host address")
                ),
                PhysAddr::from_usize(usize::MAX),
            )),
            "an exclusive end beyond the address space is clamped instead of wrapping to zero"
        );
    }

    #[test]
    fn map_segment_translates_only_through_the_owning_window() {
        let windows = windows();
        let plan = DirectPagePlan::new(&windows, constraints(), layout(PAGE_SIZE_4K, PAGE_SIZE_4K))
            .expect("the plan fits the window set");

        let first = plan
            .map_segment(PageSegment {
                physical_start: PhysAddr::from_usize(0x10_1000),
                virtual_start: VirtAddr::from_usize(0xFFFF_0000),
                page_count: nz(1),
            })
            .expect("the first window covers the block");
        assert_eq!(first, DmaAddr::from(0x8000_2000));

        let second = plan
            .map_segment(PageSegment {
                physical_start: PhysAddr::from_usize(0x20_2000),
                virtual_start: VirtAddr::from_usize(0xFFFF_1000),
                page_count: nz(1),
            })
            .expect("the second window covers the block");
        assert_eq!(second, DmaAddr::from(0x9000_4000));

        // A hole is not covered, and disjoint windows are never concatenated.
        assert!(matches!(
            plan.map_segment(PageSegment {
                physical_start: PhysAddr::from_usize(0x18_0000),
                virtual_start: VirtAddr::from_usize(0xFFFF_2000),
                page_count: nz(1),
            }),
            Err(DmaError::DirectWindowNotCovered { .. })
        ));

        // Neither a block start inside a page nor an unaligned CPU alias can be
        // rounded to a legal one.
        assert!(matches!(
            plan.map_segment(PageSegment {
                physical_start: PhysAddr::from_usize(0x10_1800),
                virtual_start: VirtAddr::from_usize(0xFFFF_2000),
                page_count: nz(1),
            }),
            Err(DmaError::AlignMismatch {
                required: PAGE_SIZE_4K,
                ..
            })
        ));
        assert!(matches!(
            plan.map_segment(PageSegment {
                physical_start: PhysAddr::from_usize(0x10_1000),
                virtual_start: VirtAddr::from_usize(0xFFFF_2800),
                page_count: nz(1),
            }),
            Err(DmaError::AlignMismatch {
                required: PAGE_SIZE_4K,
                ..
            })
        ));

        // A segment that does not own the planned pages cannot describe the
        // transfer, so a shorter range is refused instead of being mapped.
        let two_pages = DirectPagePlan::new(
            &windows,
            DmaConstraints::new(u64::MAX).with_align(0x2000),
            layout(2 * PAGE_SIZE_4K, PAGE_SIZE_4K),
        )
        .expect("two pages fit the window set");
        assert_eq!(
            two_pages.map_segment(PageSegment {
                physical_start: PhysAddr::from_usize(0x10_1000),
                virtual_start: VirtAddr::from_usize(0xFFFF_0000),
                page_count: nz(1),
            }),
            Err(DmaError::NoMemory)
        );
    }

    #[test]
    fn plan_rejects_constraints_it_cannot_express() {
        let windows = windows();
        assert_eq!(
            DirectPagePlan::new(&windows, constraints(), layout(0, PAGE_SIZE_4K)).err(),
            Some(DmaError::ZeroSizedBuffer)
        );
        assert_eq!(
            DirectPagePlan::new(
                &windows,
                constraints(),
                layout(2 * PAGE_SIZE_4K, PAGE_SIZE_4K)
            )
            .err(),
            Some(DmaError::SegmentTooLarge {
                size: 2 * PAGE_SIZE_4K,
                max: PAGE_SIZE_4K,
            })
        );
        assert_eq!(
            DirectPagePlan::new(
                &windows,
                DmaConstraints::new(u64::MAX).with_align(0x3000),
                layout(PAGE_SIZE_4K, PAGE_SIZE_4K)
            )
            .err(),
            Some(DmaError::DirectAlignUnsupported { align: 0x3000 })
        );
        // A device alignment that is not a power of two must not be masked by a
        // stronger layout alignment: the plan would then request, and later
        // validate, the rewritten alignment instead of the requested one.
        assert_eq!(
            DirectPagePlan::new(
                &windows,
                DmaConstraints::new(u64::MAX).with_align(3),
                layout(PAGE_SIZE_4K, 64)
            )
            .err(),
            Some(DmaError::DirectAlignUnsupported { align: 3 })
        );
        assert_eq!(
            DirectPagePlan::new(
                &windows,
                DmaConstraints::new(u64::MAX).with_boundary(0x3000),
                layout(PAGE_SIZE_4K, PAGE_SIZE_4K)
            )
            .err(),
            Some(DmaError::BoundaryCross {
                addr: DmaAddr::from(0),
                size: PAGE_SIZE_4K,
                boundary: 0x3000,
            })
        );
        assert_eq!(
            DirectPagePlan::new(
                &windows,
                DmaConstraints::new(u64::MAX).with_boundary(PAGE_SIZE_4K),
                layout(2 * PAGE_SIZE_4K, PAGE_SIZE_4K)
            )
            .err(),
            Some(DmaError::BoundaryCross {
                addr: DmaAddr::from(0),
                size: 2 * PAGE_SIZE_4K,
                boundary: PAGE_SIZE_4K,
            })
        );
    }
}
