//! Portable network-device ownership and queue preparation.
//!
//! This crate consumes a portable `NetDevice` and separates its queues,
//! control endpoints, IRQ endpoints, and DMA buffer pools into runtime-owned
//! parts before workers or interrupts are started.

#![no_std]

extern crate alloc;

use alloc::{boxed::Box, collections::BTreeSet, vec::Vec};
use core::alloc::Layout;

use dma_api::{ContiguousBufferPool, DeviceDma, DmaDirection};
/// Re-exports the portable Ethernet device and queue interfaces used here.
pub use rdif_eth::*;

fn other_error(message: &'static str) -> NetError {
    NetError::Other(Box::new(KError::Unknown(message)))
}

/// Bus-level routing for a complete network device, independent of link policy.
///
/// The runtime holds this lease from registration through IRQ synchronization
/// and DMA shutdown. Wired devices without a separate gate need no instance.
pub trait NetInterruptGate: Send + 'static {
    /// Unmask all device sources after their pinned callbacks are enabled.
    fn enable(&mut self) -> Result<(), NetError>;
    /// Mask this device's sources, including after a partial enable attempt.
    /// Repeated calls must be harmless.
    /// An error prevents the routes and queue backing from being recycled.
    fn disable(&mut self) -> Result<(), NetError>;
}

/// DMA allocation pool shared with one queue ownership pipeline.
#[derive(Clone)]
pub struct NetBufferPool {
    pool: ContiguousBufferPool,
    buffer_size: usize,
    capacity: usize,
}

