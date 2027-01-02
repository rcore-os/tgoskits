use alloc::{boxed::Box, collections::VecDeque};
use core::num::NonZeroUsize;

use dma_api::{CompletedDma, DeviceDma, DmaDirection, DmaSegment, PreparedDma};

use crate::{BlkError, DeviceInfo, QueueInfo, QueueLimits};

/// Queue-local key for one live transport request.
///
/// The queue may reuse this key after terminal completion, even while the
/// caller retains the previous CompletedRequest and its independently owned DMA.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequestId(usize);

impl RequestId {
    /// Creates a queue-local request identifier from its raw value.
    pub const fn new(id: usize) -> Self {
        Self(id)
    }
}

impl From<RequestId> for usize {
    fn from(value: RequestId) -> Self {
        value.0
    }
}

/// Operation performed by a block request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestOp {
    /// Reads logical blocks from the device into the request's DMA buffer.
    Read,
    /// Writes the request's DMA buffer to logical blocks on the device.
    Write,
    /// Initializes an addressed range to zero without a DMA payload.
    /// Successful completion guarantees that subsequent reads return zeroes.
    /// This operation does not imply a cache flush or FUA durability.
    WriteZeroes,
    /// Flushes previously issued writes from volatile cache to stable media.
    /// The request carries no block range or DMA payload.
    Flush,
}

/// Bit flags controlling ordering, durability, and runtime admission of a
/// block request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestFlags(u32);

impl RequestFlags {
    /// No request flags.
    pub const NONE: Self = Self(0);
    /// Force unit access: data must reach stable media before completion.
    pub const FUA: Self = Self(1 << 0);
    /// Flush previously issued writes before executing this request.
    pub const PREFLUSH: Self = Self(1 << 1);
    /// Runtime channel admission hint; never forwarded as a hardware bit.
    pub const NOWAIT: Self = Self(1 << 2);
    /// Bitmask of every flag defined by this interface.
    pub const ALL_KNOWN: Self =
        Self(Self::FUA.bits() | Self::PREFLUSH.bits() | Self::NOWAIT.bits());

    /// Returns the raw flag bits.
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Returns `true` when no flag is set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns `true` when every flag in `other` is set in `self`.
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Returns `true` when any flag in `other` is also set in `self`.
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    /// Returns the flags in `self` that are absent from `supported`.
    pub const fn unsupported_by(self, supported: Self) -> Self {
        Self(self.0 & !supported.0)
    }

    /// Returns a copy of `self` with every flag in `removed` cleared.
    pub const fn without(self, removed: Self) -> Self {
        Self(self.0 & !removed.0)
    }
}

impl core::ops::BitOr for RequestFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl core::ops::BitOrAssign for RequestFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl Default for RequestFlags {
    fn default() -> Self {
        Self::NONE
    }
}

/// Block request whose operation and optional DMA backing move to one queue.
pub struct OwnedRequest {
    /// Operation to perform.
    pub op: RequestOp,
    /// Starting logical block address.
    pub lba: u64,
    /// Number of logical blocks addressed by the operation; zero for flush.
    pub block_count: u32,
    /// Prepared DMA buffer for data transfers, absent for payload-free
    /// operations.
    pub data: Option<PreparedDma>,
    /// Request flags and runtime admission hints.
    pub flags: RequestFlags,
}

impl OwnedRequest {
    /// Returns the prepared DMA buffer length in bytes, or zero when no buffer
    /// is attached.
    pub fn data_len(&self) -> usize {
        self.data.as_ref().map_or(0, |data| data.len().get())
    }

    /// Whether this operation transfers a DMA payload (read or write).
    /// Range mutations without DMA still participate in runtime flush ordering.
    pub fn is_data_op(&self) -> bool {
        matches!(self.op, RequestOp::Read | RequestOp::Write)
    }
}

/// Ordered requests whose DMA ownership may be transferred as one hardware
/// submission batch.
///
/// A driver removes requests from the front only after it has established
/// queue ownership for them. Requests left in the batch remain owned by the
/// runtime and may be retried without reconstruction.
pub struct OwnedRequestBatch {
    requests: VecDeque<OwnedRequest>,
}

