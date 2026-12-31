use alloc::{boxed::Box, vec, vec::Vec};
use core::{fmt, mem::ManuallyDrop, num::NonZeroUsize, ptr::NonNull};

use crate::{
    ContiguousArray, DeviceDma, DmaAccessError, DmaAddr, DmaCoherency, DmaConstraints,
    DmaDirection, DmaDomainId, DmaError,
};

/// One device-visible DMA segment owned by a prepared request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmaSegment {
    /// Device-visible starting address of this contiguous segment.
    pub addr: DmaAddr,
    /// Non-zero length of the segment in bytes.
    pub len: NonZeroUsize,
}

impl DmaSegment {
    /// Creates a contiguous DMA segment with a non-zero length.
    pub const fn new(addr: DmaAddr, len: NonZeroUsize) -> Self {
        Self { addr, len }
    }
}

/// Error returned when preparing multiple CPU-owned buffers as one transfer.
///
/// Every original [`CpuDmaBuffer`] is returned in logical order without
/// concatenating payloads or synchronizing any buffer for device access.
pub struct PrepareScatterError {
    error: DmaAccessError,
    buffers: Vec<CpuDmaBuffer>,
}

impl PrepareScatterError {
    fn new(error: DmaAccessError, buffers: Vec<CpuDmaBuffer>) -> Self {
        Self { error, buffers }
    }

    /// Returns the validation or resource error that rejected the request.
    pub fn error(&self) -> &DmaAccessError {
        &self.error
    }

    /// Borrows the original buffers in logical order.
    pub fn buffers(&self) -> &[CpuDmaBuffer] {
        &self.buffers
    }

    /// Consumes this error and returns all original buffers in logical order.
    pub fn into_buffers(self) -> Vec<CpuDmaBuffer> {
        self.buffers
    }

    /// Splits this error into its failure reason and all original buffers.
    pub fn into_parts(self) -> (DmaAccessError, Vec<CpuDmaBuffer>) {
        (self.error, self.buffers)
    }
}

impl fmt::Debug for PrepareScatterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrepareScatterError")
            .field("error", &self.error)
            .field("buffer_count", &self.buffers.len())
            .finish()
    }
}

impl fmt::Display for PrepareScatterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "failed to prepare scatter-gather DMA ({} buffers returned): {}",
            self.buffers.len(),
            self.error
        )
    }
}

impl core::error::Error for PrepareScatterError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// CPU-owned contiguous DMA buffer that can be prepared for one async request.
pub struct CpuDmaBuffer {
    backing: ContiguousArray<u8>,
}

impl CpuDmaBuffer {
    /// Allocates a zero-initialized contiguous byte buffer of `len` bytes.
    ///
    /// `align` is promoted to at least one byte. The resulting buffer is
    /// guaranteed to be non-empty and remains CPU-owned until
    /// [`Self::prepare_for_device`] or [`PreparedDma::prepare_scatter`] is
    /// called.
    pub fn new_zero(
        device: &DeviceDma,
        len: NonZeroUsize,
        align: usize,
        direction: DmaDirection,
    ) -> Result<Self, DmaError> {
        let backing =
            device.contiguous_array_zero_with_align(len.get(), align.max(1), direction)?;
        Ok(Self::from_contiguous(backing))
    }

    /// Wraps an existing non-empty contiguous byte array as a CPU-owned buffer.
    ///
    /// # Panics
    ///
    /// Panics when `backing` is empty.
    pub fn from_contiguous(backing: ContiguousArray<u8>) -> Self {
        assert!(
            !backing.is_empty(),
            "CpuDmaBuffer backing must be non-empty"
        );
        Self { backing }
    }

    /// Returns the buffer length in bytes.
    pub fn len(&self) -> NonZeroUsize {
        NonZeroUsize::new(self.backing.bytes_len())
            .expect("CpuDmaBuffer never owns zero-sized backing")
    }

    /// Always returns `false`; a `CpuDmaBuffer` cannot be empty.
    pub fn is_empty(&self) -> bool {
        false
    }

