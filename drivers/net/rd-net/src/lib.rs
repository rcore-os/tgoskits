#![no_std]

extern crate alloc;

use alloc::{boxed::Box, collections::BTreeSet, vec::Vec};
use core::alloc::Layout;

use dma_api::{ContiguousBufferPool, DeviceDma, DmaDirection};
pub use rdif_eth::*;

fn other_error(message: &'static str) -> NetError {
    NetError::Other(Box::new(KError::Unknown(message)))
}

/// DMA allocation pool shared with one queue ownership pipeline.
#[derive(Clone)]
pub struct NetBufferPool {
    pool: ContiguousBufferPool,
    buffer_size: usize,
}

impl NetBufferPool {
    fn new(pool: ContiguousBufferPool, buffer_size: usize) -> Self {
        Self { pool, buffer_size }
    }

    /// Allocates a move-only token with the requested logical length.
    pub fn allocate(&self, len: usize) -> Result<DmaBuffer, NetError> {
        if len > self.buffer_size {
            return Err(NetError::InvalidParts);
        }
        let buffer = self.pool.alloc()?;
        DmaBuffer::new(buffer, len).map_err(|_| NetError::InvalidParts)
    }

    /// Returns the allocation size of every token in this pool.
    pub const fn buffer_size(&self) -> usize {
        self.buffer_size
    }
}

/// Runtime-owned TX hardware queue.
pub struct TxQueue {
    queue: Box<dyn ITxQueue>,
    config: QueueConfig,
}

impl TxQueue {
    fn new(queue: Box<dyn ITxQueue>) -> Self {
        let config = queue.config();
        Self { queue, config }
    }

    /// Returns the device-local queue identifier.
    pub fn id(&self) -> NetQueueId {
        self.queue.id()
    }

    /// Returns the hardware queue capacity.
    pub fn capacity(&self) -> usize {
        self.config.ring_size.saturating_sub(1)
    }

    /// Returns transport checksums this queue can calculate.
    pub fn checksum_capabilities(&self) -> TxChecksumCapabilities {
        self.queue.checksum_capabilities()
    }

    /// Transfers one prepared token to the device.
    pub fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        buffer.prepare_for_device();
        self.queue.submit(buffer)
    }

    /// Transfers one prepared token with checksum and notification options.
    pub fn submit_with_options(
        &mut self,
        buffer: DmaBuffer,
        options: TxSubmitOptions,
    ) -> Result<(), SubmitError> {
        buffer.prepare_for_device();
        self.queue.submit_with_options(buffer, options)
    }

    /// Makes all deferred submissions visible to the device.
    pub fn flush(&mut self) {
        self.queue.flush();
    }

    /// Reclaims one completed token from the device.
    pub fn reclaim(&mut self) -> Option<DmaBuffer> {
        self.queue.reclaim()
    }
}

/// Runtime-owned RX hardware queue and its refill pool.
pub struct RxQueue {
    queue: Box<dyn IRxQueue>,
    pool: NetBufferPool,
    config: QueueConfig,
    posted: usize,
    rx_prefix_len: usize,
}

impl RxQueue {
    fn new(queue: Box<dyn IRxQueue>, pool: NetBufferPool) -> Self {
        let config = queue.config();
        let rx_prefix_len = queue.rx_prefix_len();
        Self {
            queue,
            pool,
            config,
            posted: 0,
            rx_prefix_len,
        }
    }

    /// Returns the device-local queue identifier.
    pub fn id(&self) -> NetQueueId {
        self.queue.id()
    }

    /// Returns the number of buffers the queue can own concurrently.
    pub fn capacity(&self) -> usize {
        self.config.ring_size.saturating_sub(1)
    }

    /// Allocates one queue-compatible token for replacement-before-delivery.
    pub fn allocate_replacement(&self) -> Result<DmaBuffer, NetError> {
        self.pool.allocate(self.config.buf_size)
    }

