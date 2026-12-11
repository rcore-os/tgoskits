//! Placement constraints of a page-block request.
//!
//! A request describes byte-level placement: an optional half-open physical
//! address range, a physical start alignment with an optional whole-page
//! remainder, an independent virtual start alignment whose remainder is always
//! zero, and an optional periodic start window of the address space a device
//! sees. The buddy search works on section-relative page frame numbers (PFNs),
//! so this module turns those byte constraints into one power-of-two congruence
//! per section, filters the starts that leave the periodic window, and returns
//! at most one candidate start per free block. No step scans individual pages or
//! allocates memory.

use core::{num::NonZeroUsize, ops::Range};

use super::MAX_ORDER;
use crate::error::{AllocError, AllocResult};

/// Periodic start window of a block in the address space a device sees.
///
/// A device may require that a transfer of `length` bytes beginning at the
/// block's physical start never crosses a boundary of its own address space.
/// Translated addresses are the physical address moved by `offset`, so the
/// condition is
///
/// ```text
/// (physical_start.wrapping_add(offset) & (period - 1)) <= period - length
/// ```
///
/// Each period therefore accepts a window of legal starts at its beginning and
/// refuses the `length - 1` bytes in front of the next period. `length` is the
/// transfer size, which may be smaller than a base page and smaller than the
/// allocated block: only the start of the block is translated, and the rest of
/// the block is covered by the ordinary range and alignment constraints.
///
/// `offset` is not a physical alignment remainder. It describes the translation
/// between the physical address and the address the device sees, so it is
/// independent of [`PageConstraints::physical_alignment_offset`] and may carry a
/// sub-page value that no block start can express as an alignment remainder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalBoundary {
    /// Power-of-two period of the translated address space.
    pub period: NonZeroUsize,
    /// Distance from a physical address to the address the device sees.
    ///
    /// Must stay below `period`; a larger offset would only name the same window
    /// shifted by whole periods.
    pub offset: usize,
    /// Number of leading block bytes that must stay inside one period.
    ///
    /// This is the transfer size, not the block size.
    pub length: NonZeroUsize,
}

/// Physical and alignment constraints of a page-block request.
///
/// Both alignments are byte values that must be powers of two no smaller than
/// the allocator page size; the page size itself is the weakest request and
/// accepts every base-page placement. Only the physical alignment may carry a
/// remainder, so a caller can ask for a start inside the aligned grid; the
/// virtual alignment always requires an aligned start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageConstraints {
    /// Half-open physical address range that must contain the entire block.
    ///
    /// `None` accepts any physical address covered by a managed section.
    pub physical_range: Option<Range<usize>>,
    /// Required alignment of the block's physical start address.
    pub physical_alignment: usize,
    /// Required remainder `physical_start % physical_alignment`.
    ///
    /// Zero asks for an aligned start. A non-zero value shifts the whole grid,
    /// which is how a hardware window that begins inside an aligned span is
    /// described. It must be a whole number of pages and smaller than
    /// `physical_alignment`: free blocks start on page boundaries, so a
    /// remainder inside a page cannot be represented and is rejected instead of
    /// being rounded.
    pub physical_alignment_offset: usize,
    /// Required alignment of the block's virtual start address.
    pub virtual_alignment: usize,
    /// Periodic start window the block's physical start must satisfy.
    ///
    /// `None` places no boundary. When set, only the first `length` bytes of the
    /// block are constrained, so the whole block still has to satisfy
    /// `physical_range` and both alignments.
    pub physical_boundary: Option<PhysicalBoundary>,
}

/// Placement end preferred when a request has several legal candidates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlacementPreference {
    /// Prefer the lowest legal physical address.
    LowestPhysical,
    /// Prefer the highest legal physical address.
    HighestPhysical,
}

/// A page block that the allocator keeps occupied for its owner.
///
/// The recorded order is the order that was actually allocated, which can be
/// larger than the caller's page count after rounding. Dropping the value only
/// forgets the handle; the block stays allocated. Release it with
/// [`BuddyAllocator::dealloc_block`](super::BuddyAllocator::dealloc_block) or
/// [`GlobalAllocator::dealloc_block`](crate::GlobalAllocator::dealloc_block).
#[derive(Debug)]
pub struct AllocatedBlock {
    physical_start: usize,
    virtual_start: usize,
    order: usize,
}

