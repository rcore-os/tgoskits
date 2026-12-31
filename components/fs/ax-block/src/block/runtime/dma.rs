use alloc::vec::Vec;
use core::num::NonZeroUsize;

use dma_api::{
    CompletedDma, CpuDmaBuffer, DeviceDma, DmaAccessError, DmaConstraints, DmaDirection,
    PreparedDma,
};
use rdif_block::{BlkError, QueueLimits, TransferRuntimeCaps};

/// Target per-part buffer size for scatter-gather DMA on SG-capable queues.
const SG_PART_BYTES: usize = 16 * 1024;

struct SgPlan {
    part_len: usize,
    max_segments: NonZeroUsize,
    align: usize,
}

struct SgGeometry {
    max_segments: NonZeroUsize,
    unit: usize,
    cap: usize,
    aligned_cap: usize,
}

/// Computes the maximum single-request transfer size and segment count
/// that [`prepare_read`] and [`prepare_write`] can satisfy under the
/// intersection of `dma` and `limits`.
pub(super) fn transfer_caps(
    dma: &DeviceDma,
    limits: QueueLimits,
    max_bytes_limit: usize,
) -> Result<TransferRuntimeCaps, BlkError> {
    let constraints = narrow_queue_constraints(dma, limits)?;
    let max_segments = effective_max_segments(limits, constraints);
    if max_segments == 0 {
        return Err(BlkError::InvalidRequest);
    }
    if let Some(geometry) = sg_geometry(dma.page_size(), limits, constraints) {
        let max_transfer_bytes = geometry
            .aligned_cap
            .saturating_mul(geometry.max_segments.get())
            .min(max_bytes_limit);
        return Ok(TransferRuntimeCaps::new(
            max_transfer_bytes,
            geometry.max_segments.get(),
        ));
    }
    Ok(TransferRuntimeCaps::new(
        segment_cap(constraints).min(max_bytes_limit),
        1,
    ))
}

/// Computes the maximum single-segment transfer size that [`prepare_zero`]
/// can satisfy under the intersection of `dma` and `limits`.
#[cfg(feature = "write-zeroes")]
pub(super) fn single_segment_transfer_bytes(
    dma: &DeviceDma,
    limits: QueueLimits,
    max_bytes_limit: usize,
) -> Result<usize, BlkError> {
    let constraints = narrow_queue_constraints(dma, limits)?;
    if effective_max_segments(limits, constraints) == 0 {
        return Err(BlkError::InvalidRequest);
    }
    Ok(segment_cap(constraints).min(max_bytes_limit))
}

pub(super) fn prepare_read(
    dma: &DeviceDma,
    limits: QueueLimits,
    len: usize,
) -> Result<PreparedDma, BlkError> {
    let constraints = validate_and_narrow(dma, limits, len)?;
    if let Some(plan) = select_sg_plan(dma.page_size(), limits, constraints, len) {
        return prepare_scatter_read(dma, constraints, limits, len, plan);
    }
    allocate_single(dma, constraints, len, DmaDirection::FromDevice)
        .map(CpuDmaBuffer::prepare_for_device)
}

/// Creates an owned zero payload without copying from a second CPU buffer.
#[cfg(feature = "write-zeroes")]
pub(super) fn prepare_zero(
    dma: &DeviceDma,
    limits: QueueLimits,
    len: usize,
) -> Result<PreparedDma, BlkError> {
    let constraints = validate_and_narrow(dma, limits, len)?;
    allocate_single(dma, constraints, len, DmaDirection::ToDevice)
        .map(CpuDmaBuffer::prepare_for_device)
}

#[cfg(any(feature = "cache", axtest))]
pub(super) fn prepare_write(
    dma: &DeviceDma,
    limits: QueueLimits,
    source: &[u8],
) -> Result<PreparedDma, BlkError> {
    let constraints = validate_and_narrow(dma, limits, source.len())?;
    if let Some(plan) = select_sg_plan(dma.page_size(), limits, constraints, source.len()) {
        return prepare_scatter_write(dma, constraints, limits, source, plan);
    }
    let mut buffer = allocate_single(dma, constraints, source.len(), DmaDirection::ToDevice)?;
    buffer.copy_from_slice_cpu(source);
    Ok(buffer.prepare_for_device())
}

pub(super) fn complete_without_submit(data: Option<PreparedDma>) -> Option<CompletedDma> {
    data.map(PreparedDma::complete_without_device)
}

