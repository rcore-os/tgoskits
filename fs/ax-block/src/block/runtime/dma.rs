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
    if let Some(boundary) = constraints.boundary
        && !boundary.is_power_of_two()
    {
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
/// queue declares. Every field takes the stricter value, so a queue can never
/// widen the address space, alignment or segment layout of its device.
fn narrowed_constraints(
    capability: DmaConstraints,
    declared: DmaConstraints,
) -> Result<DmaConstraints, BlkError> {
    if capability.align == 0 || declared.align == 0 {
        return Err(BlkError::InvalidRequest);
    }
    let align = if capability.align.is_multiple_of(declared.align) {
        capability.align
    } else if declared.align.is_multiple_of(capability.align) {
        declared.align
    } else {
        // No alignment can satisfy both declarations.
        return Err(BlkError::InvalidRequest);
    };
    Ok(DmaConstraints {
        // A mask names the address bits a device can reach, so the shared set
        // is the subset described by both masks.
        addr_mask: capability.addr_mask & declared.addr_mask,
        align,
        boundary: stricter(capability.boundary, declared.boundary),
        max_segment_size: stricter(capability.max_segment_size, declared.max_segment_size),
        max_segments: stricter(capability.max_segments, declared.max_segments),
    })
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
            boundary: Some(4096),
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
        assert_eq!(narrowed.boundary, Some(4096));
        assert_eq!(narrowed.max_segment_size, Some(512));
        assert_eq!(narrowed.max_segments, Some(NonZeroUsize::MIN));
    }

    #[test]
    fn queue_limits_tighten_the_bound_device_capability() {
        let capability = constraints(u64::MAX, 512);
        let declared = DmaConstraints {
            boundary: Some(65536),
            ..constraints(0xffff, 4096)
        };

        let narrowed = narrowed_constraints(capability, declared).unwrap();

        assert_eq!(narrowed.align, 4096);
        assert_eq!(narrowed.addr_mask, 0xffff);
        assert_eq!(narrowed.boundary, Some(65536));
    }

    #[test]
    fn incompatible_alignments_are_rejected() {
        for (capability, declared) in [
            (constraints(u64::MAX, 512), constraints(u64::MAX, 384)),
            (constraints(u64::MAX, 0), constraints(u64::MAX, 512)),
            (constraints(u64::MAX, 512), constraints(u64::MAX, 0)),
        ] {
            assert_eq!(
                narrowed_constraints(capability, declared),
                Err(BlkError::InvalidRequest)
            );
        }
    }
}