impl AllocatedBlock {
    pub(crate) const fn new(physical_start: usize, virtual_start: usize, order: usize) -> Self {
        Self {
            physical_start,
            virtual_start,
            order,
        }
    }

    /// Physical start address of the block.
    pub const fn physical_start(&self) -> usize {
        self.physical_start
    }

    /// Virtual start address of the block.
    pub const fn virtual_start(&self) -> usize {
        self.virtual_start
    }

    /// Buddy order of the block; the block spans `1 << order` pages.
    pub const fn order(&self) -> usize {
        self.order
    }
}

/// Validated page request, still independent of any particular section.
pub(crate) struct PagePlan {
    order: usize,
    block_pages: usize,
    block_bytes: usize,
    physical_alignment: usize,
    physical_alignment_offset: usize,
    virtual_alignment: usize,
    physical_range: Option<Range<usize>>,
    physical_boundary: Option<PhysicalBoundary>,
}

impl PagePlan {
    /// Validate `order` and the byte-level constraints of `req`.
    ///
    /// # Errors
    /// Returns [`AllocError::InvalidParam`] for an order above [`MAX_ORDER`], a
    /// page size or alignment that is not a power of two, an alignment below
    /// the page size, a physical alignment remainder that is not a whole number
    /// of pages smaller than its alignment, an empty and therefore unsatisfiable
    /// physical range, or a periodic boundary that is not a power-of-two period
    /// with an offset inside it and a transfer no longer than both the period
    /// and the allocated block.
    pub(crate) fn new<const PAGE_SIZE: usize>(
        order: usize,
        req: PageConstraints,
    ) -> AllocResult<Self> {
        if !PAGE_SIZE.is_power_of_two() || order > MAX_ORDER {
            return Err(AllocError::InvalidParam);
        }
        let block_pages = 1usize << order;
        let block_bytes = block_pages
            .checked_mul(PAGE_SIZE)
            .ok_or(AllocError::InvalidParam)?;
        if !is_supported_alignment(req.physical_alignment, PAGE_SIZE)
            || !is_supported_alignment(req.virtual_alignment, PAGE_SIZE)
        {
            return Err(AllocError::InvalidParam);
        }
        if !is_supported_alignment_offset(
            req.physical_alignment_offset,
            req.physical_alignment,
            PAGE_SIZE,
        ) {
            return Err(AllocError::InvalidParam);
        }
        if let Some(range) = req.physical_range.as_ref()
            && range.start >= range.end
        {
            return Err(AllocError::InvalidParam);
        }
        if let Some(boundary) = req.physical_boundary.as_ref()
            && !is_supported_boundary(boundary, block_bytes)
        {
            return Err(AllocError::InvalidParam);
        }

        Ok(Self {
            order,
            block_pages,
            block_bytes,
            physical_alignment: req.physical_alignment,
            physical_alignment_offset: req.physical_alignment_offset,
            virtual_alignment: req.virtual_alignment,
            physical_range: req.physical_range,
            physical_boundary: req.physical_boundary,
        })
    }

    /// Requested buddy order.
    pub(crate) const fn order(&self) -> usize {
        self.order
    }

    /// Whether a section covering `physical_base + heap_size` can hold the request.
    pub(crate) fn intersects_physical_span(&self, physical_base: usize, heap_size: usize) -> bool {
        let Some(range) = self.physical_range.as_ref() else {
            return true;
        };
        let Some(physical_end) = physical_base.checked_add(heap_size) else {
            return false;
        };
        range.start < physical_end && physical_base < range.end
    }

    /// Whether the whole physical span lies inside the requested range.
    pub(crate) fn contains_physical_span(&self, physical_base: usize, heap_size: usize) -> bool {
        let Some(range) = self.physical_range.as_ref() else {
            return true;
        };
        let Some(physical_end) = physical_base.checked_add(heap_size) else {
            return false;
        };
        range.start <= physical_base && physical_end <= range.end
    }