    /// Returns the transfer direction fixed for this buffer.
    pub const fn direction(&self) -> DmaDirection {
        self.backing.direction()
    }

    /// Returns the address domain of the bound DMA device.
    pub const fn domain_id(&self) -> DmaDomainId {
        self.backing.domain_id()
    }

    /// Returns the device's cache-coherency property.
    pub fn coherency(&self) -> DmaCoherency {
        self.backing.coherency()
    }

    /// Returns whether the retained backing belongs to the same DMA capability
    /// instance as `device`.
    pub fn belongs_to(&self, device: &DeviceDma) -> bool {
        self.backing.belongs_to(device)
    }

    /// Returns the CPU-visible base pointer.
    pub fn cpu_ptr(&self) -> NonNull<u8> {
        self.backing.as_ptr()
    }

    /// Returns the device-visible base address.
    pub fn dma_addr(&self) -> DmaAddr {
        self.backing.dma_addr()
    }

    /// Returns this buffer as one contiguous DMA segment.
    pub fn segment(&self) -> DmaSegment {
        DmaSegment::new(self.dma_addr(), self.len())
    }

    /// Borrows the buffer as a CPU-visible byte slice.
    pub fn as_slice_cpu(&self) -> &[u8] {
        self.backing.as_slice_cpu()
    }

    /// Borrows the buffer as a mutable CPU-visible byte slice.
    ///
    /// # Safety
    ///
    /// The caller must ensure no device can access this buffer while the
    /// returned mutable CPU slice is used.
    pub unsafe fn as_mut_slice_cpu(&mut self) -> &mut [u8] {
        unsafe { self.backing.as_mut_slice_cpu() }
    }

    /// Copies `src` into the leading bytes of the buffer on the CPU.
    ///
    /// # Panics
    ///
    /// Panics when `src` is longer than the buffer.
    pub fn copy_from_slice_cpu(&mut self, src: &[u8]) {
        self.backing.copy_from_slice_cpu(src);
    }

    /// Prepares the full buffer for device access using the inline single-segment
    /// path.
    pub fn prepare_for_device(self) -> PreparedDma {
        let segment = self.segment();
        let direction = self.direction();
        self.backing.prepare_for_device(0..self.backing.bytes_len());
        PreparedDma {
            inner: PreparedBacking::Single {
                buffer: self,
                segment,
                direction,
            },
        }
    }
}

/// DMA backing prepared for device access but not yet owned by hardware.
///
/// Single-segment contiguous requests stay inline without extra heap
/// allocation, while multi-segment or constraint-split requests retain every
/// underlying [`CpuDmaBuffer`] and the validated device-visible segment layout
/// in logical order.
pub struct PreparedDma {
    inner: PreparedBacking,
}

enum PreparedBacking {
    Single {
        buffer: CpuDmaBuffer,
        segment: DmaSegment,
        direction: DmaDirection,
    },
    Scatter(ScatterPrepared),
}

struct ScatterPrepared {
    parts: Box<[CpuDmaBuffer]>,
    segments: Box<[DmaSegment]>,
    len: NonZeroUsize,
    direction: DmaDirection,
    domain_id: DmaDomainId,
    coherency: DmaCoherency,
}