    /// Posts fresh buffers up to `budget` or until the queue reaches capacity.
    pub fn initial_refill(&mut self, budget: usize) -> Result<usize, NetError> {
        if budget == 0 || self.posted >= self.capacity() {
            return Ok(0);
        }
        self.begin_refill();
        let mut submitted = 0;
        let result = loop {
            if submitted >= budget || self.posted >= self.capacity() {
                break Ok(submitted);
            }
            let buffer = match self.pool.allocate(self.config.buf_size) {
                Ok(buffer) => buffer,
                Err(error) => break Err(error),
            };
            if let Err(error) = self.submit(buffer) {
                let (_, reason) = error.into_parts();
                break Err(reason);
            }
            submitted += 1;
        };
        self.flush();
        result
    }

    /// Returns one completed packet, synchronizes its device-written bytes for
    /// the CPU, and removes any configured receive prefix.
    pub fn reclaim(&mut self) -> Option<RxCompletion> {
        let completion = self.queue.reclaim()?;
        self.posted = self
            .posted
            .checked_sub(1)
            .expect("RX driver reclaimed more buffers than were posted");
        if self.rx_prefix_len == 0 {
            // A corrupted descriptor may report a length beyond both the queue
            // contract and its actual allocation. Synchronize only memory the
            // token owns, while preserving the raw length for the protocol owner
            // to reject and recycle deterministically.
            let sync_len = completion
                .packet_len
                .min(self.config.buf_size)
                .min(completion.buffer.capacity());
            completion.buffer.complete_for_cpu(sync_len);
            return Some(completion);
        }

        Some(complete_prefixed_rx(completion, self.rx_prefix_len))
    }

    /// Recycles a protocol-consumed token back to the device.
    pub fn recycle(&mut self, mut buffer: DmaBuffer) -> Result<(), SubmitError> {
        if let Err(error) = buffer.set_len(self.config.buf_size) {
            return Err(SubmitError::new(buffer, error));
        }
        self.submit(buffer)
    }

    /// Starts one bounded receive-refill batch whose notifications are merged
    /// until [`flush`](Self::flush).
    pub fn begin_refill(&mut self) {
        self.queue.begin_refill();
    }

    /// Emits the merged receive notification for the current refill batch.
    pub fn flush(&mut self) {
        self.queue.flush();
    }

    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        buffer.prepare_for_device();
        self.queue.submit(buffer)?;
        self.posted += 1;
        Ok(())
    }

    /// Returns the number of tokens currently owned by hardware.
    pub const fn posted(&self) -> usize {
        self.posted
    }
}

fn complete_prefixed_rx(mut completion: RxCompletion, prefix_len: usize) -> RxCompletion {
    let capacity = completion.buffer.capacity();
    let received_len = completion.packet_len;
    let sync_len = received_len.min(capacity);

    // Complete the device-to-CPU transition for the complete device-written
    // range before inspecting or moving the prefix and payload.
    if sync_len > 0 {
        completion.buffer.complete_for_cpu(sync_len);
    }

    // Preserve an oversized device-written length so the protocol owner rejects
    // and recycles the token instead of reading outside the allocation.
    if received_len > capacity {
        return completion;
    }
    if received_len < prefix_len {
        completion.packet_len = 0;
        return completion;
    }

    let packet_len = received_len - prefix_len;
    if packet_len > 0 {
        if completion.buffer.set_len(capacity).is_err() {
            completion.packet_len = 0;
            return completion;
        }
        completion.buffer.write_with_cpu(|bytes| {
            bytes.copy_within(prefix_len..received_len, 0);
        });
    }
    completion.packet_len = packet_len;
    completion
}

/// Prepared task-context ownership for one driver poll group.
pub struct PreparedNetPollGroup {
    /// Stable driver group identifier.
    pub id: NetPollGroupId,
    /// Exclusive TX queue.
    pub tx: TxQueue,
    /// Exclusive RX queue.
    pub rx: RxQueue,
    /// TX allocation pool used by the protocol owner.
    pub tx_pool: NetBufferPool,
    /// Task-context mask/rearm endpoint.
    pub irq_control: Box<dyn NetPollIrqControl>,
    /// Optional one-shot initialization executed by the fixed owner CPU.
    pub owner_startup: Option<Box<dyn NetOwnerStartup>>,
    /// Move-only hard IRQ endpoints.
    pub irq_endpoints: Vec<NetHardIrqEndpoint>,
}