    /// Whether a placement walk has already passed the requested range.
    ///
    /// Sections are disjoint and the walk is ordered by physical base, so the
    /// first section beyond the range ends that walk in the same direction.
    pub(crate) fn is_beyond_physical_span(
        &self,
        physical_base: usize,
        heap_size: usize,
        preference: PlacementPreference,
    ) -> bool {
        let Some(range) = self.physical_range.as_ref() else {
            return false;
        };
        match preference {
            PlacementPreference::LowestPhysical => physical_base >= range.end,
            PlacementPreference::HighestPhysical => physical_base
                .checked_add(heap_size)
                .is_some_and(|physical_end| physical_end <= range.start),
        }
    }

    /// The legal sub-block start inside a free block, if the block holds one.
    ///
    /// `block_pfn` is the first page frame of a free block of `block_order`.
    /// The returned PFN stays inside that block, keeps the whole requested
    /// block inside the physical range, and satisfies every alignment and the
    /// periodic boundary. The preferred end of the block is taken first; only a
    /// start that the boundary rejects is moved onto the next legal period, so
    /// the search never walks the periods one by one.
    pub(crate) fn candidate_in_block<const PAGE_SIZE: usize>(
        &self,
        physical_base: usize,
        virtual_base: usize,
        section: &SectionPlan,
        block_pfn: usize,
        block_order: usize,
        preference: PlacementPreference,
    ) -> Option<usize> {
        let block_pages = 1usize << block_order;
        let block_bytes = block_pages.checked_mul(PAGE_SIZE)?;
        let block_physical_start = physical_base.checked_add(block_pfn.checked_mul(PAGE_SIZE)?)?;
        let block_physical_end = block_physical_start.checked_add(block_bytes)?;

        // The free block and the request range must share a page span.
        let (window_start, window_end) = match self.physical_range.as_ref() {
            Some(range) => (
                range.start.max(block_physical_start),
                range.end.min(block_physical_end),
            ),
            None => (block_physical_start, block_physical_end),
        };
        if window_start >= window_end {
            return None;
        }

        // Lower bound: the first page whose address lies inside the window.
        let min_pfn = block_pfn + (window_start - block_physical_start).div_ceil(PAGE_SIZE);
        // Upper bound: the last start that keeps the whole block inside it.
        let window_pages = (window_end - block_physical_start) / PAGE_SIZE;
        let max_pfn = block_pfn.checked_add(window_pages.checked_sub(self.block_pages)?)?;
        if min_pfn > max_pfn {
            return None;
        }

        let modulus = section.modulus_pages;
        let residue = section.residue_pages;
        // The distance to the next congruent page can exceed the window itself,
        // so both directions are computed with checked arithmetic: an unreachable
        // residue must report "no candidate" instead of wrapping around.
        let candidate = match preference {
            PlacementPreference::LowestPhysical => {
                let step = (residue + modulus - min_pfn % modulus) % modulus;
                min_pfn.checked_add(step)
            }
            PlacementPreference::HighestPhysical => {
                let step = (max_pfn % modulus + modulus - residue) % modulus;
                max_pfn.checked_sub(step)
            }
        };
        let Some(candidate) = candidate else {
            return None;
        };
        if candidate < min_pfn || candidate > max_pfn {
            return None;
        }
        let candidate = self.boundary_start::<PAGE_SIZE>(
            physical_base,
            section,
            candidate,
            min_pfn,
            max_pfn,
            preference,
        )?;

        self.candidate_is_legal::<PAGE_SIZE>(physical_base, virtual_base, candidate)
            .then_some(candidate)
    }