impl PreparedDma {
    /// Prepares a logical sequence of CPU-owned buffers as one transfer bound
    /// to `device` and `direction`.
    ///
    /// Every buffer's device scope, coherency, and access direction are checked
    /// before coalescing adjacent device-visible ranges and splitting any run
    /// that exceeds `device` segment limits. The final layout is checked with
    /// [`DeviceDma::validate_segments`]. On any error, every original buffer is
    /// returned intact in logical order and no buffer is synchronized for
    /// device access.
    pub fn prepare_scatter(
        device: &DeviceDma,
        direction: DmaDirection,
        mut buffers: Vec<CpuDmaBuffer>,
        max_segments: NonZeroUsize,
    ) -> Result<Self, PrepareScatterError> {
        if buffers.is_empty() {
            return Err(PrepareScatterError::new(
                DmaAccessError::InvalidArgument("scatter-gather DMA requires at least one buffer"),
                buffers,
            ));
        }

        let info = device.info();
        let effective = crate::narrow_constraints(
            info.constraints(),
            DmaConstraints::new(u64::MAX).with_max_segments(max_segments),
        );
        let total_len = match validate_scatter_buffers(device, direction, &buffers, effective) {
            Ok(len) => len,
            Err(error) => return Err(PrepareScatterError::new(error, buffers)),
        };

        // Keep the inline fast path when a single buffer already satisfies the
        // effective constraints as one segment.
        if buffers.len() == 1 {
            let segment = buffers[0].segment();
            match device.validate_segments(core::slice::from_ref(&segment), total_len, max_segments)
            {
                Ok(()) => {
                    let buffer = buffers
                        .pop()
                        .expect("single-buffer scatter input remains present");
                    buffer
                        .backing
                        .prepare_for_device(0..buffer.backing.bytes_len());
                    return Ok(Self {
                        inner: PreparedBacking::Single {
                            buffer,
                            segment,
                            direction,
                        },
                    });
                }
                Err(DmaAccessError::Dma(
                    DmaError::SegmentTooLarge { .. } | DmaError::BoundaryCross { .. },
                )) => {}
                Err(error) => return Err(PrepareScatterError::new(error, buffers)),
            }
        }

        let segments = match build_scatter_segments(&buffers, effective) {
            Ok(segments) => segments,
            Err(error) => return Err(PrepareScatterError::new(error, buffers)),
        };

        if let Err(error) = device.validate_segments(&segments, total_len, max_segments) {
            return Err(PrepareScatterError::new(error, buffers));
        }

        if buffers.len() == 1 && segments.len() == 1 {
            let buffer = buffers
                .pop()
                .expect("single-buffer scatter input remains present");
            let segment = segments[0];
            buffer
                .backing
                .prepare_for_device(0..buffer.backing.bytes_len());
            return Ok(Self {
                inner: PreparedBacking::Single {
                    buffer,
                    segment,
                    direction,
                },
            });
        }

        for buffer in &buffers {
            buffer
                .backing
                .prepare_for_device(0..buffer.backing.bytes_len());
        }

        Ok(Self {
            inner: PreparedBacking::Scatter(ScatterPrepared {
                parts: buffers.into_boxed_slice(),
                segments: segments.into_boxed_slice(),
                len: total_len,
                direction,
                domain_id: info.domain(),
                coherency: info.coherency(),
            }),
        })
    }

    /// Returns the total prepared transfer length in bytes.
    pub fn len(&self) -> NonZeroUsize {
        match &self.inner {
            PreparedBacking::Single { buffer, .. } => buffer.len(),
            PreparedBacking::Scatter(scatter) => scatter.len,
        }
    }

    /// Returns the transfer direction validated for this prepared backing.
    pub const fn direction(&self) -> DmaDirection {
        match &self.inner {
            PreparedBacking::Single { direction, .. } => *direction,
            PreparedBacking::Scatter(scatter) => scatter.direction,
        }
    }

    /// Returns the address domain of the bound DMA device.
    pub const fn domain_id(&self) -> DmaDomainId {
        match &self.inner {
            PreparedBacking::Single { buffer, .. } => buffer.domain_id(),
            PreparedBacking::Scatter(scatter) => scatter.domain_id,
        }
    }

    /// Returns the device's cache-coherency property.
    pub fn coherency(&self) -> DmaCoherency {
        match &self.inner {
            PreparedBacking::Single { buffer, .. } => buffer.coherency(),
            PreparedBacking::Scatter(scatter) => scatter.coherency,
        }
    }

    /// Returns whether every retained backing buffer belongs to the same DMA
    /// capability instance as `device`.
    ///
    /// This reads the owners carried through request preparation; it never
    /// mints a new capability from request metadata.
    pub fn belongs_to(&self, device: &DeviceDma) -> bool {
        match &self.inner {
            PreparedBacking::Single { buffer, .. } => buffer.belongs_to(device),
            PreparedBacking::Scatter(scatter) => {
                scatter.parts.iter().all(|part| part.belongs_to(device))
            }
        }
    }

