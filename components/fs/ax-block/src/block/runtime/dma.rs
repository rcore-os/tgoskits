use core::num::NonZeroUsize;

use dma_api::{CompletedDma, CpuDmaBuffer, DeviceDma, DmaConstraints, DmaDirection, PreparedDma};
use rdif_block::{BlkError, QueueLimits};

pub(super) fn prepare_read(
    dma: &DeviceDma,
    limits: QueueLimits,
    len: usize,
) -> Result<PreparedDma, BlkError> {
    allocate(dma, limits, len, DmaDirection::FromDevice).map(CpuDmaBuffer::prepare_for_device)
}

/// Creates an owned zero payload without copying from a second CPU buffer.
#[cfg(feature = "write-zeroes")]
pub(super) fn prepare_zero(
    dma: &DeviceDma,
    limits: QueueLimits,
    len: usize,
) -> Result<PreparedDma, BlkError> {
    allocate(dma, limits, len, DmaDirection::ToDevice).map(CpuDmaBuffer::prepare_for_device)
}

#[cfg(any(feature = "cache", axtest))]
pub(super) fn prepare_write(
    dma: &DeviceDma,
    limits: QueueLimits,
    source: &[u8],
) -> Result<PreparedDma, BlkError> {
    let mut buffer = allocate(dma, limits, source.len(), DmaDirection::ToDevice)?;
    buffer.copy_from_slice_cpu(source);
    Ok(buffer.prepare_for_device())
}

pub(super) fn complete_without_submit(data: Option<PreparedDma>) -> Option<CompletedDma> {
    data.map(PreparedDma::complete_without_device)
}

/// Allocates one device-visible buffer inside the capability of the queue that
/// will carry the request, narrowed by the limits that queue publishes.
///
/// The device capability owns the DMA domain, so a queue may only tighten what
/// it allows: its limits never rebuild a capability from metadata alone.
fn allocate(
    dma: &DeviceDma,
    limits: QueueLimits,
    len: usize,
    direction: DmaDirection,
) -> Result<CpuDmaBuffer, BlkError> {
    let capability = dma.info();
    if capability.domain() != limits.dma.domain()
        || capability.coherency() != limits.dma.coherency()
    {
        return Err(BlkError::Io);
    }
    let constraints = narrowed_constraints(capability.constraints(), limits.dma.constraints())?;
    if limits.dma_length_alignment == 0 || !len.is_multiple_of(limits.dma_length_alignment) {
        return Err(BlkError::InvalidRequest);
    }
    CpuDmaBuffer::new_zero(
        &dma.with_constraints(constraints),
        NonZeroUsize::new(len).ok_or(BlkError::InvalidRequest)?,
        constraints.align,
        direction,
    )
    .map_err(BlkError::from)
}

/// Intersects the constraints of the bound device capability with the limits a
/// queue declares.
///
/// Both sides must describe their own alignment and boundary legally before
/// anything is intersected: Rust `Layout` requires a non-zero power-of-two
/// alignment and the DMA planner keeps that contract for allocation periods.
/// An illegal period is never reported as the smaller of the two, because the
/// surviving legal value would hide an address range the other side cannot
/// serve.
fn narrowed_constraints(
    capability: DmaConstraints,
    declared: DmaConstraints,
) -> Result<DmaConstraints, BlkError> {
    if !capability.align.is_power_of_two() || !declared.align.is_power_of_two() {
        return Err(BlkError::InvalidRequest);
    }
    if !is_allocation_period(capability.boundary) || !is_allocation_period(declared.boundary) {
        return Err(BlkError::InvalidRequest);
    }
    Ok(DmaConstraints {
        // The mask is intersected instead of replaced: the bitwise AND cannot
        // exceed either input, so the result is no wider than what the device
        // and the queue declare, whether a backend compares addresses bit by
        // bit or by their numeric last address.
        addr_mask: capability.addr_mask & declared.addr_mask,
        // Powers of two nest, so the stricter value of each pair satisfies
        // both declarations.
        align: capability.align.max(declared.align),
        boundary: stricter(capability.boundary, declared.boundary),
        max_segment_size: stricter(capability.max_segment_size, declared.max_segment_size),
        max_segments: stricter(capability.max_segments, declared.max_segments),
    })
}

