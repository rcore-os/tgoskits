//! Portable network-device ownership and queue preparation.
//!
//! This crate consumes a portable `NetDevice` and separates its queues,
//! control endpoints, IRQ endpoints, and DMA buffer pools into runtime-owned
//! parts before workers or interrupts are started.

#![no_std]

extern crate alloc;

use alloc::{boxed::Box, collections::BTreeSet, vec::Vec};
use core::{alloc::Layout, num::NonZeroUsize};

use dma_api::{
    BufferPoolStats, ContiguousBufferLocal, ContiguousBufferPool, DeviceDma, DmaDirection,
    PoolGrowthPolicy,
};
/// Re-exports the portable Ethernet device and queue interfaces used here.
pub use rdif_eth::*;

fn other_error(message: &'static str) -> NetError {
    NetError::Other(Box::new(KError::Unknown(message)))
}

/// Default per-queue batch budget reserved when sizing fixed RX pools.
pub const DEFAULT_RX_QUEUE_BUDGET: usize = 64;

/// Computes the startup RX pool capacity: `ring + max(ring, queue_budget) + extra_reserve`.
pub const fn rx_pool_capacity(
    ring_size: usize,
    queue_budget: usize,
    extra_reserve: usize,
) -> Option<usize> {
    let detached = if ring_size > queue_budget {
        ring_size
    } else {
        queue_budget
    };
    let Some(base) = ring_size.checked_add(detached) else {
        return None;
    };
    base.checked_add(extra_reserve)
}

/// Pool sizing and growth policy used when preparing a network device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetPrepareOptions {
    /// Per-queue detached RX batch budget (defaults to [`DEFAULT_RX_QUEUE_BUDGET`]).
    pub rx_queue_budget: usize,
    /// Additional concurrent RX tokens reserved beyond `ring + max(ring, budget)`.
    pub rx_extra_reserve: usize,
    /// Growth policy applied to preallocated DMA pools (defaults to [`PoolGrowthPolicy::Fixed`]).
    pub growth: PoolGrowthPolicy,
}

impl Default for NetPrepareOptions {
    fn default() -> Self {
        Self {
            rx_queue_budget: DEFAULT_RX_QUEUE_BUDGET,
            rx_extra_reserve: 0,
            growth: PoolGrowthPolicy::Fixed,
        }
    }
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

    /// Returns a queue-local handle backed by a preallocated free list.
    pub fn local(&self) -> NetBufferLocal {
        NetBufferLocal {
            local: self.pool.local(),
            buffer_size: self.buffer_size,
        }
    }

    /// Returns the allocation size of every token in this pool.
    pub const fn buffer_size(&self) -> usize {
        self.buffer_size
    }

    /// Returns the number of slots currently backed by DMA memory.
    pub fn capacity(&self) -> usize {
        self.pool.stats().allocated_slots
    }

    /// Returns the hard slot ceiling configured for this pool.
    pub fn max_capacity(&self) -> usize {
        self.pool.max_capacity()
    }

    /// Returns the pool's unique monotonic identifier.
    pub fn pool_id(&self) -> NonZeroUsize {
        self.pool.pool_id()
    }

    /// Returns the device DMA capability bound to this pool.
    pub fn device_dma(&self) -> &DeviceDma {
        self.pool.device_dma()
    }

    /// Returns whether this pool has been permanently quarantined.
    pub fn is_quarantined(&self) -> bool {
        self.pool.is_quarantined()
    }

    /// Permanently closes this pool to new checkouts and quarantines in-flight slots.
    pub fn quarantine(&self) {
        self.pool.quarantine();
    }

    /// Returns an authoritative diagnostic snapshot from the pool state.
    pub fn stats(&self) -> BufferPoolStats {
        self.pool.stats()
    }
}

/// Queue-local fast-path handle over a [`NetBufferPool`].
pub struct NetBufferLocal {
    local: ContiguousBufferLocal,
    buffer_size: usize,
}

impl NetBufferLocal {
    /// Checks out a token from the queue-local free list before touching shared rings.
    pub fn allocate(&mut self, len: usize) -> Result<DmaBuffer, NetError> {
        if len > self.buffer_size {
            return Err(NetError::InvalidParts);
        }
        let buffer = self.local.alloc()?;
        DmaBuffer::new(buffer, len).map_err(|_| NetError::InvalidParts)
    }