    /// Returns all validated device-visible segments in logical transfer order.
    pub fn segments(&self) -> &[DmaSegment] {
        match &self.inner {
            PreparedBacking::Single { segment, .. } => core::slice::from_ref(segment),
            PreparedBacking::Scatter(scatter) => &scatter.segments,
        }
    }

    /// Returns the sole segment when this transfer fits in a single contiguous
    /// device-visible segment.
    pub fn single_segment(&self) -> Option<DmaSegment> {
        let segments = self.segments();
        (segments.len() == 1).then(|| segments[0])
    }

    /// Returns the sole device-visible address when this transfer fits in a
    /// single contiguous segment.
    pub fn single_dma_addr(&self) -> Option<DmaAddr> {
        self.single_segment().map(|segment| segment.addr)
    }

    /// Returns the CPU-visible base pointer only when this transfer is backed
    /// by a single contiguous buffer exposed as one segment.
    pub fn single_cpu_ptr(&self) -> Option<NonNull<u8>> {
        match &self.inner {
            PreparedBacking::Single { buffer, .. } => Some(buffer.cpu_ptr()),
            PreparedBacking::Scatter(_) => None,
        }
    }

    /// Returns the number of owned CPU backing buffers retained by this transfer.
    pub fn part_count(&self) -> usize {
        match &self.inner {
            PreparedBacking::Single { .. } => 1,
            PreparedBacking::Scatter(scatter) => scatter.parts.len(),
        }
    }

    /// Recovers the sole CPU-owned backing buffer without concatenation.
    ///
    /// Returns the original parts when multiple buffers are retained so
    /// ownership is never dropped or flattened.
    pub fn try_into_cpu_buffer(self) -> Result<CpuDmaBuffer, Vec<CpuDmaBuffer>> {
        match self.inner {
            PreparedBacking::Single { buffer, .. } => Ok(buffer),
            PreparedBacking::Scatter(scatter) if scatter.parts.len() == 1 => Ok(scatter
                .parts
                .into_vec()
                .pop()
                .expect("single scatter part remains present")),
            PreparedBacking::Scatter(scatter) => Err(scatter.parts.into_vec()),
        }
    }

    /// Returns all owned CPU backing buffers in logical order without
    /// concatenating payload bytes.
    pub fn into_cpu_buffers(self) -> Vec<CpuDmaBuffer> {
        match self.inner {
            PreparedBacking::Single { buffer, .. } => vec![buffer],
            PreparedBacking::Scatter(scatter) => scatter.parts.into_vec(),
        }
    }

    /// Returns backing for a request rejected before hardware submission.
    ///
    /// This is not request cancellation: callers may use it only while the
    /// prepared backing has never been transferred to device ownership.
    pub fn complete_without_device(self) -> CompletedDma {
        let direction = self.direction();
        let needs_cpu_sync = matches!(
            direction,
            DmaDirection::FromDevice | DmaDirection::Bidirectional
        );
        match self.inner {
            PreparedBacking::Single { buffer, .. } => {
                if needs_cpu_sync {
                    buffer
                        .backing
                        .complete_for_cpu(0..buffer.backing.bytes_len());
                }
                CompletedDma {
                    inner: CompletedBacking::Single { buffer, direction },
                }
            }
            PreparedBacking::Scatter(scatter) => {
                if needs_cpu_sync {
                    for part in &scatter.parts {
                        part.backing.complete_for_cpu(0..part.backing.bytes_len());
                    }
                }
                CompletedDma {
                    inner: CompletedBacking::Scatter {
                        parts: scatter.parts,
                        len: scatter.len,
                        direction,
                        domain_id: scatter.domain_id,
                    },
                }
            }
        }
    }