impl OwnedRequestBatch {
    /// Creates an empty request batch with space for `capacity` requests.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            requests: VecDeque::with_capacity(capacity),
        }
    }

    /// Returns the number of requests still owned by this batch.
    pub fn len(&self) -> usize {
        self.requests.len()
    }

    /// Returns whether the batch owns no requests.
    pub fn is_empty(&self) -> bool {
        self.requests.is_empty()
    }

    /// Borrows the next request without transferring ownership.
    pub fn front(&self) -> Option<&OwnedRequest> {
        self.requests.front()
    }

    /// Iterates over requests without changing ownership.
    pub fn iter(&self) -> impl Iterator<Item = &OwnedRequest> {
        self.requests.iter()
    }

    /// Iterates over requests while they remain owned by the batch.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut OwnedRequest> {
        self.requests.iter_mut()
    }

    /// Transfers the next request out of the batch.
    ///
    /// Drivers must call this only after all validation and queue-resource
    /// reservation needed to accept that request have succeeded.
    pub fn pop_front(&mut self) -> Option<OwnedRequest> {
        self.requests.pop_front()
    }

    /// Transfers the last runtime-owned request out of the batch.
    ///
    /// The block runtime uses this to restore an unaccepted suffix ahead of
    /// older retry work without allocating another batch container. Drivers
    /// should normally consume only from the front.
    pub fn pop_back(&mut self) -> Option<OwnedRequest> {
        self.requests.pop_back()
    }

    /// Restores a request before every request still owned by the batch.
    ///
    /// This is intended for driver rollback before hardware ownership has been
    /// established.
    pub fn push_front(&mut self, request: OwnedRequest) {
        self.requests.push_front(request);
    }

    /// Appends a runtime-owned request to the batch.
    pub fn push_back(&mut self, request: OwnedRequest) {
        self.requests.push_back(request);
    }
}

impl FromIterator<OwnedRequest> for OwnedRequestBatch {
    fn from_iter<T: IntoIterator<Item = OwnedRequest>>(iter: T) -> Self {
        Self {
            requests: iter.into_iter().collect(),
        }
    }
}

impl IntoIterator for OwnedRequestBatch {
    type Item = OwnedRequest;
    type IntoIter = alloc::collections::vec_deque::IntoIter<OwnedRequest>;

    fn into_iter(self) -> Self::IntoIter {
        self.requests.into_iter()
    }
}

/// Submit-side failure that returns request and DMA ownership.
pub struct SubmitError {
    /// Error returned while accepting the request.
    pub error: BlkError,
    request: Box<OwnedRequest>,
}

impl SubmitError {
    /// Creates a submission error while preserving `request` and its DMA
    /// ownership.
    pub fn new(error: BlkError, request: OwnedRequest) -> Self {
        Self {
            error,
            request: Box::new(request),
        }
    }

    /// Consumes the error and returns the unaccepted request.
    pub fn into_request(self) -> OwnedRequest {
        *self.request
    }

    /// Borrows the unaccepted request.
    pub fn request(&self) -> &OwnedRequest {
        &self.request
    }
}

/// Batch admission failure that returns every unsubmitted request.
pub struct BatchSubmitError {
    /// Error returned while admitting the batch.
    pub error: BlkError,
    batch: OwnedRequestBatch,
}

impl BatchSubmitError {
    /// Creates an error while preserving request and DMA ownership.
    pub fn new(error: BlkError, batch: OwnedRequestBatch) -> Self {
        Self { error, batch }
    }

    /// Returns every request to the caller in its original order.
    pub fn into_batch(self) -> OwnedRequestBatch {
        self.batch
    }

    /// Borrows the requests returned to the caller.
    pub fn batch(&self) -> &OwnedRequestBatch {
        &self.batch
    }
}

/// One terminal result after hardware has relinquished DMA ownership.
pub struct CompletedRequest {
    /// Queue-local identifier of the completed request.
    pub id: RequestId,
    /// Terminal completion status of the request.
    pub result: Result<(), BlkError>,
    /// Returned DMA ownership for data operations, absent for payload-free
    /// operations.
    pub data: Option<CompletedDma>,
}