/// A portable device after its complete object has been consumed and its DMA
/// pools have been allocated, but before workers or IRQs are started.
pub struct PreparedNetDevice {
    /// Static device information.
    pub info: NetDeviceInfo,
    /// Exclusive general control endpoint.
    pub control: Box<dyn NetControlEndpoint>,
    /// Optional exclusive wireless control endpoint.
    pub wifi_control: Option<Box<dyn WifiControl>>,
    /// Every prepared poll group.
    pub poll_groups: Vec<PreparedNetPollGroup>,
}

/// Consumes a portable device into independently owned queue/control parts and
/// allocates every queue's DMA pool. No device IRQ is armed by this function.
pub fn prepare_device(
    device: Box<dyn NetDevice>,
    device_dma: DeviceDma,
) -> Result<PreparedNetDevice, NetError> {
    let parts = device.into_parts()?;
    if let Err(error) = validate_parts(&parts) {
        // `into_parts` may already have exposed descriptor memory to the
        // device. No owner CPU exists yet, so retain the complete device
        // backing instead of running lifecycle control from an arbitrary CPU.
        core::mem::forget(parts);
        return Err(error);
    }

    let mut pools = Vec::with_capacity(parts.poll_groups.len());
    for group in &parts.poll_groups {
        let tx_config = group.queues.tx.config();
        let rx_config = group.queues.rx.config();
        let tx_pool = match make_pool(&device_dma, tx_config, DmaDirection::ToDevice) {
            Ok(pool) => pool,
            Err(error) => {
                core::mem::forget(parts);
                return Err(error);
            }
        };
        let rx_pool = match make_pool(&device_dma, rx_config, DmaDirection::FromDevice) {
            Ok(pool) => pool,
            Err(error) => {
                core::mem::forget(parts);
                return Err(error);
            }
        };
        pools.push((tx_pool, rx_pool));
    }

    let NetDeviceParts {
        info,
        control,
        wifi_control,
        poll_groups: raw_poll_groups,
    } = parts;

    let mut poll_groups = Vec::with_capacity(raw_poll_groups.len());
    for (group, (tx_pool, rx_pool)) in raw_poll_groups.into_iter().zip(pools) {
        poll_groups.push(PreparedNetPollGroup {
            id: group.id,
            tx: TxQueue::new(group.queues.tx),
            rx: RxQueue::new(group.queues.rx, rx_pool),
            tx_pool,
            irq_control: group.irq_control,
            owner_startup: group.owner_startup,
            irq_endpoints: group.irq_endpoints,
        });
    }

    Ok(PreparedNetDevice {
        info,
        control,
        wifi_control,
        poll_groups,
    })
}

fn validate_parts(parts: &NetDeviceParts) -> Result<(), NetError> {
    if parts.poll_groups.is_empty() {
        return Err(NetError::InvalidParts);
    }

    let mut group_ids = BTreeSet::new();
    let mut queue_ids = BTreeSet::new();
    for group in &parts.poll_groups {
        if !group_ids.insert(group.id) || group.irq_endpoints.is_empty() {
            return Err(NetError::InvalidParts);
        }
        if !queue_ids.insert((true, group.queues.tx.id()))
            || !queue_ids.insert((false, group.queues.rx.id()))
        {
            return Err(NetError::InvalidParts);
        }
        if group.queues.tx.config().ring_size < 2 || group.queues.rx.config().ring_size < 2 {
            return Err(NetError::InvalidParts);
        }
    }
    Ok(())
}

fn make_pool(
    device_dma: &DeviceDma,
    config: QueueConfig,
    direction: DmaDirection,
) -> Result<NetBufferPool, NetError> {
    let layout = Layout::from_size_align(config.buf_size, config.align.max(1))
        .map_err(|_| other_error("invalid queue DMA layout"))?;
    let dma = queue_dma(device_dma, config);
    let pool = dma.contiguous_buffer_pool(layout, direction, config.ring_size);
    Ok(NetBufferPool::new(pool, config.buf_size))
}