    /// Transfers the prepared backing into hardware-owned state.
    ///
    /// # Safety
    ///
    /// The caller must start hardware ownership using this prepared backing
    /// and later return it only after hardware is quiesced, or call
    /// [`InFlightDma::rollback_unpublished`] if no hardware descriptor or
    /// register could observe it.
    pub unsafe fn into_in_flight(self) -> InFlightDma {
        InFlightDma {
            prepared: ManuallyDrop::new(self),
        }
    }
}

/// DMA backing currently owned by a hardware request.
///
/// Dropping this object intentionally leaks every backing buffer as a
/// last-resort quarantine: safe callers must not observe memory reuse while
/// hardware could still be accessing any segment.
pub struct InFlightDma {
    prepared: ManuallyDrop<PreparedDma>,
}

impl InFlightDma {
    /// Returns the total buffer length in bytes.
    pub fn len(&self) -> NonZeroUsize {
        self.prepared.len()
    }

    /// Returns the transfer direction validated for this backing.
    pub fn direction(&self) -> DmaDirection {
        self.prepared.direction()
    }

    /// Returns the address domain of the bound DMA device.
    pub fn domain_id(&self) -> DmaDomainId {
        self.prepared.domain_id()
    }

    /// Returns the device's cache-coherency property.
    pub fn coherency(&self) -> DmaCoherency {
        self.prepared.coherency()
    }

    /// Returns all device-visible segments in logical transfer order.
    pub fn segments(&self) -> &[DmaSegment] {
        self.prepared.segments()
    }

    /// Returns the sole segment when this transfer fits in a single contiguous
    /// device-visible segment.
    pub fn single_segment(&self) -> Option<DmaSegment> {
        self.prepared.single_segment()
    }

    /// Returns the sole device-visible address when this transfer fits in a
    /// single contiguous segment.
    pub fn single_dma_addr(&self) -> Option<DmaAddr> {
        self.prepared.single_dma_addr()
    }

    /// Returns the number of owned backing buffers retained while in flight.
    pub fn part_count(&self) -> usize {
        self.prepared.part_count()
    }

    /// Restores prepared ownership when submission failed before any hardware
    /// descriptor or register could expose this backing.
    ///
    /// # Safety
    ///
    /// The caller must prove that the device never observed any segment of this
    /// backing as part of the aborted submission.
    pub unsafe fn rollback_unpublished(mut self) -> PreparedDma {
        // SAFETY: `ManuallyDrop` guarantees `self.prepared` is taken once and
        // never accessed or dropped again.
        unsafe { ManuallyDrop::take(&mut self.prepared) }
    }

    /// Returns every backing buffer to CPU ownership after hardware has been
    /// quiesced.
    ///
    /// # Safety
    ///
    /// The caller must have stopped DMA bus-master access and any command/data
    /// engine that can touch any segment of this in-flight backing.
    pub unsafe fn complete_after_quiesce(mut self) -> CompletedDma {
        // SAFETY: `ManuallyDrop` guarantees `self.prepared` is taken once and
        // never accessed or dropped again.
        let prepared = unsafe { ManuallyDrop::take(&mut self.prepared) };
        prepared.complete_without_device()
    }

    /// Moves all segments into explicit quarantine so none can be recycled.
    pub fn quarantine(mut self) -> QuarantinedDma {
        // SAFETY: `ManuallyDrop` transfers the sole live value into quarantine
        // without dropping or reusing any backing buffer.
        let prepared = unsafe { ManuallyDrop::take(&mut self.prepared) };
        QuarantinedDma {
            prepared: ManuallyDrop::new(prepared),
        }
    }
}

/// DMA backing completed by hardware and visible to the CPU again.
pub struct CompletedDma {
    inner: CompletedBacking,
}

enum CompletedBacking {
    Single {
        buffer: CpuDmaBuffer,
        direction: DmaDirection,
    },
    Scatter {
        parts: Box<[CpuDmaBuffer]>,
        len: NonZeroUsize,
        direction: DmaDirection,
        domain_id: DmaDomainId,
    },
}