    /// Moves `candidate` onto the closest start the periodic boundary accepts.
    ///
    /// Every start this section accepts is congruent modulo
    /// `section.modulus_pages`, so consecutive candidates are `stride` bytes
    /// apart and the boundary phase advances by exactly that stride. Both the
    /// stride and the period are powers of two, which leaves two cases:
    ///
    /// - A stride of at least one period is a whole number of periods, so every
    ///   candidate shares the rejected phase. The request is unanswerable.
    /// - A shorter stride reaches the phases `phase mod stride` plus multiples of
    ///   the stride, and each period repeats that same sequence. The reachable
    ///   phases inside the accepted window are therefore ordered, and the first
    ///   one is at most one period away: moving up to the next period start, or
    ///   down to the last accepted phase of the current one, is already the best
    ///   candidate in that direction.
    ///
    /// The moved start is checked against the window, and the caller re-checks
    /// every byte constraint on it. If the closest reachable phase is outside
    /// the window, no repetition can be inside it either, because each period
    /// offers the same phases in the same order.
    fn boundary_start<const PAGE_SIZE: usize>(
        &self,
        physical_base: usize,
        section: &SectionPlan,
        candidate: usize,
        min_pfn: usize,
        max_pfn: usize,
        preference: PlacementPreference,
    ) -> Option<usize> {
        let Some(boundary) = self.physical_boundary.as_ref() else {
            return Some(candidate);
        };
        let period = boundary.period.get();
        // A transfer of one whole period only fits at the very start of a period.
        let accepted_end = period - boundary.length.get();
        let address = physical_base.checked_add(candidate.checked_mul(PAGE_SIZE)?)?;
        // The translation is a modular address change, so a physical address near
        // the top of the address space is meant to wrap here.
        let phase = address.wrapping_add(boundary.offset) & (period - 1);
        if phase <= accepted_end {
            return Some(candidate);
        }

        let stride = section.modulus_pages.checked_mul(PAGE_SIZE)?;
        if stride >= period {
            return None;
        }
        let steps = match preference {
            PlacementPreference::LowestPhysical => (period - phase).div_ceil(stride),
            PlacementPreference::HighestPhysical => (phase - accepted_end).div_ceil(stride),
        };
        let step_pages = steps.checked_mul(section.modulus_pages)?;
        let adjusted = match preference {
            PlacementPreference::LowestPhysical => candidate.checked_add(step_pages)?,
            PlacementPreference::HighestPhysical => candidate.checked_sub(step_pages)?,
        };
        if adjusted < min_pfn || adjusted > max_pfn {
            return None;
        }
        Some(adjusted)
    }

    /// Re-check one candidate start against the byte-level constraints.
    fn candidate_is_legal<const PAGE_SIZE: usize>(
        &self,
        physical_base: usize,
        virtual_base: usize,
        pfn: usize,
    ) -> bool {
        if !pfn.is_multiple_of(self.block_pages) {
            return false;
        }
        let Some(offset) = pfn.checked_mul(PAGE_SIZE) else {
            return false;
        };
        let Some(physical_start) = physical_base.checked_add(offset) else {
            return false;
        };
        let Some(physical_end) = physical_start.checked_add(self.block_bytes) else {
            return false;
        };
        if self
            .physical_range
            .as_ref()
            .is_some_and(|range| physical_start < range.start || physical_end > range.end)
        {
            return false;
        }
        let Some(virtual_start) = virtual_base.checked_add(offset) else {
            return false;
        };
        physical_start % self.physical_alignment == self.physical_alignment_offset
            && virtual_start.is_multiple_of(self.virtual_alignment)
            && self.start_fits_boundary(physical_start)
    }

    /// Whether the transfer starting at `physical_start` stays inside one period.
    ///
    /// The check is independent of the block size: the boundary only covers the
    /// bytes the device transfers, while the block itself is bounded by the
    /// range and the alignments.
    fn start_fits_boundary(&self, physical_start: usize) -> bool {
        let Some(boundary) = self.physical_boundary.as_ref() else {
            return true;
        };
        let period = boundary.period.get();
        let phase = physical_start.wrapping_add(boundary.offset) & (period - 1);
        phase <= period - boundary.length.get()
    }
}

/// Section-relative congruence every legal block start of one section satisfies.
pub(crate) struct SectionPlan {
    /// Page modulus covering the block order and both alignments.
    modulus_pages: usize,
    /// Required `pfn % modulus_pages`.
    residue_pages: usize,
    /// True when every free block of the requested order satisfies the request.
    plain: bool,
}