fn prepare_scatter_read(
    dma: &DeviceDma,
    constraints: DmaConstraints,
    limits: QueueLimits,
    len: usize,
    plan: SgPlan,
) -> Result<PreparedDma, BlkError> {
    let scoped = dma.with_constraints(DmaConstraints {
        align: plan.align,
        ..constraints
    });
    let buffers = allocate_scatter_buffers(
        &scoped,
        limits.dma_length_alignment,
        len,
        plan.part_len,
        plan.align,
        DmaDirection::FromDevice,
    )?;
    PreparedDma::prepare_scatter(
        &scoped,
        DmaDirection::FromDevice,
        buffers,
        plan.max_segments,
    )
    .map_err(|error| map_dma_access_error(error.into_parts().0))
}

#[cfg(any(feature = "cache", axtest))]
fn prepare_scatter_write(
    dma: &DeviceDma,
    constraints: DmaConstraints,
    limits: QueueLimits,
    source: &[u8],
    plan: SgPlan,
) -> Result<PreparedDma, BlkError> {
    let scoped = dma.with_constraints(DmaConstraints {
        align: plan.align,
        ..constraints
    });
    let mut buffers = allocate_scatter_buffers(
        &scoped,
        limits.dma_length_alignment,
        source.len(),
        plan.part_len,
        plan.align,
        DmaDirection::ToDevice,
    )?;
    let mut offset = 0;
    for buffer in &mut buffers {
        let len = buffer.len().get();
        buffer.copy_from_slice_cpu(&source[offset..offset + len]);
        offset += len;
    }
    PreparedDma::prepare_scatter(&scoped, DmaDirection::ToDevice, buffers, plan.max_segments)
        .map_err(|error| map_dma_access_error(error.into_parts().0))
}

/// Allocates part buffers from tail to head and reverses the vector before
/// filling logical payload order so ascending buddy allocations do not
/// silently coalesce into a single forward segment.
fn allocate_scatter_buffers(
    scoped: &DeviceDma,
    length_align: usize,
    total_len: usize,
    part_len: usize,
    align: usize,
    direction: DmaDirection,
) -> Result<Vec<CpuDmaBuffer>, BlkError> {
    let part_count = total_len.div_ceil(part_len);
    let mut buffers = Vec::new();
    buffers
        .try_reserve_exact(part_count)
        .map_err(|_| BlkError::NoMemory)?;
    let remainder = total_len % part_len;
    for index in (0..part_count).rev() {
        let len = if index + 1 == part_count && remainder != 0 {
            remainder
        } else {
            part_len
        };
        if len == 0 || !len.is_multiple_of(length_align) {
            return Err(BlkError::InvalidRequest);
        }
        let len_nz = NonZeroUsize::new(len).ok_or(BlkError::InvalidRequest)?;
        let buffer = CpuDmaBuffer::new_zero(
            scoped,
            len_nz,
            align.max(single_alloc_align(scoped.info().constraints(), len)?),
            direction,
        )
        .map_err(BlkError::from)?;
        buffers.push(buffer);
    }
    buffers.reverse();
    Ok(buffers)
}

fn select_sg_plan(
    page_size: usize,
    limits: QueueLimits,
    constraints: DmaConstraints,
    len: usize,
) -> Option<SgPlan> {
    let geometry = sg_geometry(page_size, limits, constraints)?;
    // Keep the inline single-segment fast path only when the transfer fits
    // within both the target part size and the device segment/boundary cap.
    if len <= SG_PART_BYTES && len <= geometry.cap {
        return None;
    }
    if len
        > geometry
            .aligned_cap
            .saturating_mul(geometry.max_segments.get())
    {
        return None;
    }

    let mut part_len = SG_PART_BYTES.min(geometry.cap);
    if part_len < geometry.unit {
        part_len = geometry.unit;
    } else {
        part_len -= part_len % geometry.unit;
    }
    if len.div_ceil(part_len) > geometry.max_segments.get() {
        part_len = len
            .div_ceil(geometry.max_segments.get())
            .next_multiple_of(geometry.unit);
    }
    if len <= part_len {
        return None;
    }
    Some(SgPlan {
        part_len,
        max_segments: geometry.max_segments,
        align: constraints.align.max(page_size),
    })
}