impl CompletedDma {
    /// Returns the total completed buffer length in bytes.
    pub fn len(&self) -> NonZeroUsize {
        match &self.inner {
            CompletedBacking::Single { buffer, .. } => buffer.len(),
            CompletedBacking::Scatter { len, .. } => *len,
        }
    }

    /// Returns the transfer direction validated for this backing.
    pub const fn direction(&self) -> DmaDirection {
        match &self.inner {
            CompletedBacking::Single { direction, .. } => *direction,
            CompletedBacking::Scatter { direction, .. } => *direction,
        }
    }

    /// Returns the address domain of the bound DMA device.
    pub const fn domain_id(&self) -> DmaDomainId {
        match &self.inner {
            CompletedBacking::Single { buffer, .. } => buffer.domain_id(),
            CompletedBacking::Scatter { domain_id, .. } => *domain_id,
        }
    }

    /// Returns the number of owned CPU backing buffers retained by this result.
    pub fn part_count(&self) -> usize {
        match &self.inner {
            CompletedBacking::Single { .. } => 1,
            CompletedBacking::Scatter { parts, .. } => parts.len(),
        }
    }

    /// Copies the leading `dst.len()` bytes in logical order into `dst` without
    /// allocating a concatenated staging buffer.
    ///
    /// # Panics
    ///
    /// Panics when `dst` is longer than the completed buffer.
    pub fn copy_to_slice_cpu(&self, dst: &mut [u8]) {
        assert!(
            dst.len() <= self.len().get(),
            "destination slice exceeds completed DMA buffer"
        );
        match &self.inner {
            CompletedBacking::Single { buffer, .. } => {
                buffer
                    .backing
                    .read_with_cpu(dst.len(), |src| dst.copy_from_slice(src));
            }
            CompletedBacking::Scatter { parts, .. } => {
                let mut offset = 0usize;
                for part in parts {
                    let remaining = dst.len() - offset;
                    if remaining == 0 {
                        break;
                    }
                    let take = remaining.min(part.backing.bytes_len());
                    part.backing.read_with_cpu(take, |src| {
                        dst[offset..offset + take].copy_from_slice(src);
                    });
                    offset += take;
                }
            }
        }
    }

    /// Recovers the sole CPU-owned backing buffer without concatenation.
    ///
    /// Returns the original parts when multiple buffers are retained so
    /// ownership is never dropped or flattened.
    pub fn try_into_cpu_buffer(self) -> Result<CpuDmaBuffer, Vec<CpuDmaBuffer>> {
        match self.inner {
            CompletedBacking::Single { buffer, .. } => Ok(buffer),
            CompletedBacking::Scatter { parts, .. } if parts.len() == 1 => Ok(parts
                .into_vec()
                .pop()
                .expect("single completed scatter part remains present")),
            CompletedBacking::Scatter { parts, .. } => Err(parts.into_vec()),
        }
    }

    /// Returns all owned CPU backing buffers in logical order without
    /// concatenating payload bytes.
    pub fn into_cpu_buffers(self) -> Vec<CpuDmaBuffer> {
        match self.inner {
            CompletedBacking::Single { buffer, .. } => vec![buffer],
            CompletedBacking::Scatter { parts, .. } => parts.into_vec(),
        }
    }
}

/// DMA backing that cannot yet be safely recycled.
///
/// This type deliberately has no accessor to recover any CPU buffer. Dropping
/// it leaks every retained backing buffer, preserving the safety invariant.
pub struct QuarantinedDma {
    prepared: ManuallyDrop<PreparedDma>,
}

impl QuarantinedDma {
    /// Returns the total quarantined byte length for accounting.
    pub fn len(&self) -> NonZeroUsize {
        self.prepared.len()
    }

    /// Returns the address domain of the quarantined backing.
    pub fn domain_id(&self) -> DmaDomainId {
        self.prepared.domain_id()
    }

    /// Returns the number of quarantined CPU backing buffers.
    pub fn part_count(&self) -> usize {
        self.prepared.part_count()
    }