impl SectionPlan {
    /// Resolve the request against one section's cached bases and heap size.
    ///
    /// Returns `None` when the constraints contradict each other, which means
    /// this section cannot satisfy the request at all.
    pub(crate) fn resolve<const PAGE_SIZE: usize>(
        plan: &PagePlan,
        physical_base: usize,
        virtual_base: usize,
        heap_size: usize,
    ) -> Option<Self> {
        // Both bases are validated as base-page aligned at registration; a
        // mismatch would make the page arithmetic meaningless.
        if !physical_base.is_multiple_of(PAGE_SIZE) || !virtual_base.is_multiple_of(PAGE_SIZE) {
            return None;
        }

        let mut modulus = 1usize;
        let mut residue = 0usize;
        // A free block of the requested order always starts on its own size.
        fold_congruence(&mut modulus, &mut residue, plan.block_pages, 0)?;
        // The physical start has to land on the requested grid at the requested
        // whole-page remainder, so the section contributes the page frame whose
        // own physical start is that remainder past a multiple of the alignment.
        let physical_pages = plan.physical_alignment / PAGE_SIZE;
        let physical_residue = residue_frame(
            plan.physical_alignment_offset / PAGE_SIZE,
            physical_base / PAGE_SIZE,
            physical_pages,
        );
        fold_congruence(&mut modulus, &mut residue, physical_pages, physical_residue)?;
        // Virtual placement keeps a zero remainder: only the physical start
        // carries a window offset.
        let virtual_pages = plan.virtual_alignment / PAGE_SIZE;
        let virtual_residue = residue_frame(0, virtual_base / PAGE_SIZE, virtual_pages);
        fold_congruence(&mut modulus, &mut residue, virtual_pages, virtual_residue)?;

        // The head fast path needs three conditions: every free block of the
        // requested order keeps its own size alignment and both bases already
        // satisfy the requested alignments (`modulus == block_pages`,
        // `residue == 0`), the whole heap sits inside the requested range so no
        // block can leave it, and no periodic boundary applies, because a
        // boundary accepts only some starts of a block and the head of an order
        // bucket is not necessarily one of them.
        let plain = modulus == plan.block_pages
            && residue == 0
            && plan.contains_physical_span(physical_base, heap_size)
            && plan.physical_boundary.is_none();

        Some(Self {
            modulus_pages: modulus,
            residue_pages: residue,
            plain,
        })
    }

    /// Whether every free block of the requested order already satisfies the request.
    pub(crate) const fn is_plain(&self) -> bool {
        self.plain
    }
}

/// Page frame, relative to a section, whose absolute start sits `offset_pages`
/// past a multiple of `alignment_pages`.
///
/// `base_pages` is the section's own base in pages. Modulo reduction of the
/// difference is a wrapping subtraction followed by a mask: every alignment is a
/// power of two, so the mask is exact and a base above the offset wraps into the
/// right residue instead of underflowing.
fn residue_frame(offset_pages: usize, base_pages: usize, alignment_pages: usize) -> usize {
    debug_assert!(alignment_pages.is_power_of_two());
    offset_pages.wrapping_sub(base_pages) & (alignment_pages - 1)
}

/// Merge `add_residue (mod add_modulus)` into `(modulus, residue)`.
///
/// Every modulus is a power of two, so the merged modulus is the larger one and
/// the smaller constraint only has to agree with the low bits of that residue.
fn fold_congruence(
    modulus: &mut usize,
    residue: &mut usize,
    add_modulus: usize,
    add_residue: usize,
) -> Option<()> {
    if add_modulus > *modulus {
        if add_residue % *modulus != *residue {
            return None;
        }
        *modulus = add_modulus;
        *residue = add_residue;
    } else if *residue % add_modulus != add_residue {
        return None;
    }
    Some(())
}

/// Whether `align` is a usable start alignment for `page_size`.
fn is_supported_alignment(align: usize, page_size: usize) -> bool {
    align >= page_size && align.is_power_of_two()
}

/// Whether `offset` is a representable remainder for `align`.
///
/// Free blocks start on page boundaries, so the remainder has to be a whole
/// number of pages, and it only names a distinct grid below the alignment it is
/// taken modulo.
fn is_supported_alignment_offset(offset: usize, align: usize, page_size: usize) -> bool {
    offset < align && offset.is_multiple_of(page_size)
}

/// Whether `boundary` names a start window the allocator can honour.
///
/// The period has to be a power of two so its mask is exact, the offset has to
/// stay below one period, and the transfer may not be longer than the period it
/// must fit in or than the block that carries it: bytes beyond the block are not
/// this request's to promise.
fn is_supported_boundary(boundary: &PhysicalBoundary, block_bytes: usize) -> bool {
    let period = boundary.period.get();
    let length = boundary.length.get();
    period.is_power_of_two()
        && boundary.offset < period
        && length <= period
        && length <= block_bytes
}