/// Requires `limits.dma_length_alignment > 0` (enforced by [`narrow_queue_constraints`]).
fn sg_geometry(
    page_size: usize,
    limits: QueueLimits,
    constraints: DmaConstraints,
) -> Option<SgGeometry> {
    if page_size == 0 || !page_size.is_power_of_two() {
        return None;
    }
    let max_segments = effective_max_segments(limits, constraints);
    if max_segments < 2 {
        return None;
    }
    let unit = page_size
        .max(constraints.align)
        .max(limits.dma_length_alignment);
    if !unit.is_power_of_two() || !unit.is_multiple_of(limits.dma_length_alignment) {
        return None;
    }
    let cap = segment_cap(constraints);
    if cap < unit {
        return None;
    }
    Some(SgGeometry {
        max_segments: NonZeroUsize::new(max_segments)?,
        unit,
        cap,
        aligned_cap: cap - (cap % unit),
    })
}

fn effective_max_segments(limits: QueueLimits, constraints: DmaConstraints) -> usize {
    match constraints.max_segments {
        Some(limit) => limits.max_segments.min(limit.get()),
        None => limits.max_segments,
    }
}

fn segment_cap(constraints: DmaConstraints) -> usize {
    constraints
        .max_segment_size
        .unwrap_or(usize::MAX)
        .min(constraints.boundary.unwrap_or(usize::MAX))
}

fn validate_and_narrow(
    dma: &DeviceDma,
    limits: QueueLimits,
    len: usize,
) -> Result<DmaConstraints, BlkError> {
    let constraints = narrow_queue_constraints(dma, limits)?;
    if len == 0 || !len.is_multiple_of(limits.dma_length_alignment) {
        return Err(BlkError::InvalidRequest);
    }
    Ok(constraints)
}

fn narrow_queue_constraints(
    dma: &DeviceDma,
    limits: QueueLimits,
) -> Result<DmaConstraints, BlkError> {
    let capability = dma.info();
    if capability.domain() != limits.dma.domain()
        || capability.coherency() != limits.dma.coherency()
    {
        return Err(BlkError::Io);
    }
    let constraints = narrowed_constraints(capability.constraints(), limits.dma.constraints())?;
    if limits.dma_length_alignment == 0 {
        return Err(BlkError::InvalidRequest);
    }
    Ok(constraints)
}

/// Allocates one device-visible buffer inside the capability of the queue that
/// will carry the request, narrowed by the limits that queue publishes.
///
/// The device capability owns the DMA domain, so a queue may only tighten what
/// it allows: its limits never rebuild a capability from metadata alone.
fn allocate_single(
    dma: &DeviceDma,
    constraints: DmaConstraints,
    len: usize,
    direction: DmaDirection,
) -> Result<CpuDmaBuffer, BlkError> {
    if len > segment_cap(constraints) {
        return Err(BlkError::InvalidRequest);
    }
    let align = single_alloc_align(constraints, len)?;
    CpuDmaBuffer::new_zero(
        &dma.with_constraints(constraints),
        NonZeroUsize::new(len).ok_or(BlkError::InvalidRequest)?,
        align,
        direction,
    )
    .map_err(BlkError::from)
}

/// Ensures a single segment cannot straddle a periodic boundary even when an
/// allocator honors only `layout.align()`. Requires `len > 0`.
fn single_alloc_align(constraints: DmaConstraints, len: usize) -> Result<usize, BlkError> {
    let Some(boundary) = constraints.boundary else {
        return Ok(constraints.align);
    };
    if len > boundary {
        return Err(BlkError::InvalidRequest);
    }
    Ok(constraints.align.max(len.next_power_of_two()))
}

