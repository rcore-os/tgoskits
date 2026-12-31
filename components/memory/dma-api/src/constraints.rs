use core::alloc::Layout;

use crate::{DmaAddr, DmaConstraints, DmaError, owned::DmaSegment};

impl DmaConstraints {
    /// Intersects these device constraints with another set, only making the
    /// resulting requirements stricter.
    pub fn intersect(self, other: Self) -> Self {
        let align = if !self.align.max(1).is_power_of_two() {
            self.align
        } else if !other.align.max(1).is_power_of_two() {
            other.align
        } else {
            self.align.max(other.align).max(1)
        };
        let boundary = match (self.boundary, other.boundary) {
            (Some(base), Some(requested)) => Some(common_boundary(base.max(1), requested.max(1))),
            (base, requested) => base.or(requested),
        };
        Self {
            max_dma_addr: self.max_dma_addr.min(other.max_dma_addr),
            align,
            boundary,
            max_segment_size: narrower_limit(self.max_segment_size, other.max_segment_size),
            max_segments: narrower_limit(self.max_segments, other.max_segments),
        }
    }

    /// Validates the address range and segment-size/boundary limits without
    /// checking the starting address alignment.
    pub fn validate_range(&self, addr: DmaAddr, size: usize) -> Result<(), DmaError> {
        check_dma_range(addr, size, *self)
    }

    /// Validates one DMA segment against address, alignment, size and boundary
    /// constraints.
    pub fn validate_segment(&self, segment: DmaSegment) -> Result<(), DmaError> {
        let align = dma_alignment(self.align, 1)?;
        self.validate_range(segment.addr, segment.len.get())?;
        check_dma_align(segment.addr, align)
    }
}

fn common_boundary(mut a: usize, mut b: usize) -> usize {
    // A divisor of both periods cannot allow a segment to cross either
    // original boundary. For nested periods this is the shorter one.
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

pub(crate) fn narrower_limit<T: Ord>(base: Option<T>, requested: Option<T>) -> Option<T> {
    match (base, requested) {
        (Some(base), Some(requested)) => Some(base.min(requested)),
        (base, requested) => base.or(requested),
    }
}

fn check_dma_range(
    addr: DmaAddr,
    size: usize,
    constraints: DmaConstraints,
) -> Result<(), DmaError> {
    let start = addr.as_u64();
    let end = if size == 0 {
        Some(start)
    } else {
        size.checked_sub(1)
            .and_then(|last| u64::try_from(last).ok())
            .and_then(|last| start.checked_add(last))
    };
    let in_range = end.is_some_and(|end| end <= constraints.max_dma_addr);

    if !in_range {
        return Err(DmaError::DmaMaskNotMatch {
            addr,
            mask: constraints.max_dma_addr,
        });
    }

    if let Some(max) = constraints.max_segment_size
        && size > max
    {
        return Err(DmaError::SegmentTooLarge { size, max });
    }

    if let Some(boundary) = constraints.boundary
        && size > 0
    {
        let boundary = boundary.max(1) as u64;
        let Some(end) = end else {
            return Err(DmaError::DmaMaskNotMatch {
                addr,
                mask: constraints.max_dma_addr,
            });
        };
        if start / boundary != end / boundary {
            return Err(DmaError::BoundaryCross {
                addr,
                size,
                boundary: boundary as usize,
            });
        }
    }

    Ok(())
}

/// Validates both alignments before taking the stricter one.
///
/// Taking the numerical maximum alone could turn an invalid alignment into a
/// legal one that is not a multiple of the original. Zero adds no constraint.
pub(crate) fn dma_alignment(base: usize, requested: usize) -> Result<usize, DmaError> {
    let base = Layout::from_size_align(0, base.max(1))?.align();
    let requested = Layout::from_size_align(0, requested.max(1))?.align();
    Ok(base.max(requested))
}

pub(crate) fn check_dma_align(addr: DmaAddr, align: usize) -> Result<(), DmaError> {
    let align = align.max(1);
    if !addr.as_u64().is_multiple_of(align as u64) {
        return Err(DmaError::AlignMismatch {
            required: align,
            address: addr,
        });
    }
    Ok(())
}