impl CompletedRequest {
    /// Creates a completed request from its identifier, result, and returned DMA.
    pub const fn new(
        id: RequestId,
        result: Result<(), BlkError>,
        data: Option<CompletedDma>,
    ) -> Self {
        Self { id, result, data }
    }
}

/// Validates one request against the queue that would accept it.
///
/// `dma` is the capability returned by
/// [`HardwareQueue::dma`](crate::HardwareQueue::dma). Besides the flag,
/// capacity and shape checks, a request carrying backing from a different DMA
/// capability is rejected with [`BlkError::InvalidRequest`] even when its
/// `DeviceInfo` and constraints are identical. Rejection never transfers
/// ownership: the request and its backing stay with the caller.
///
/// # Errors
///
/// Returns [`BlkError::InvalidRequest`] for malformed or unknown flags or for
/// backing from another DMA capability, [`BlkError::NotSupported`] for
/// unsupported flags or operations, and [`BlkError::InvalidBlockIndex`] for
/// invalid block ranges.
pub fn validate_owned_request(
    info: QueueInfo,
    dma: &DeviceDma,
    request: &OwnedRequest,
) -> Result<(), BlkError> {
    validate_request_flags(info, request.flags)?;
    validate_owned_request_shape(info.device, info.limits, request)?;
    if let Some(data) = request.data.as_ref() {
        // Verify every backing part's device scope and direction before
        // checking segment geometry against the queue capability.
        if !data.belongs_to(dma) || !request_direction_matches(request.op, data.direction()) {
            return Err(BlkError::InvalidRequest);
        }
        let max_segments = NonZeroUsize::new(effective_max_segments(info.limits))
            .ok_or(BlkError::InvalidRequest)?;
        dma.validate_segments(data.segments(), data.len(), max_segments)
            .map_err(|_| BlkError::InvalidRequest)?;
    }
    Ok(())
}

/// Validates the request range, capacity and payload shape.
///
/// This is the pure geometry check used for diagnostics and unit tests. It
/// cannot see which capability produced the request backing, so it must not be
/// the final admission test before a queue takes ownership; use
/// [`validate_owned_request`] for that.
pub fn validate_owned_request_shape(
    info: DeviceInfo,
    limits: QueueLimits,
    request: &OwnedRequest,
) -> Result<(), BlkError> {
    match request.op {
        RequestOp::Read | RequestOp::Write => {
            if request.op == RequestOp::Write && info.read_only {
                return Err(BlkError::NotSupported);
            }
            if request.block_count == 0
                || request.block_count > limits.max_blocks_per_request
                || request.lba >= info.num_blocks
                || request
                    .lba
                    .checked_add(u64::from(request.block_count))
                    .is_none_or(|end| end > info.num_blocks)
            {
                return Err(BlkError::InvalidBlockIndex(request.lba));
            }
            let expected = usize::try_from(request.block_count)
                .ok()
                .and_then(|blocks| blocks.checked_mul(info.logical_block_size))
                .ok_or(BlkError::InvalidRequest)?;
            if request.data_len() != expected {
                return Err(BlkError::InvalidRequest);
            }
            let data = request.data.as_ref().ok_or(BlkError::InvalidRequest)?;
            let segments = data.segments();
            let dma = limits.dma;
            let max_segments = effective_max_segments(limits);
            if segments.is_empty()
                || segments.len() > max_segments
                || data.domain_id() != dma.domain()
                || data.coherency() != dma.coherency()
                || segments
                    .iter()
                    .any(|segment| !dma_segment_matches_limits(*segment, limits))
            {
                return Err(BlkError::InvalidRequest);
            }
        }
        RequestOp::Flush => {
            if request.block_count != 0 || request.data.is_some() {
                return Err(BlkError::InvalidRequest);
            }
            if !limits.supports_flush {
                return Err(BlkError::NotSupported);
            }
        }
        RequestOp::WriteZeroes => {
            if request.data.is_some() {
                return Err(BlkError::InvalidRequest);
            }
            if info.read_only || limits.max_write_zeroes_blocks == 0 {
                return Err(BlkError::NotSupported);
            }
            if !request
                .flags
                .unsupported_by(RequestFlags::NOWAIT)
                .is_empty()
            {
                return Err(BlkError::NotSupported);
            }
            if request.block_count == 0
                || request.block_count > limits.max_write_zeroes_blocks
                || request.lba >= info.num_blocks
                || request
                    .lba
                    .checked_add(u64::from(request.block_count))
                    .is_none_or(|end| end > info.num_blocks)
            {
                return Err(BlkError::InvalidBlockIndex(request.lba));
            }
        }
    }
    Ok(())
}