fn queue_dma(device_dma: &DeviceDma, config: QueueConfig) -> DeviceDma {
    let mut constraints = device_dma.info().constraints();
    constraints.addr_mask = constraints.addr_mask.min(config.dma_mask);
    device_dma.with_constraints(constraints)
}

#[cfg(test)]
mod tests {
    // DMA pool locks use the same provider as the kernel integration.
    extern crate ax_runtime as _;
    extern crate std;
    use alloc::{
        alloc::{alloc_zeroed, dealloc},
        collections::VecDeque,
        vec::Vec,
    };
    use core::{num::NonZeroUsize, ptr::NonNull};
    use std::sync::{Arc, Mutex};

    use dma_api::{DmaAllocHandle, DmaConstraints, DmaError, DmaMapHandle};

    use super::*;

    struct TestDma;

    impl TestDma {
        unsafe fn allocate(layout: Layout) -> Option<DmaAllocHandle> {
            let ptr = NonNull::new(unsafe { alloc_zeroed(layout) })?;
            Some(unsafe {
                DmaAllocHandle::new(ptr, ptr, (ptr.as_ptr() as usize as u64).into(), layout)
            })
        }
    }

    impl dma_api::DmaOp for TestDma {
        fn page_size(&self) -> usize {
            4096
        }

        unsafe fn alloc_contiguous(
            &self,
            _constraints: DmaConstraints,
            layout: Layout,
        ) -> Option<DmaAllocHandle> {
            unsafe { Self::allocate(layout) }
        }

        unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) {
            unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
        }

        unsafe fn alloc_coherent(
            &self,
            _constraints: DmaConstraints,
            layout: Layout,
        ) -> Option<DmaAllocHandle> {
            unsafe { Self::allocate(layout) }
        }

        unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
            unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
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
            Ok(unsafe {
                DmaMapHandle::new(addr, (addr.as_ptr() as usize as u64).into(), layout, None)
            })
        }

        unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) {}
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum DmaSync {
        Clean(usize),
        Invalidate(usize),
    }

    struct RecordingDma {
        syncs: Arc<Mutex<Vec<DmaSync>>>,
    }

    impl dma_api::DmaOp for RecordingDma {
        fn page_size(&self) -> usize {
            4096
        }

        unsafe fn alloc_contiguous(
            &self,
            _constraints: DmaConstraints,
            layout: Layout,
        ) -> Option<DmaAllocHandle> {
            unsafe { TestDma::allocate(layout) }
        }

        unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) {
            unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
        }

        unsafe fn alloc_coherent(
            &self,
            _constraints: DmaConstraints,
            layout: Layout,
        ) -> Option<DmaAllocHandle> {
            unsafe { TestDma::allocate(layout) }
        }

        unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
            unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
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
            Ok(unsafe {
                DmaMapHandle::new(addr, (addr.as_ptr() as usize as u64).into(), layout, None)
            })
        }

        unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) {}

        fn flush(&self, _addr: NonNull<u8>, size: usize) {
            self.syncs.lock().unwrap().push(DmaSync::Clean(size));
        }

        fn invalidate(&self, _addr: NonNull<u8>, size: usize) {
            self.syncs.lock().unwrap().push(DmaSync::Invalidate(size));
        }
    }

    #[derive(Debug, Default, Eq, PartialEq)]
    struct RxNotifyTrace {
        batches: usize,
        batch_submissions: usize,
        immediate_submissions: usize,
        flushes: usize,
    }

    struct NotifyRxQueue {
        trace: Arc<Mutex<RxNotifyTrace>>,
        refuse_after: Option<usize>,
        buffers: Vec<DmaBuffer>,
        in_batch: bool,
    }

    struct PlainTxQueue;

    impl ITxQueue for PlainTxQueue {
        fn id(&self) -> NetQueueId {
            NetQueueId::new(0)
        }

        fn config(&self) -> QueueConfig {
            QueueConfig {
                dma_mask: u64::MAX,
                align: 64,
                buf_size: 256,
                ring_size: 2,
            }
        }

        fn submit(&mut self, _buffer: DmaBuffer) -> Result<(), SubmitError> {
            panic!("a checksum request must not fall through to plain submit")
        }

        fn reclaim(&mut self) -> Option<DmaBuffer> {
            None
        }
    }

    impl IRxQueue for NotifyRxQueue {
        fn id(&self) -> NetQueueId {
            NetQueueId::new(0)
        }

        fn config(&self) -> QueueConfig {
            QueueConfig {
                dma_mask: u64::MAX,
                align: 64,
                buf_size: 256,
                ring_size: 4,
            }
        }

        fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
            let mut trace = self.trace.lock().unwrap();
            let submission = trace.batch_submissions + trace.immediate_submissions + 1;
            if self.in_batch {
                trace.batch_submissions += 1;
            } else {
                trace.immediate_submissions += 1;
            }
            if self.refuse_after.is_some_and(|limit| submission > limit) {
                return Err(SubmitError::new(buffer, NetError::Retry));
            }
            self.buffers.push(buffer);
            Ok(())
        }

        fn begin_refill(&mut self) {
            self.in_batch = true;
            self.trace.lock().unwrap().batches += 1;
        }

        fn flush(&mut self) {
            self.in_batch = false;
            self.trace.lock().unwrap().flushes += 1;
        }

        fn reclaim(&mut self) -> Option<RxCompletion> {
            Some(RxCompletion {
                buffer: self.buffers.pop()?,
                packet_len: 0,
            })
        }
    }

    struct ScriptedRxQueue {
        buffers: VecDeque<DmaBuffer>,
        packet_lengths: VecDeque<usize>,
    }

    impl IRxQueue for ScriptedRxQueue {
        fn id(&self) -> NetQueueId {
            NetQueueId::new(0)
        }

        fn config(&self) -> QueueConfig {
            QueueConfig {
                dma_mask: u64::MAX,
                align: 64,
                buf_size: 256,
                ring_size: 3,
            }
        }

        fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
            self.buffers.push_back(buffer);
            Ok(())
        }

        fn reclaim(&mut self) -> Option<RxCompletion> {
            Some(RxCompletion {
                buffer: self.buffers.pop_front()?,
                packet_len: self.packet_lengths.pop_front()?,
            })
        }
    }

    struct PrefixedRxQueue {
        buffers: VecDeque<DmaBuffer>,
        raw_lengths: VecDeque<usize>,
        prefix_len: usize,
    }

    impl IRxQueue for PrefixedRxQueue {
        fn id(&self) -> NetQueueId {
            NetQueueId::new(0)
        }

        fn config(&self) -> QueueConfig {
            QueueConfig {
                dma_mask: u64::MAX,
                align: 64,
                buf_size: 256,
                ring_size: 4,
            }
        }

        fn rx_prefix_len(&self) -> usize {
            self.prefix_len
        }

        fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
            self.buffers.push_back(buffer);
            Ok(())
        }

        fn reclaim(&mut self) -> Option<RxCompletion> {
            let raw_len = self.raw_lengths.pop_front()?;
            let mut buffer = self.buffers.pop_front()?;
            let write_len = raw_len.min(buffer.capacity());
            if write_len > self.prefix_len {
                let prefix_len = self.prefix_len;
                buffer.write_with_cpu(|bytes| {
                    bytes[..prefix_len].fill(0xa5);
                    for (offset, byte) in bytes[prefix_len..write_len].iter_mut().enumerate() {
                        *byte = offset as u8;
                    }
                });
            }
            Some(RxCompletion {
                buffer,
                packet_len: raw_len,
            })
        }
    }

    fn test_device_dma() -> DeviceDma {
        static DMA: TestDma = TestDma;
        DeviceDma::new(
            dma_api::DmaDeviceInfo::new(
                dma_api::DmaDomainId::Direct,
                dma_api::DmaCoherency::Coherent,
                DmaConstraints::new(u64::MAX),
            ),
            &DMA,
        )
    }

    fn noncoherent_device_dma(syncs: Arc<Mutex<Vec<DmaSync>>>) -> DeviceDma {
        let op: Arc<dyn dma_api::DmaOp> = Arc::new(RecordingDma { syncs });
        DeviceDma::new_shared(
            dma_api::DmaDeviceInfo::new(
                dma_api::DmaDomainId::Direct,
                dma_api::DmaCoherency::NonCoherent,
                DmaConstraints::new(u64::MAX),
            ),
            op,
        )
        .unwrap()
    }

    #[test]
    fn unsupported_checksum_submission_returns_the_move_only_token() {
        let config = PlainTxQueue.config();
        let pool = make_pool(&test_device_dma(), config, DmaDirection::ToDevice).unwrap();
        let buffer = pool.allocate(128).unwrap();
        let bus_addr = buffer.bus_addr();
        let mut tx = TxQueue::new(Box::new(PlainTxQueue));

        let error = tx
            .submit_with_options(
                buffer,
                TxSubmitOptions::immediate(Some(TxChecksumOffload {
                    network: TxNetworkProtocol::Ipv4,
                    transport: TxTransportProtocol::Tcp,
                    transport_offset: 34,
                })),
            )
            .unwrap_err();
        let (buffer, reason) = error.into_parts();

        assert!(matches!(reason, NetError::NotSupported));
        assert_eq!(buffer.bus_addr(), bus_addr);
        assert_eq!(buffer.len(), 128);
    }

    fn notify_rx_queue(refuse_after: Option<usize>) -> (RxQueue, Arc<Mutex<RxNotifyTrace>>) {
        let trace = Arc::new(Mutex::new(RxNotifyTrace::default()));
        let queue = NotifyRxQueue {
            trace: Arc::clone(&trace),
            refuse_after,
            buffers: Vec::new(),
            in_batch: false,
        };
        let pool = make_pool(&test_device_dma(), queue.config(), DmaDirection::FromDevice).unwrap();
        (RxQueue::new(Box::new(queue), pool), trace)
    }

    #[test]
    fn initial_refill_flushes_a_partial_batch_before_returning() {
        let (mut rx, trace) = notify_rx_queue(Some(1));

        let error = rx.initial_refill(2).unwrap_err();

        assert!(matches!(error, NetError::Retry));
        assert_eq!(rx.posted(), 1);
        assert_eq!(
            *trace.lock().unwrap(),
            RxNotifyTrace {
                batches: 1,
                batch_submissions: 2,
                immediate_submissions: 0,
                flushes: 1,
            }
        );
    }

    #[test]
    fn initial_refill_closes_batch_when_first_submission_fails() {
        let (mut rx, trace) = notify_rx_queue(Some(0));

        let error = rx.initial_refill(2).unwrap_err();

        assert!(matches!(error, NetError::Retry));
        assert_eq!(rx.posted(), 0);
        assert_eq!(
            *trace.lock().unwrap(),
            RxNotifyTrace {
                batches: 1,
                batch_submissions: 1,
                immediate_submissions: 0,
                flushes: 1,
            }
        );
    }

    #[test]
    fn initial_refill_flushes_its_tail_and_single_recycle_stays_immediate() {
        let (mut rx, trace) = notify_rx_queue(None);

        assert_eq!(rx.initial_refill(2).unwrap(), 2);
        let buffer = rx.allocate_replacement().unwrap();
        rx.recycle(buffer).unwrap();

        assert_eq!(
            *trace.lock().unwrap(),
            RxNotifyTrace {
                batches: 1,
                batch_submissions: 2,
                immediate_submissions: 1,
                flushes: 1,
            }
        );
    }

    #[test]
    fn oversized_completion_is_safely_reclaimed_and_preserves_the_raw_length() {
        let queue = ScriptedRxQueue {
            buffers: VecDeque::new(),
            packet_lengths: VecDeque::from([257, 64]),
        };
        let config = queue.config();
        let pool = make_pool(&test_device_dma(), config, DmaDirection::FromDevice).unwrap();
        let mut rx = RxQueue::new(Box::new(queue), pool);
        assert_eq!(rx.initial_refill(2).unwrap(), 2);

        let oversized = rx.reclaim().expect("the first descriptor must complete");
        assert_eq!(oversized.packet_len, 257);
        assert_eq!(oversized.buffer.capacity(), 256);
        rx.recycle(oversized.buffer).unwrap();

        let valid = rx
            .reclaim()
            .expect("the next descriptor must remain visible");
        assert_eq!(valid.packet_len, 64);
        assert_eq!(rx.posted(), 1);
    }

    #[test]
    fn prefixed_rx_synchronizes_before_removing_header_and_bounds_lengths() {
        let syncs = Arc::new(Mutex::new(Vec::new()));
        let queue = PrefixedRxQueue {
            buffers: VecDeque::new(),
            raw_lengths: VecDeque::from([5, 64, 257]),
            prefix_len: 12,
        };
        let config = queue.config();
        let pool = make_pool(
            &noncoherent_device_dma(Arc::clone(&syncs)),
            config,
            DmaDirection::FromDevice,
        )
        .unwrap();
        let mut rx = RxQueue::new(Box::new(queue), pool);
        assert_eq!(rx.initial_refill(3).unwrap(), 3);

        syncs.lock().unwrap().clear();
        let truncated = rx.reclaim().expect("truncated frame must complete");
        assert_eq!(truncated.packet_len, 0);
        {
            let recorded = syncs.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0], DmaSync::Invalidate(5));
        }

        syncs.lock().unwrap().clear();
        let valid = rx.reclaim().expect("valid prefixed frame must complete");
        assert_eq!(valid.packet_len, 52);
        {
            let recorded = syncs.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0], DmaSync::Invalidate(64));
        }
        valid.buffer.read_with_cpu(valid.packet_len, |payload| {
            for (offset, byte) in payload.iter().enumerate() {
                assert_eq!(*byte, offset as u8);
            }
        });

        syncs.lock().unwrap().clear();
        let oversized = rx.reclaim().expect("oversized frame must still complete");
        assert_eq!(oversized.packet_len, 257);
        {
            let recorded = syncs.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0], DmaSync::Invalidate(256));
        }
        assert_eq!(rx.posted(), 0);
    }

    #[test]
    fn non_prefixed_rx_keeps_completion_sync_and_raw_length() {
        let syncs = Arc::new(Mutex::new(Vec::new()));
        let queue = ScriptedRxQueue {
            buffers: VecDeque::new(),
            packet_lengths: VecDeque::from([300]),
        };
        let config = queue.config();
        let pool = make_pool(
            &noncoherent_device_dma(Arc::clone(&syncs)),
            config,
            DmaDirection::FromDevice,
        )
        .unwrap();
        let mut rx = RxQueue::new(Box::new(queue), pool);
        assert_eq!(rx.initial_refill(1).unwrap(), 1);

        syncs.lock().unwrap().clear();
        let completion = rx.reclaim().expect("completion must be returned");
        assert_eq!(completion.packet_len, 300);
        let recorded = syncs.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0], DmaSync::Invalidate(256));
    }

    #[test]
    fn rx_prefix_length_is_explicit_per_queue() {
        let prefixed = PrefixedRxQueue {
            buffers: VecDeque::new(),
            raw_lengths: VecDeque::new(),
            prefix_len: 12,
        };
        assert_eq!(prefixed.rx_prefix_len(), 12);

        let plain = ScriptedRxQueue {
            buffers: VecDeque::new(),
            packet_lengths: VecDeque::new(),
        };
        assert_eq!(plain.rx_prefix_len(), 0);
    }

    #[test]
    fn queue_dma_preserves_coherency_and_narrows_only_the_address_mask() {
        let device = test_device_dma().with_constraints(
            DmaConstraints::new(u64::MAX)
                .with_align(128)
                .with_boundary(4096)
                .with_max_segment_size(8192),
        );
        let queue = queue_dma(
            &device,
            QueueConfig {
                dma_mask: u32::MAX as u64,
                align: 64,
                buf_size: 2048,
                ring_size: 32,
            },
        );

        assert_eq!(queue.info().coherency(), dma_api::DmaCoherency::Coherent);
        assert_eq!(queue.info().constraints().addr_mask, u32::MAX as u64);
        assert_eq!(queue.info().constraints().align, 128);
        assert_eq!(queue.info().constraints().boundary, Some(4096));
        assert_eq!(queue.info().constraints().max_segment_size, Some(8192));
    }
}