    /// Returns an unpublished CPU-owned token to the queue-local free list.
    pub fn recycle(&mut self, buffer: DmaBuffer) -> Result<(), DmaBuffer> {
        let len = buffer.len();
        self.local
            .recycle(buffer.into_inner())
            .map_err(|raw| DmaBuffer::new(raw, len).expect("token length remains valid"))
    }

    /// Returns an authoritative diagnostic snapshot from the underlying pool.
    pub fn stats(&self) -> BufferPoolStats {
        self.local.stats()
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

    /// Transfers one token to the device. The driver queue validates scope,
    /// prepares the valid prefix once, and transitions the token into flight.
    pub fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        if buffer.is_quarantined() {
            return Err(SubmitError::new(buffer, NetError::Stopped));
        }
        self.queue.submit(buffer)
    }

    /// Transfers one token with checksum and notification options.
    pub fn submit_with_options(
        &mut self,
        buffer: DmaBuffer,
        options: TxSubmitOptions,
    ) -> Result<(), SubmitError> {
        if buffer.is_quarantined() {
            return Err(SubmitError::new(buffer, NetError::Stopped));
        }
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
    local_pool: NetBufferLocal,
    config: QueueConfig,
    posted: usize,
}

impl RxQueue {
    fn new(queue: Box<dyn IRxQueue>, pool: NetBufferPool) -> Self {
        let config = queue.config();
        let local_pool = pool.local();
        Self {
            queue,
            pool,
            local_pool,
            config,
            posted: 0,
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

    /// Returns the backing RX pool for diagnostics and explicit quarantine.
    pub fn pool(&self) -> &NetBufferPool {
        &self.pool
    }

    /// Returns an authoritative diagnostic snapshot of the RX buffer pool.
    pub fn pool_stats(&self) -> BufferPoolStats {
        self.pool.stats()
    }

    /// Allocates one queue-compatible token from the queue-local free list.
    pub fn allocate_replacement(&mut self) -> Result<DmaBuffer, NetError> {
        self.local_pool.allocate(self.config.buf_size)
    }

    /// Returns an unpublished replacement token directly to the queue-local free list.
    pub fn return_unused_replacement(&mut self, buffer: DmaBuffer) -> Result<(), DmaBuffer> {
        self.local_pool.recycle(buffer)
    }

    /// Posts fresh buffers up to `budget` or until the queue reaches capacity.
    pub fn initial_refill(&mut self, budget: usize) -> Result<usize, NetError> {
        let mut submitted = 0;
        while submitted < budget && self.posted < self.capacity() {
            let buffer = self.local_pool.allocate(self.config.buf_size)?;
            match self.submit(buffer) {
                Ok(()) => submitted += 1,
                Err(error) => {
                    let (buffer, reason) = error.into_parts();
                    if let Err(unreturned) = self.local_pool.recycle(buffer) {
                        drop(unreturned);
                    }
                    return Err(reason);
                }
            }
        }
        Ok(submitted)
    }

    /// Returns one CPU-readable packet from the driver.
    pub fn reclaim(&mut self) -> Option<RxCompletion> {
        let completion = self.queue.reclaim()?;
        self.posted = self
            .posted
            .checked_sub(1)
            .expect("RX driver reclaimed more buffers than were posted");
        Some(completion)
    }

    /// Recycles a protocol-consumed token back to the device.
    pub fn recycle(&mut self, mut buffer: DmaBuffer) -> Result<(), SubmitError> {
        if let Err(error) = buffer.set_len(self.config.buf_size) {
            return Err(SubmitError::new(buffer, error));
        }
        self.submit(buffer)
    }

    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        if buffer.is_quarantined() {
            return Err(SubmitError::new(buffer, NetError::Stopped));
        }
        self.queue.submit(buffer)?;
        self.posted += 1;
        Ok(())
    }

    /// Returns the number of tokens currently owned by hardware.
    pub const fn posted(&self) -> usize {
        self.posted
    }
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
/// strictly preallocates fixed DMA pools. No device IRQ is armed by this function.
pub fn prepare_device(
    device: Box<dyn NetDevice>,
    device_dma: DeviceDma,
) -> Result<PreparedNetDevice, NetError> {
    prepare_device_with_options(device, device_dma, NetPrepareOptions::default())
}

/// Consumes a portable device and preallocates every queue's DMA pool according
/// to `options`.
pub fn prepare_device_with_options(
    device: Box<dyn NetDevice>,
    device_dma: DeviceDma,
    options: NetPrepareOptions,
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
        let rx_cap = match rx_pool_capacity(
            rx_config.ring_size,
            options.rx_queue_budget,
            options.rx_extra_reserve,
        ) {
            Some(cap) => cap,
            None => {
                core::mem::forget(parts);
                return Err(NetError::InvalidParts);
            }
        };
        let tx_pool = match make_pool(
            &device_dma,
            tx_config,
            DmaDirection::ToDevice,
            tx_config.ring_size,
            options.growth,
        ) {
            Ok(pool) => pool,
            Err(error) => {
                core::mem::forget(parts);
                return Err(error);
            }
        };
        let rx_pool = match make_pool(
            &device_dma,
            rx_config,
            DmaDirection::FromDevice,
            rx_cap,
            options.growth,
        ) {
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
    initial_cap: usize,
    growth: PoolGrowthPolicy,
) -> Result<NetBufferPool, NetError> {
    let layout = Layout::from_size_align(config.buf_size, config.align.max(1))
        .map_err(|_| other_error("invalid queue DMA layout"))?;
    let dma = queue_dma(device_dma, config);
    let growth = match growth {
        PoolGrowthPolicy::Fixed => PoolGrowthPolicy::Fixed,
        PoolGrowthPolicy::Growable { max_capacity } if max_capacity < initial_cap => {
            return Err(NetError::InvalidParts);
        }
        PoolGrowthPolicy::Growable { max_capacity } => PoolGrowthPolicy::Growable { max_capacity },
    };
    let pool = ContiguousBufferPool::new_with_growth(dma, layout, direction, initial_cap, growth)?;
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
    use alloc::{
        alloc::{alloc_zeroed, dealloc},
        collections::VecDeque,
    };
    use core::{
        num::NonZeroUsize,
        ptr::NonNull,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use dma_api::{DmaAllocHandle, DmaConstraints, DmaError, DmaMapHandle};

    use super::*;

    struct TestDma(AtomicUsize);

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

        fn sync_alloc_for_cpu(&self, _: &DmaAllocHandle, _: usize, size: usize, _: DmaDirection) {
            self.0.fetch_add(size, Ordering::Relaxed);
        }
    }

    struct RetryRxQueue;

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

    impl IRxQueue for RetryRxQueue {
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

        fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
            Err(SubmitError::new(buffer, NetError::Retry))
        }

        fn reclaim(&mut self) -> Option<RxCompletion> {
            None
        }
    }

    enum Received {
        Dma(usize),
        Copied(usize),
    }

    struct ScriptedRxQueue {
        buffers: VecDeque<DmaBuffer>,
        packets: VecDeque<Received>,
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
            if let Err(error) = buffer.prepare_for_device() {
                return Err(SubmitError::new(buffer, error));
            }
            if let Err(error) = buffer.mark_in_flight() {
                let _ = buffer.rollback_to_cpu();
                return Err(SubmitError::new(buffer, error));
            }
            self.buffers.push_back(buffer);
            Ok(())
        }

        fn reclaim(&mut self) -> Option<RxCompletion> {
            let mut buffer = self.buffers.pop_front()?;
            Some(match self.packets.pop_front()? {
                Received::Dma(length) => {
                    // SAFETY: scripted test queue simulates device completion before reclaim.
                    unsafe { RxCompletion::from_dma(buffer, length) }
                }
                Received::Copied(length) => {
                    // SAFETY: scripted test queue performs no hardware DMA on `buffer`.
                    unsafe { buffer.complete_from_cpu_after_stop() };
                    buffer.write_with_cpu(|data| data[..length].fill(0x5a));
                    RxCompletion::from_cpu(buffer, length)
                }
            })
        }
    }

    fn test_device_dma() -> DeviceDma {
        static DMA: TestDma = TestDma(AtomicUsize::new(0));
        DeviceDma::new(
            dma_api::DmaDeviceInfo::new(
                dma_api::DmaDomainId::Direct,
                dma_api::DmaCoherency::Coherent,
                DmaConstraints::new(u64::MAX),
            ),
            &DMA,
        )
    }

    #[test]
    fn unsupported_checksum_submission_returns_the_move_only_token() {
        let config = PlainTxQueue.config();
        let pool = make_pool(
            &test_device_dma(),
            config,
            DmaDirection::ToDevice,
            config.ring_size,
            PoolGrowthPolicy::Fixed,
        )
        .unwrap();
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

    #[test]
    fn initial_refill_propagates_retry_instead_of_publishing_an_empty_queue() {
        let config = RetryRxQueue.config();
        let pool = make_pool(
            &test_device_dma(),
            config,
            DmaDirection::FromDevice,
            config.ring_size,
            PoolGrowthPolicy::Fixed,
        )
        .unwrap();
        let mut rx = RxQueue::new(Box::new(RetryRxQueue), pool);

        let error = rx.initial_refill(1).unwrap_err();

        assert!(matches!(error, NetError::Retry));
        assert_eq!(rx.posted(), 0);
    }

    #[test]
    fn rx_synchronizes_only_device_writes_and_bounds_the_reported_length() {
        let queue = ScriptedRxQueue {
            buffers: VecDeque::new(),
            packets: VecDeque::from([Received::Dma(257), Received::Copied(64)]),
        };
        let config = queue.config();
        static DMA: TestDma = TestDma(AtomicUsize::new(0));
        let device = DeviceDma::new(
            dma_api::DmaDeviceInfo::new(
                dma_api::DmaDomainId::Direct,
                dma_api::DmaCoherency::NonCoherent,
                DmaConstraints::new(u64::MAX),
            ),
            &DMA,
        );
        let pool = make_pool(
            &device,
            config,
            DmaDirection::FromDevice,
            config.ring_size,
            PoolGrowthPolicy::Fixed,
        )
        .unwrap();
        let mut rx = RxQueue::new(Box::new(queue), pool);
        assert_eq!(rx.initial_refill(2).unwrap(), 2);

        let oversized = rx.reclaim().expect("the first descriptor must complete");
        assert_eq!(oversized.packet_len, 257);
        assert_eq!(oversized.buffer.capacity(), 256);
        assert_eq!(DMA.0.load(Ordering::Relaxed), 256);
        rx.recycle(oversized.buffer).unwrap();

        let valid = rx
            .reclaim()
            .expect("the next descriptor must remain visible");
        assert_eq!(valid.packet_len, 64);
        assert_eq!(
            DMA.0.load(Ordering::Relaxed),
            256,
            "invalidating after a CPU copy can discard the frame"
        );
        assert_eq!(rx.posted(), 1);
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

    #[test]
    fn rx_pool_capacity_covers_ring_and_detached_batch_budget() {
        assert_eq!(rx_pool_capacity(3, DEFAULT_RX_QUEUE_BUDGET, 0), Some(67));
        assert_eq!(rx_pool_capacity(128, DEFAULT_RX_QUEUE_BUDGET, 4), Some(260));
        assert_eq!(rx_pool_capacity(usize::MAX, 1, 0), None);
    }

    #[test]
    fn fixed_pool_local_replacement_allocates_zero_after_init() {
        let device = test_device_dma();
        let config = QueueConfig {
            dma_mask: u64::MAX,
            align: 64,
            buf_size: 256,
            ring_size: 3,
        };
        let cap = rx_pool_capacity(config.ring_size, DEFAULT_RX_QUEUE_BUDGET, 0).unwrap();
        let pool = make_pool(
            &device,
            config,
            DmaDirection::FromDevice,
            cap,
            PoolGrowthPolicy::Fixed,
        )
        .unwrap();
        let mut rx = RxQueue::new(
            Box::new(ScriptedRxQueue {
                buffers: VecDeque::new(),
                packets: VecDeque::new(),
            }),
            pool,
        );
        let init_stats = rx.pool_stats();
        assert_eq!(init_stats.init_allocs, cap as u64);
        assert_eq!(init_stats.grow_allocs, 0);

        let token = rx.allocate_replacement().unwrap();
        assert!(rx.return_unused_replacement(token).is_ok());
        let after = rx.pool_stats();
        assert_eq!(after.grow_allocs, 0);
        assert_eq!(after.local_returns, 1);
    }
}