impl NetBufferPool {
    /// Maximum number of in-flight packets, leaving one ring slot unused.
    pub const fn capacity(&self) -> usize {
        self.capacity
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

/// Receive-buffer accounting kept separately from the driver's queue owner.
pub struct RxBuffers {
    pool: NetBufferPool,
    posted: usize,
}

impl RxBuffers {
    fn new(pool: NetBufferPool) -> Self {
        Self { pool, posted: 0 }
    }

    /// Returns the number of buffers the device can own concurrently.
    pub fn capacity(&self) -> usize {
        self.pool.capacity()
    }

    /// Allocates one queue-compatible token for replacement-before-delivery.
    pub fn allocate_replacement(&self) -> Result<DmaBuffer, NetError> {
        self.pool.allocate(self.pool.buffer_size)
    }

    /// Posts fresh buffers up to `budget` or until the queue reaches capacity.
    pub fn initial_refill(
        &mut self,
        queue: &mut dyn IRxQueue,
        budget: usize,
    ) -> Result<usize, NetError> {
        let mut submitted = 0;
        while submitted < budget && self.posted < self.capacity() {
            let buffer = self.pool.allocate(self.pool.buffer_size)?;
            match self.submit(queue, buffer) {
                Ok(()) => submitted += 1,
                Err(error) => {
                    let (_, reason) = error.into_parts();
                    return Err(reason);
                }
            }
        }
        Ok(submitted)
    }

    /// Returns one CPU-readable packet from the driver.
    pub fn reclaim(&mut self, queue: &mut dyn IRxQueue) -> Option<RxCompletion> {
        let completion = queue.reclaim()?;
        self.posted = self
            .posted
            .checked_sub(1)
            .expect("RX driver reclaimed more buffers than were posted");
        Some(completion)
    }

    /// Recycles a protocol-consumed token back to the device.
    pub fn recycle(
        &mut self,
        queue: &mut dyn IRxQueue,
        mut buffer: DmaBuffer,
    ) -> Result<(), SubmitError> {
        if let Err(error) = buffer.set_len(self.pool.buffer_size) {
            return Err(SubmitError::new(buffer, error));
        }
        self.submit(queue, buffer)
    }

    fn submit(&mut self, queue: &mut dyn IRxQueue, buffer: DmaBuffer) -> Result<(), SubmitError> {
        buffer.prepare_for_device();
        queue.submit(buffer)?;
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
    /// The only object that can access the group's task-context hardware state.
    pub owner: Box<dyn NetQueueOwner>,
    /// Transmit tokens allocated before traffic starts.
    pub tx_pool: Option<NetBufferPool>,
    /// Receive pool and outstanding descriptor count.
    pub rx_buffers: Option<RxBuffers>,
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
    let mut parts = device.into_parts()?;
    let mut pools = Vec::with_capacity(parts.poll_groups.len());
    let mut groups = BTreeSet::new();
    let mut tx_ids = BTreeSet::new();
    let mut rx_ids = BTreeSet::new();
    let prepare = |queue_id, config: QueueConfig, ids: &mut BTreeSet<NetQueueId>, direction| {
        if !ids.insert(queue_id) || config.ring_size < 2 {
            return Err(NetError::InvalidParts);
        }
        make_pool(&device_dma, config, direction)
    };
    let result = parts.poll_groups.iter_mut().try_for_each(|group| {
        if !groups.insert(group.id) || group.irq_endpoints.is_empty() {
            return Err(NetError::InvalidParts);
        }
        let tx = group
            .owner
            .tx()
            .map(|q| prepare(q.id(), q.config(), &mut tx_ids, DmaDirection::ToDevice))
            .transpose()?;
        let rx = group
            .owner
            .rx()
            .map(|q| prepare(q.id(), q.config(), &mut rx_ids, DmaDirection::FromDevice))
            .transpose()?;
        if tx.is_none() && rx.is_none() {
            return Err(NetError::InvalidParts);
        }
        pools.push((tx, rx));
        Ok(())
    });
    if result.is_err() || tx_ids.is_empty() || rx_ids.is_empty() {
        // A driver may have published descriptor memory before returning its
        // parts. No pinned owner exists to stop the device on this error path.
        // The pools above are still empty and can be dropped independently.
        core::mem::forget(parts);
        return Err(result.err().unwrap_or(NetError::InvalidParts));
    }

    let poll_groups = parts
        .poll_groups
        .into_iter()
        .zip(pools)
        .map(|(group, (tx_pool, rx))| PreparedNetPollGroup {
            id: group.id,
            owner: group.owner,
            tx_pool,
            rx_buffers: rx.map(RxBuffers::new),
            irq_endpoints: group.irq_endpoints,
        })
        .collect();

    Ok(PreparedNetDevice {
        info: parts.info,
        control: parts.control,
        wifi_control: parts.wifi_control,
        poll_groups,
    })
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
    Ok(NetBufferPool {
        pool,
        buffer_size: config.buf_size,
        capacity: config.ring_size.saturating_sub(1),
    })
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
            self.buffers.push_back(buffer);
            Ok(())
        }

        fn reclaim(&mut self) -> Option<RxCompletion> {
            let mut buffer = self.buffers.pop_front()?;
            Some(match self.packets.pop_front()? {
                Received::Dma(length) => RxCompletion::from_dma(buffer, length),
                Received::Copied(length) => {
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
        let pool = make_pool(&test_device_dma(), config, DmaDirection::ToDevice).unwrap();
        let buffer = pool.allocate(128).unwrap();
        let bus_addr = buffer.bus_addr();
        let mut tx = PlainTxQueue;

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
        let pool = make_pool(&test_device_dma(), config, DmaDirection::FromDevice).unwrap();
        let mut rx = RxBuffers::new(pool);

        let error = rx.initial_refill(&mut RetryRxQueue, 1).unwrap_err();

        assert!(matches!(error, NetError::Retry));
        assert_eq!(rx.posted(), 0);
    }

    #[test]
    fn rx_synchronizes_only_device_writes_and_bounds_the_reported_length() {
        let mut queue = ScriptedRxQueue {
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
        let pool = make_pool(&device, config, DmaDirection::FromDevice).unwrap();
        let mut rx = RxBuffers::new(pool);
        assert_eq!(rx.initial_refill(&mut queue, 2).unwrap(), 2);

        let oversized = rx
            .reclaim(&mut queue)
            .expect("the first descriptor must complete");
        assert_eq!(oversized.packet_len, 257);
        assert_eq!(oversized.buffer.capacity(), 256);
        assert_eq!(DMA.0.load(Ordering::Relaxed), 256);
        rx.recycle(&mut queue, oversized.buffer).unwrap();

        let valid = rx
            .reclaim(&mut queue)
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
}