/// Reports whether an optional allocation period is usable on its own.
fn is_allocation_period(period: Option<usize>) -> bool {
    period.is_none_or(usize::is_power_of_two)
}

/// Returns the tighter of two optional upper bounds.
fn stricter<T: Ord>(capability: Option<T>, declared: Option<T>) -> Option<T> {
    match (capability, declared) {
        (Some(capability), Some(declared)) => Some(capability.min(declared)),
        (bound, None) | (None, bound) => bound,
    }
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroUsize;

    use dma_api::DmaConstraints;
    use rdif_block::BlkError;

    use super::narrowed_constraints;

    fn constraints(addr_mask: u64, align: usize) -> DmaConstraints {
        DmaConstraints {
            align,
            ..DmaConstraints::new(addr_mask)
        }
    }

    #[test]
    fn queue_limits_never_widen_the_bound_device_capability() {
        let capability = DmaConstraints {
            boundary: Some(65536),
            ..constraints(0xffff_ffff, 1024)
        };
        let declared = DmaConstraints {
            max_segment_size: Some(512),
            max_segments: Some(NonZeroUsize::MIN),
            ..constraints(u64::MAX, 512)
        };

        let narrowed = narrowed_constraints(capability, declared).unwrap();

        assert_eq!(narrowed.align, 1024);
        assert_eq!(narrowed.addr_mask, 0xffff_ffff);
        assert_eq!(narrowed.boundary, Some(65536));
        assert_eq!(narrowed.max_segment_size, Some(512));
        assert_eq!(narrowed.max_segments, Some(NonZeroUsize::MIN));
    }

    #[test]
    fn queue_limits_tighten_the_bound_device_capability() {
        let capability = DmaConstraints {
            boundary: Some(65536),
            ..constraints(u64::MAX, 512)
        };
        let declared = DmaConstraints {
            boundary: Some(4096),
            ..constraints(0xffff, 4096)
        };

        let narrowed = narrowed_constraints(capability, declared).unwrap();

        assert_eq!(narrowed.align, 4096);
        assert_eq!(narrowed.addr_mask, 0xffff);
        assert_eq!(narrowed.boundary, Some(4096));
    }

    #[test]
    fn illegal_alignments_and_boundaries_are_rejected() {
        let valid = constraints(u64::MAX, 512);
        let cases = [
            // Rust `Layout` and the DMA planner require a power-of-two
            // alignment from both sides on their own.
            (constraints(u64::MAX, 512), constraints(u64::MAX, 384)),
            (constraints(u64::MAX, 3), constraints(u64::MAX, 12)),
            (constraints(u64::MAX, 12), constraints(u64::MAX, 3)),
            (constraints(u64::MAX, 0), constraints(u64::MAX, 512)),
            (constraints(u64::MAX, 512), constraints(u64::MAX, 0)),
            // A legal smaller period must not hide an illegal larger one,
            // because addresses are still allowed to cross that period.
            (
                DmaConstraints {
                    boundary: Some(6000),
                    ..valid
                },
                DmaConstraints {
                    boundary: Some(4096),
                    ..valid
                },
            ),
            (
                DmaConstraints {
                    boundary: Some(4096),
                    ..valid
                },
                DmaConstraints {
                    boundary: Some(6000),
                    ..valid
                },
            ),
            (
                DmaConstraints {
                    boundary: Some(0),
                    ..valid
                },
                DmaConstraints {
                    boundary: Some(4096),
                    ..valid
                },
            ),
        ];
        for (capability, declared) in cases {
            assert_eq!(
                narrowed_constraints(capability, declared),
                Err(BlkError::InvalidRequest)
            );
        }
    }
}