fn map_dma_access_error(error: DmaAccessError) -> BlkError {
    match error {
        DmaAccessError::Dma(error) => BlkError::from(error),
        DmaAccessError::CoherencyMismatch
        | DmaAccessError::LengthOverflow
        | DmaAccessError::TooManySegments { .. }
        | DmaAccessError::WrongOwner
        | DmaAccessError::Direction { .. }
        | DmaAccessError::InvalidArgument(_) => BlkError::InvalidRequest,
        _ => BlkError::Io,
    }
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
    use core::{
        alloc::Layout,
        num::NonZeroUsize,
        ptr::NonNull,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use std::alloc::{alloc_zeroed, dealloc};

    use dma_api::{
        DeviceDma, DmaAllocHandle, DmaCoherency, DmaConstraints, DmaDeviceInfo, DmaDirection,
        DmaDomainId, DmaError, DmaMapHandle, DmaOp,
    };
    use rdif_block::{BlkError, QueueLimits, RequestFlags};

    use super::{narrowed_constraints, prepare_read};

    struct BumpTestDmaOp {
        next: AtomicUsize,
    }

    impl DmaOp for BumpTestDmaOp {
        fn page_size(&self) -> usize {
            4096
        }

        unsafe fn alloc_contiguous(
            &self,
            _constraints: DmaConstraints,
            layout: Layout,
        ) -> Option<DmaAllocHandle> {
            let cpu = NonNull::new(unsafe { alloc_zeroed(layout) })?;
            let addr = self.next.fetch_add(layout.size(), Ordering::Relaxed) as u64;
            Some(unsafe { DmaAllocHandle::new(cpu, cpu, addr.into(), layout) })
        }

        unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) {
            unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
        }

        unsafe fn alloc_coherent(
            &self,
            constraints: DmaConstraints,
            layout: Layout,
        ) -> Option<DmaAllocHandle> {
            unsafe { self.alloc_contiguous(constraints, layout) }
        }

        unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
            unsafe { self.dealloc_contiguous(handle) };
            Ok(())
        }

        unsafe fn map_streaming(
            &self,
            _constraints: DmaConstraints,
            addr: NonNull<u8>,
            size: NonZeroUsize,
            _direction: DmaDirection,
        ) -> Result<DmaMapHandle, DmaError> {
            let layout = Layout::from_size_align(size.get(), 1)?;
            Ok(unsafe { DmaMapHandle::new(addr, (addr.as_ptr() as u64).into(), layout, None) })
        }

        unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) {}
    }

    fn constraints(addr_mask: u64, align: usize) -> DmaConstraints {
        DmaConstraints {
            align,
            ..DmaConstraints::new(addr_mask)
        }
    }

    fn sg_limits(info: DmaDeviceInfo, max_segments: usize) -> QueueLimits {
        QueueLimits {
            dma: info,
            dma_length_alignment: 512,
            max_inflight: 4,
            max_submit_batch: 4,
            max_blocks_per_request: 256,
            max_write_zeroes_blocks: 0,
            max_segments,
            supported_flags: RequestFlags::NONE,
            supports_flush: true,
        }
    }

    #[test]
    fn large_read_uses_descending_multi_segment_dma_and_preserves_single_path() {
        static OP: BumpTestDmaOp = BumpTestDmaOp {
            next: AtomicUsize::new(0x10_0000),
        };
        let info = DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::NonCoherent,
            constraints(u64::MAX, 4096),
        );
        let dma = DeviceDma::new(info, &OP);

        let prepared = match prepare_read(&dma, sg_limits(info, 4), 64 * 1024) {
            Ok(prepared) => prepared,
            Err(error) => panic!("expected multi-segment read: {error:?}"),
        };
        assert_eq!(prepared.part_count(), 4);
        assert_eq!(prepared.segments().len(), 4);
        assert!(prepared.single_segment().is_none());
        assert!(
            prepared
                .segments()
                .windows(2)
                .all(|pair| pair[0].addr.as_u64() > pair[1].addr.as_u64())
        );

        let capped_info = info.with_constraints(DmaConstraints {
            max_segment_size: Some(4096),
            boundary: Some(4096),
            ..info.constraints()
        });
        let capped_dma = DeviceDma::new(capped_info, &OP);
        let capped = match prepare_read(&capped_dma, sg_limits(capped_info, 4), 8 * 1024) {
            Ok(prepared) => prepared,
            Err(error) => panic!("expected 2-segment capped read: {error:?}"),
        };
        assert_eq!(capped.segments().len(), 2);
        assert_eq!(capped.part_count(), 2);

        let single = match prepare_read(&dma, sg_limits(info, 1), 64 * 1024) {
            Ok(prepared) => prepared,
            Err(error) => panic!("expected single-segment fallback: {error:?}"),
        };
        assert_eq!(single.part_count(), 1);
        assert!(single.single_cpu_ptr().is_some());

        #[cfg(any(feature = "cache", axtest))]
        {
            let source = (0..64 * 1024)
                .map(|index| (index / 16384 + 1) as u8)
                .collect::<Vec<_>>();
            let prepared = match super::prepare_write(&dma, sg_limits(info, 4), &source) {
                Ok(prepared) => prepared,
                Err(error) => panic!("expected multi-segment write: {error:?}"),
            };
            assert_eq!(prepared.part_count(), 4);
            assert_eq!(prepared.segments().len(), 4);
            let mut readback = vec![0u8; source.len()];
            prepared
                .complete_without_device()
                .copy_to_slice_cpu(&mut readback);
            assert_eq!(readback, source);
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