    /// Returns the number of quarantined device-visible segments.
    pub fn segment_count(&self) -> usize {
        self.prepared.segments().len()
    }
}

fn validate_scatter_buffers(
    device: &DeviceDma,
    direction: DmaDirection,
    buffers: &[CpuDmaBuffer],
    effective: DmaConstraints,
) -> Result<NonZeroUsize, DmaAccessError> {
    if effective.boundary == Some(0) {
        return Err(DmaAccessError::InvalidArgument(
            "DMA segment boundary must be non-zero",
        ));
    }
    let info = device.info();
    let reachability = DmaConstraints::new(effective.max_dma_addr);
    let mut total = 0usize;
    for buffer in buffers {
        if !buffer.belongs_to(device) || buffer.domain_id() != info.domain() {
            return Err(DmaAccessError::WrongOwner);
        }
        if buffer.coherency() != info.coherency() {
            return Err(DmaAccessError::CoherencyMismatch);
        }
        if !buffer_allows_direction(buffer.direction(), direction) {
            return Err(DmaAccessError::Direction {
                allowed: buffer.direction(),
                requested: direction,
            });
        }
        crate::check_dma_range(buffer.dma_addr(), buffer.len().get(), reachability)?;
        total = total
            .checked_add(buffer.len().get())
            .ok_or(DmaAccessError::LengthOverflow)?;
    }
    NonZeroUsize::new(total).ok_or_else(|| DmaError::ZeroSizedBuffer.into())
}

fn buffer_allows_direction(allowed: DmaDirection, requested: DmaDirection) -> bool {
    allowed == requested || allowed == DmaDirection::Bidirectional
}

fn build_scatter_segments(
    buffers: &[CpuDmaBuffer],
    effective: DmaConstraints,
) -> Result<Vec<DmaSegment>, DmaAccessError> {
    let align = crate::dma_alignment(effective.align, 1)?;
    let mut output = Vec::new();
    let mut pending: Option<DmaSegment> = None;
    for buffer in buffers {
        let segment = buffer.segment();
        if let Some(previous) = pending.take() {
            if previous.addr.checked_add(previous.len.get() as u64) == Some(segment.addr) {
                let joined = previous
                    .len
                    .checked_add(segment.len.get())
                    .ok_or(DmaAccessError::LengthOverflow)?;
                pending = Some(DmaSegment::new(previous.addr, joined));
                continue;
            }
            emit_scatter_segments(&mut output, previous, effective, align)?;
        }
        pending = Some(segment);
    }
    if let Some(last) = pending {
        emit_scatter_segments(&mut output, last, effective, align)?;
    }
    Ok(output)
}

fn emit_scatter_segments(
    output: &mut Vec<DmaSegment>,
    run: DmaSegment,
    limits: DmaConstraints,
    align: usize,
) -> Result<(), DmaAccessError> {
    let mut addr = run.addr;
    let mut left = run.len.get();
    crate::check_dma_align(addr, align)?;
    loop {
        if let Some(max) = limits.max_segments
            && output.len() >= max.get()
        {
            return Err(DmaAccessError::TooManySegments {
                actual: output.len() + 1,
                max: max.get(),
            });
        }
        let mut take = left.min(limits.max_segment_size.unwrap_or(usize::MAX));
        if let Some(boundary) = limits.boundary {
            let period = boundary as u64;
            let room = period - (addr.as_u64() % period);
            take = take.min(usize::try_from(room).unwrap_or(usize::MAX));
        }
        if take < left {
            // Non-final pieces must leave the following segment start aligned.
            take -= take % align;
        }
        let len = NonZeroUsize::new(take).ok_or(DmaAccessError::InvalidArgument(
            "no aligned split satisfies the DMA segment limits",
        ))?;
        output.try_reserve(1).map_err(|_| DmaError::NoMemory)?;
        output.push(DmaSegment::new(addr, len));
        left -= take;
        if left == 0 {
            return Ok(());
        }
        addr = addr
            .checked_add(take as u64)
            .ok_or(DmaAccessError::LengthOverflow)?;
    }
}