fn dma_segment_matches_limits(segment: DmaSegment, limits: QueueLimits) -> bool {
    let constraints = limits.dma.constraints();
    if constraints.align == 0
        || limits.dma_length_alignment == 0
        || !segment
            .len
            .get()
            .is_multiple_of(limits.dma_length_alignment)
        || constraints
            .boundary
            .is_some_and(|boundary| !boundary.is_power_of_two())
    {
        return false;
    }
    constraints.validate_segment(segment).is_ok()
}

fn validate_request_flags(info: QueueInfo, flags: RequestFlags) -> Result<(), BlkError> {
    if !flags.unsupported_by(RequestFlags::ALL_KNOWN).is_empty() {
        return Err(BlkError::InvalidRequest);
    }
    // NOWAIT is consumed by the bounded runtime channel.
    if !flags
        .unsupported_by(info.limits.supported_flags | RequestFlags::NOWAIT)
        .is_empty()
    {
        return Err(BlkError::NotSupported);
    }
    if flags.intersects(RequestFlags::PREFLUSH) && !info.limits.supports_flush {
        return Err(BlkError::NotSupported);
    }
    Ok(())
}

fn effective_max_segments(limits: QueueLimits) -> usize {
    match limits.dma.constraints().max_segments {
        Some(limit) => limits.max_segments.min(limit.get()),
        None => limits.max_segments,
    }
}

fn request_direction_matches(op: RequestOp, direction: DmaDirection) -> bool {
    match op {
        RequestOp::Read => matches!(
            direction,
            DmaDirection::FromDevice | DmaDirection::Bidirectional
        ),
        RequestOp::Write => matches!(
            direction,
            DmaDirection::ToDevice | DmaDirection::Bidirectional
        ),
        RequestOp::Flush | RequestOp::WriteZeroes => false,
    }
}

#[cfg(test)]
mod tests {
    use alloc::alloc::{alloc_zeroed, dealloc};
    use core::{alloc::Layout, num::NonZeroUsize, ptr::NonNull};

    use dma_api::{
        CacheOps, DmaAddr, DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache, DmaConstraints,
        DmaDirection, DmaError, DmaMapHandle, DmaStreaming, PreparedDma,
    };

    use super::*;

    fn dma_info(
        coherency: dma_api::DmaCoherency,
        constraints: DmaConstraints,
    ) -> dma_api::DmaDeviceInfo {
        dma_api::DmaDeviceInfo::new(dma_api::DmaDomainId::Direct, coherency, constraints)
    }

    fn queue_limits(coherency: dma_api::DmaCoherency) -> QueueLimits {
        QueueLimits::simple(512, dma_info(coherency, DmaConstraints::new(u64::MAX)))
    }

    fn queue_limits_with(constraints: DmaConstraints) -> QueueLimits {
        let dma = dma_info(dma_api::DmaCoherency::NonCoherent, constraints);
        QueueLimits {
            dma,
            ..QueueLimits::simple(512, dma)
        }
    }

    struct TestDma {
        addr: u64,
    }

    unsafe impl DmaAllocation for TestDma {
        fn page_size(&self) -> usize {
            4096
        }

        unsafe fn alloc_contiguous(
            &self,
            _constraints: DmaConstraints,
            layout: Layout,
        ) -> Result<DmaAllocHandle, DmaError> {
            let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or(DmaError::NoMemory)?;
            Ok(unsafe { DmaAllocHandle::new(ptr, ptr, DmaAddr::from(self.addr), layout) })
        }

        unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
            unsafe {
                dealloc(handle.as_ptr().as_ptr(), handle.layout());
            }
            Ok(())
        }

        unsafe fn alloc_coherent(
            &self,
            _constraints: DmaConstraints,
            _layout: Layout,
        ) -> Result<DmaAllocHandle, DmaError> {
            Err(DmaError::NoMemory)
        }

        unsafe fn dealloc_coherent(&self, _handle: DmaAllocHandle) -> Result<(), DmaError> {
            Ok(())
        }
    }

    unsafe impl DmaStreaming for TestDma {
        unsafe fn map_streaming(
            &self,
            _constraints: DmaConstraints,
            _addr: NonNull<u8>,
            _size: NonZeroUsize,
            _direction: DmaDirection,
        ) -> Result<DmaMapHandle, DmaError> {
            Err(DmaError::NoMemory)
        }

        unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) -> Result<(), DmaError> {
            Ok(())
        }
    }

    impl DmaBinding for TestDma {}

    impl DmaCache for TestDma {
        fn cache_ops(&self) -> Option<&dyn CacheOps> {
            Some(self)
        }
    }

    impl CacheOps for TestDma {
        unsafe fn flush(&self, _addr: NonNull<u8>, _size: usize) {}

        unsafe fn invalidate(&self, _addr: NonNull<u8>, _size: usize) {}
    }

    fn prepared(addr: u64, len: usize) -> PreparedDma {
        let dma = Box::leak(Box::new(TestDma { addr }));
        let device = dma_api::DeviceDma::new(
            dma_api::DmaDeviceInfo::new(
                dma_api::DmaDomainId::Direct,
                dma_api::DmaCoherency::NonCoherent,
                dma_api::DmaConstraints::new(u64::MAX),
            ),
            dma,
        );
        dma_api::CpuDmaBuffer::new_zero(
            &device,
            NonZeroUsize::new(len).unwrap(),
            1,
            DmaDirection::ToDevice,
        )
        .unwrap()
        .prepare_for_device()
    }

    fn request_with(addr: u64, len: usize) -> OwnedRequest {
        OwnedRequest {
            op: RequestOp::Write,
            lba: 0,
            block_count: (len / 512) as u32,
            data: Some(prepared(addr, len)),
            flags: RequestFlags::NONE,
        }
    }

    fn info_with(limits: QueueLimits) -> QueueInfo {
        QueueInfo {
            id: 0,
            device: DeviceInfo::new(128, 512),
            limits,
        }
    }

    /// Creates one queue-side capability for metadata-only admission tests.
    fn test_capability() -> dma_api::DeviceDma {
        static OP: TestDma = TestDma { addr: 0x1000 };
        dma_api::DeviceDma::new(
            dma_info(
                dma_api::DmaCoherency::NonCoherent,
                DmaConstraints::new(u64::MAX),
            ),
            &OP,
        )
    }

    #[test]
    fn request_shape_checks_inclusive_dma_address_limit() {
        // The inclusive limit is not a bitmask: 0x1000 is below 0x2fff.
        let limits = queue_limits_with(DmaConstraints::new(0x2fff).with_align(512));
        assert_eq!(
            validate_owned_request_shape(
                info_with(limits).device,
                limits,
                &request_with(0x1000, 512)
            ),
            Ok(())
        );
        let limits = queue_limits_with(
            DmaConstraints::new(0xffff)
                .with_align(512)
                .with_max_segment_size(512),
        );
        assert_eq!(
            validate_owned_request_shape(
                info_with(limits).device,
                limits,
                &request_with(0x1_0000, 512),
            ),
            Err(BlkError::InvalidRequest)
        );
    }

    #[test]
    fn request_shape_rejects_dma_range_tail_outside_mask() {
        let limits = queue_limits_with(
            DmaConstraints::new(0xffff)
                .with_align(1)
                .with_max_segment_size(512),
        );
        assert_eq!(
            validate_owned_request_shape(
                info_with(limits).device,
                limits,
                &request_with(0xff00, 512),
            ),
            Err(BlkError::InvalidRequest)
        );
    }

    #[test]
    fn request_shape_rejects_unaligned_dma_address() {
        let limits = queue_limits(dma_api::DmaCoherency::NonCoherent);
        assert_eq!(
            validate_owned_request_shape(
                info_with(limits).device,
                limits,
                &request_with(0x1100, 512),
            ),
            Err(BlkError::InvalidRequest)
        );
    }

    #[test]
    fn request_shape_rejects_dma_prepared_for_different_coherency() {
        let limits = queue_limits(dma_api::DmaCoherency::Coherent);

        assert_eq!(
            validate_owned_request_shape(
                info_with(limits).device,
                limits,
                &request_with(0x1000, 512),
            ),
            Err(BlkError::InvalidRequest)
        );
    }

    #[test]
    fn request_shape_rejects_unaligned_dma_length() {
        let limits = QueueLimits {
            dma: dma_info(
                dma_api::DmaCoherency::NonCoherent,
                DmaConstraints::new(u64::MAX)
                    .with_align(1)
                    .with_max_segment_size(1024),
            ),
            dma_length_alignment: 1024,
            max_blocks_per_request: 2,
            ..queue_limits(dma_api::DmaCoherency::NonCoherent)
        };
        assert_eq!(
            validate_owned_request_shape(
                info_with(limits).device,
                limits,
                &request_with(0x1000, 512),
            ),
            Err(BlkError::InvalidRequest)
        );
    }

    #[test]
    fn request_shape_rejects_segment_boundary_crossing() {
        let limits = QueueLimits {
            dma: dma_info(
                dma_api::DmaCoherency::NonCoherent,
                DmaConstraints::new(u64::MAX)
                    .with_align(1)
                    .with_boundary(4096)
                    .with_max_segment_size(1024),
            ),
            max_blocks_per_request: 2,
            ..queue_limits(dma_api::DmaCoherency::NonCoherent)
        };
        assert_eq!(
            validate_owned_request_shape(
                info_with(limits).device,
                limits,
                &request_with(0x0e00, 1024),
            ),
            Err(BlkError::InvalidRequest)
        );
    }

    #[test]
    fn request_shape_rejects_segment_larger_than_hardware_limit() {
        let limits = QueueLimits {
            dma: dma_info(
                dma_api::DmaCoherency::NonCoherent,
                DmaConstraints::new(u64::MAX)
                    .with_align(512)
                    .with_max_segment_size(512),
            ),
            max_blocks_per_request: 2,
            ..queue_limits(dma_api::DmaCoherency::NonCoherent)
        };
        assert_eq!(
            validate_owned_request_shape(
                info_with(limits).device,
                limits,
                &request_with(0x1000, 1024),
            ),
            Err(BlkError::InvalidRequest)
        );
    }

    #[test]
    fn request_shape_rejects_invalid_write_and_zero_mutations() {
        let limits = queue_limits(dma_api::DmaCoherency::NonCoherent);
        let mut info = info_with(limits);
        info.device.read_only = true;

        assert_eq!(
            validate_owned_request_shape(info.device, limits, &request_with(0x1000, 512),),
            Err(BlkError::NotSupported)
        );

        let limits = QueueLimits {
            max_write_zeroes_blocks: 1,
            ..limits
        };
        let mut zero = request_with(0x1000, 512);
        zero.op = RequestOp::WriteZeroes;
        assert_eq!(
            validate_owned_request_shape(DeviceInfo::new(128, 512), limits, &zero),
            Err(BlkError::InvalidRequest),
            "zeroing must reject a DMA payload even when the range is valid"
        );
        zero.data = None;
        assert_eq!(
            validate_owned_request_shape(info.device, limits, &zero),
            Err(BlkError::NotSupported)
        );
    }

    #[test]
    fn request_shape_accepts_2040_blocks_and_rejects_2041() {
        const BLOCK_SIZE: usize = 512;
        const MAX_BLOCKS: u32 = 2040;

        let max_len = MAX_BLOCKS as usize * BLOCK_SIZE;
        let dma = dma_info(
            dma_api::DmaCoherency::NonCoherent,
            DmaConstraints::new(u64::MAX)
                .with_align(BLOCK_SIZE)
                .with_max_segment_size(max_len + BLOCK_SIZE),
        );
        let limits = QueueLimits {
            dma,
            max_blocks_per_request: MAX_BLOCKS,
            max_segments: 1,
            ..QueueLimits::simple(BLOCK_SIZE, dma)
        };
        let info = DeviceInfo::new(4096, BLOCK_SIZE);

        assert_eq!(
            validate_owned_request_shape(info, limits, &request_with(0x1000, max_len)),
            Ok(())
        );
        assert_eq!(
            validate_owned_request_shape(info, limits, &request_with(0x1000, max_len + BLOCK_SIZE),),
            Err(BlkError::InvalidBlockIndex(0))
        );
    }

    #[test]
    fn request_validation_rejects_unknown_flags() {
        let limits = queue_limits(dma_api::DmaCoherency::NonCoherent);
        let request = OwnedRequest {
            op: RequestOp::Flush,
            lba: 0,
            block_count: 0,
            data: None,
            flags: RequestFlags(1 << 24),
        };

        assert_eq!(
            validate_owned_request(info_with(limits), &test_capability(), &request),
            Err(BlkError::InvalidRequest)
        );
    }

    #[test]
    fn request_validation_rejects_backing_from_another_capability() {
        static BACKEND: TestDma = TestDma { addr: 0x1000 };
        let limits = queue_limits(dma_api::DmaCoherency::NonCoherent);
        let queue_info = info_with(limits);
        let device = dma_api::DeviceDma::new(
            dma_info(
                dma_api::DmaCoherency::NonCoherent,
                DmaConstraints::new(u64::MAX),
            ),
            &BACKEND,
        );
        let request = OwnedRequest {
            op: RequestOp::Write,
            lba: 0,
            block_count: 1,
            data: Some(
                dma_api::CpuDmaBuffer::new_zero(
                    &device,
                    NonZeroUsize::new(512).unwrap(),
                    1,
                    DmaDirection::ToDevice,
                )
                .unwrap()
                .prepare_for_device(),
            ),
            flags: RequestFlags::NONE,
        };

        assert_eq!(
            validate_owned_request(queue_info, &device, &request),
            Ok(())
        );
        assert_eq!(
            validate_owned_request(queue_info, &device.clone(), &request),
            Ok(()),
            "a clone of the owning capability keeps the device scope"
        );
        assert_eq!(
            validate_owned_request(
                queue_info,
                &device.with_constraints(DmaConstraints::new(u64::MAX).with_align(512)),
                &request,
            ),
            Ok(()),
            "a narrowed capability keeps the device scope"
        );

        // Identical metadata and the same backend, but a freshly minted scope.
        let other_device = dma_api::DeviceDma::new(device.info(), &BACKEND);
        assert_eq!(
            validate_owned_request(queue_info, &other_device, &request),
            Err(BlkError::InvalidRequest)
        );
        assert!(
            request.data.is_some(),
            "rejection leaves the request and its backing with the caller"
        );

        let flush = OwnedRequest {
            op: RequestOp::Flush,
            lba: 0,
            block_count: 0,
            data: None,
            flags: RequestFlags::NONE,
        };
        assert_eq!(
            validate_owned_request(
                info_with(QueueLimits {
                    supports_flush: true,
                    ..limits
                }),
                &other_device,
                &flush,
            ),
            Ok(()),
            "operations without a DMA payload keep their original semantics"
        );
    }

    struct MultiAddrDma {
        addrs: [u64; 2],
        next: core::sync::atomic::AtomicUsize,
    }

    unsafe impl DmaAllocation for MultiAddrDma {
        fn page_size(&self) -> usize {
            4096
        }

        unsafe fn alloc_contiguous(
            &self,
            _constraints: DmaConstraints,
            layout: Layout,
        ) -> Result<DmaAllocHandle, DmaError> {
            let idx = self
                .next
                .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            let addr = *self.addrs.get(idx).ok_or(DmaError::NoMemory)?;
            let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or(DmaError::NoMemory)?;
            Ok(unsafe { DmaAllocHandle::new(ptr, ptr, DmaAddr::from(addr), layout) })
        }

        unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
            unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
            Ok(())
        }

        unsafe fn alloc_coherent(
            &self,
            _constraints: DmaConstraints,
            _layout: Layout,
        ) -> Result<DmaAllocHandle, DmaError> {
            Err(DmaError::NoMemory)
        }

        unsafe fn dealloc_coherent(&self, _handle: DmaAllocHandle) -> Result<(), DmaError> {
            Ok(())
        }
    }

    unsafe impl DmaStreaming for MultiAddrDma {
        unsafe fn map_streaming(
            &self,
            _constraints: DmaConstraints,
            _addr: NonNull<u8>,
            _size: NonZeroUsize,
            _direction: DmaDirection,
        ) -> Result<DmaMapHandle, DmaError> {
            Err(DmaError::NoMemory)
        }

        unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) -> Result<(), DmaError> {
            Ok(())
        }
    }

    impl DmaBinding for MultiAddrDma {}

    impl DmaCache for MultiAddrDma {
        fn cache_ops(&self) -> Option<&dyn CacheOps> {
            Some(self)
        }
    }

    impl CacheOps for MultiAddrDma {
        unsafe fn flush(&self, _addr: NonNull<u8>, _size: usize) {}

        unsafe fn invalidate(&self, _addr: NonNull<u8>, _size: usize) {}
    }

    #[test]
    fn request_validation_checks_multi_segment_limits_and_direction() {
        static SG_OP: MultiAddrDma = MultiAddrDma {
            addrs: [0x9000, 0x2000],
            next: core::sync::atomic::AtomicUsize::new(0),
        };
        let device = dma_api::DeviceDma::new(
            dma_info(
                dma_api::DmaCoherency::NonCoherent,
                DmaConstraints::new(u64::MAX).with_align(512),
            ),
            &SG_OP,
        );
        let seg_a = dma_api::CpuDmaBuffer::new_zero(
            &device,
            NonZeroUsize::new(512).unwrap(),
            512,
            DmaDirection::ToDevice,
        )
        .unwrap();
        let seg_b = dma_api::CpuDmaBuffer::new_zero(
            &device,
            NonZeroUsize::new(512).unwrap(),
            512,
            DmaDirection::ToDevice,
        )
        .unwrap();
        let prepared = PreparedDma::prepare_scatter(
            &device,
            DmaDirection::ToDevice,
            alloc::vec![seg_a, seg_b],
            NonZeroUsize::new(2).unwrap(),
        )
        .unwrap();
        assert_eq!(prepared.segments().len(), 2);

        let sg_limits = QueueLimits {
            dma: device.info(),
            max_blocks_per_request: 2,
            max_segments: 2,
            ..queue_limits(dma_api::DmaCoherency::NonCoherent)
        };
        let mut request = OwnedRequest {
            op: RequestOp::Write,
            lba: 0,
            block_count: 2,
            data: Some(prepared),
            flags: RequestFlags::NONE,
        };
        assert_eq!(
            validate_owned_request(info_with(sg_limits), &device, &request),
            Ok(())
        );

        let single_limits = QueueLimits {
            max_segments: 1,
            ..sg_limits
        };
        assert_eq!(
            validate_owned_request(info_with(single_limits), &device, &request),
            Err(BlkError::InvalidRequest)
        );

        // Capability-level max_segments=1 must reject even when QueueLimits allows 2.
        let narrowed = device.with_constraints(
            device
                .info()
                .constraints()
                .with_max_segments(NonZeroUsize::MIN),
        );
        assert_eq!(
            validate_owned_request(info_with(sg_limits), &narrowed, &request),
            Err(BlkError::InvalidRequest)
        );

        request.op = RequestOp::Read;
        assert_eq!(
            validate_owned_request(info_with(sg_limits), &device, &request),
            Err(BlkError::InvalidRequest)
        );
        assert_eq!(
            request.data.as_ref().unwrap().segments().len(),
            2,
            "rejection keeps the multi-segment backing with the caller"
        );
    }
}
