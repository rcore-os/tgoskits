//! VirtIO network queues shared by PCI and MMIO frontends.
//!
//! A fixed-CPU RDIF poll group owns all packet and queue operations. Its IRQ
//! handler owns the interrupt source and shares only the queue notification
//! flags and an atomic event latch with task context.

#![no_std]

extern crate alloc;

use alloc::{boxed::Box, sync::Arc, vec};
use core::{
    num::NonZeroUsize,
    ops::DerefMut,
    ptr::NonNull,
    sync::atomic::{AtomicBool, AtomicU16, Ordering},
};

use ax_virtio_queue::{Buffer, RingRegions, SplitRing};
use ax_virtio_transport::{ACCESS_PLATFORM, Device, DeviceType, Error, Interrupt, InterruptStatus};
use dma_api::{
    ContiguousBox, DeviceDma, DmaAddr, DmaCoherency, DmaDirection, DmaDomainId, DmaSegment,
};
use rdif_eth::{
    DmaBuffer, DriverGeneric, FixedNetControl, IRxQueue, ITxQueue, NetDevice, NetDeviceInfo,
    NetDeviceParts, NetError, NetHardIrqEndpoint, NetHardIrqHandler, NetHardIrqResult,
    NetIrqSnapshot, NetIrqSourceId, NetOwnerStartup, NetOwnerStartupProgress, NetPollGroupId,
    NetPollGroupParts, NetPollIrqControl, NetQueueId, NetQueuePairParts, NetRearmResult,
    QueueConfig, RxCompletion, SubmitError,
};

/// Receive queue index of a virtio-net device.
const RX_QUEUE: u16 = 0;
/// Transmit queue index of a virtio-net device.
const TX_QUEUE: u16 = 1;

/// Descriptors, available-ring slots and used-ring slots of each queue.
///
/// One transmit chain costs two descriptors and one receive chain costs one, so
/// this depth carries `RING_SIZE - 1` chains of either direction at once.
const QUEUE_SIZE: usize = 128;

/// Chains one queue keeps in flight at once.
const RING_SIZE: usize = 64;

/// Bytes of every pooled packet buffer.
///
/// This is the allocation the runtime pools and the descriptor length this
/// driver publishes, so it also bounds the frame a device may deliver.
const BUFFER_SIZE: usize = 2048;

/// Alignment every pooled packet buffer carries.
const BUFFER_ALIGN: usize = 0x1000;

/// Bytes of the `virtio_net_hdr` prefix both layouts share.
const HEADER_PREFIX: usize = 10;

/// Bytes of the modern `virtio_net_hdr`.
///
/// VirtIO 1.2 section 5.1.6.1 defines the structure with `num_buffers`, and
/// section 5.1.6.3 only makes the field's value meaningful when
/// `VIRTIO_NET_F_MRG_RXBUF` is negotiated. The field therefore keeps its place in
/// the modern header even for the single-frame delivery this driver uses, which
/// is why a modern device reads one frame at byte twelve.
const HEADER_LEN_MODERN: usize = 12;

/// Bytes of the legacy `virtio_net_hdr`, which carries no `num_buffers`.
const HEADER_LEN_LEGACY: usize = 10;

/// Widest header this driver allocates, whichever layout it ends up using.
const HEADER_LEN_MAX: usize = HEADER_LEN_MODERN;

/// `VIRTIO_NET_F_MAC`, the feature that makes the device's own address available.
const FEATURE_MAC: u64 = 1 << 5;

const QUEUE_ID0: NetQueueId = NetQueueId::new(0);
const GROUP_ID0: NetPollGroupId = NetPollGroupId::new(0);
const IRQ_SOURCE0: NetIrqSourceId = NetIrqSourceId::new(0);

/// DMA addressing selected by the negotiated VirtIO features.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DmaAddressing {
    /// The device uses guest physical addresses.
    GuestPhysical,
    /// The device uses its platform DMA requester and address domain.
    Platform,
}

/// Failure before the device can be given to the network runtime.
#[derive(Debug)]
pub enum InitError<E> {
    /// VirtIO negotiation, configuration or queue preparation failed.
    Virtio(Error),
    /// The platform could not bind the negotiated DMA addressing mode.
    DmaBinding(E),
}

/// Selects an exclusive task-only mutex for the group's shared RDIF endpoints.
pub trait NetLocks: 'static {
    /// The platform's native mutex type; no hard IRQ handler may acquire it.
    type Mutex<T: Send + 'static>: TaskMutex<T>;
}

/// Task-side serialization provided by the platform.
pub trait TaskMutex<T>: Send + Sync + 'static {
    /// Scoped exclusive access. Guard drop publishes the protected mutations.
    type Guard<'a>: DerefMut<Target = T>
    where
        Self: 'a;

    /// Initializes the mutex with its owned state.
    #[track_caller]
    fn new(value: T) -> Self;

    /// Acquires the mutex in task context.
    #[track_caller]
    fn lock(&self) -> Self::Guard<'_>;
}

/// Controls delivery at an optional platform interrupt gate, such as PCI INTx.
/// The gate is initially masked. Only the owner startup and stop paths call
/// it, with `false` to enable delivery and `true` to mask the function.
pub type TaskIrqMask = Box<dyn FnMut(bool) -> Result<(), NetError> + Send>;

/// A prepared device whose queues cannot run until RDIF owner startup.
pub struct VirtioNet<L: NetLocks> {
    mac: [u8; 6],
    interrupt: Interrupt,
    group: Arc<PollGroup<L>>,
}

impl<L: NetLocks> VirtioNet<L> {
    /// Negotiates the supported features and binds DMA for the selected address
    /// mode. Both queues are prepared before either one is published.
    ///
    /// # Safety
    /// The binding must describe this device's requester (or coherent guest RAM
    /// for guest physical addressing). The returned capability is the exact DMA
    /// scope the runtime must use for its packet pools.
    /// Pass an initially masked gate if the platform requires separate
    /// per-function interrupt delivery control.
    ///
    /// # Errors
    ///
    /// Returns a VirtIO error for unsupported devices, invalid configuration or
    /// queue resources, or the platform error if DMA binding fails.
    pub unsafe fn new<E>(
        mut device: Device,
        irq_mask: Option<TaskIrqMask>,
        bind: impl FnOnce(DmaAddressing) -> Result<DeviceDma, E>,
    ) -> Result<(Self, DeviceDma), InitError<E>> {
        if device.device_type() != DeviceType::Network {
            return Err(InitError::Virtio(Error::InvalidDevice));
        }
        let features = device
            .negotiate(FEATURE_MAC | ACCESS_PLATFORM, FEATURE_MAC)
            .map_err(InitError::Virtio)?;
        let Prepared {
            dma,
            mac,
            interrupt,
            header,
            header_len,
            rx,
            tx,
        } = match Self::prepare(&mut device, features, bind) {
            Ok(prepared) => prepared,
            Err(error) => {
                // None of these failure paths has published a DMA address.
                if let Err(reset) = device.reset() {
                    log::warn!("virtio-net: probe cleanup reset failed: {reset:?}");
                }
                return Err(error);
            }
        };
        let rx_inflight = Inflight::new();
        let tx_inflight = Inflight::new();
        // SAFETY: both preparations used this Device and DMA scope. The group
        // keeps the rings from publication until a confirmed device stop.
        let (rx, tx) = unsafe {
            (
                SplitRing::program(&mut device, rx),
                SplitRing::program(&mut device, tx),
            )
        };
        let group = PollGroup::new(NetInner {
            dma: dma.clone(),
            header_len,
            state: RunState::Prepared,
            backing: Some(NetBacking {
                device,
                irq_mask,
                rx,
                tx,
                tx_header: header,
                tx_inflight,
                rx_inflight,
                orphan: None,
            }),
        });
        Ok((
            Self {
                mac,
                interrupt,
                group,
            },
            dma,
        ))
    }

    fn prepare<E>(
        device: &mut Device,
        features: u64,
        bind: impl FnOnce(DmaAddressing) -> Result<DeviceDma, E>,
    ) -> Result<Prepared, InitError<E>> {
        let addressing = if features & ACCESS_PLATFORM != 0 {
            DmaAddressing::Platform
        } else {
            DmaAddressing::GuestPhysical
        };
        let dma = bind(addressing).map_err(InitError::DmaBinding)?;
        let info = dma.info();
        if info.coherency() != DmaCoherency::Coherent
            || (addressing == DmaAddressing::GuestPhysical && info.domain() != DmaDomainId::Direct)
        {
            return Err(InitError::Virtio(Error::Unsupported));
        }
        let mac = device
            .read_consistent(|device| {
                let mut mac = [0; 6];
                for (offset, byte) in mac.iter_mut().enumerate() {
                    *byte = device.read_u8(offset)?;
                }
                Ok(mac)
            })
            .map_err(InitError::Virtio)?;
        // Every TX chain shares the same immutable, all-zero offload header.
        let header = dma
            .contiguous_box_zero::<[u8; HEADER_LEN_MAX]>(DmaDirection::ToDevice)
            .map_err(|_| InitError::Virtio(Error::DmaError))?;
        let header_len = if device.legacy() {
            HEADER_LEN_LEGACY
        } else {
            HEADER_LEN_MODERN
        };
        let len = NonZeroUsize::new(header_len).expect("VirtIO header is nonempty");
        dma.validate_segments(
            &[DmaSegment::new(header.dma_addr(), len)],
            len,
            NonZeroUsize::MIN,
        )
        .map_err(|_| InitError::Virtio(Error::DmaError))?;
        let rx = SplitRing::allocate(device, RX_QUEUE, &dma).map_err(InitError::Virtio)?;
        let tx = SplitRing::allocate(device, TX_QUEUE, &dma).map_err(InitError::Virtio)?;
        let interrupt = device.take_interrupt().map_err(InitError::Virtio)?;
        Ok(Prepared {
            dma,
            mac,
            interrupt,
            header,
            header_len,
            rx,
            tx,
        })
    }
}

struct Prepared {
    dma: DeviceDma,
    mac: [u8; 6],
    interrupt: Interrupt,
    header: ContiguousBox<[u8; HEADER_LEN_MAX]>,
    header_len: usize,
    rx: RingRegions<QUEUE_SIZE>,
    tx: RingRegions<QUEUE_SIZE>,
}

impl<L: NetLocks> DriverGeneric for VirtioNet<L> {
    fn name(&self) -> &str {
        "virtio-net"
    }
}

impl<L: NetLocks> NetDevice for VirtioNet<L> {
    fn into_parts(self: Box<Self>) -> Result<NetDeviceParts, NetError> {
        let Self {
            mac,
            interrupt,
            group,
        } = *self;
        Ok(NetDeviceParts {
            info: NetDeviceInfo::new("virtio-net", mac),
            control: Box::new(FixedNetControl::new(mac)),
            wifi_control: None,
            poll_groups: vec![NetPollGroupParts {
                id: GROUP_ID0,
                queues: NetQueuePairParts {
                    tx: Box::new(TxQueue(Arc::clone(&group))),
                    rx: Box::new(RxQueue(Arc::clone(&group))),
                },
                irq_control: Box::new(IrqControl(Arc::clone(&group))),
                owner_startup: Some(Box::new(OwnerStartup(Arc::clone(&group)))),
                irq_endpoints: vec![NetHardIrqEndpoint::new(
                    IRQ_SOURCE0,
                    Box::new(IrqHandler {
                        interrupt,
                        state: Arc::clone(&group.irq),
                    }),
                )],
            }],
        })
    }
}

struct TxQueue<L: NetLocks>(Arc<PollGroup<L>>);

impl<L: NetLocks> ITxQueue for TxQueue<L> {
    fn id(&self) -> NetQueueId {
        QUEUE_ID0
    }

    fn config(&self) -> QueueConfig {
        queue_config()
    }

    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        self.0.with_task(|inner| inner.submit_tx(buffer))
    }

    fn reclaim(&mut self) -> Option<DmaBuffer> {
        self.0.with_task(NetInner::reclaim_tx)
    }
}

struct RxQueue<L: NetLocks>(Arc<PollGroup<L>>);

impl<L: NetLocks> IRxQueue for RxQueue<L> {
    fn id(&self) -> NetQueueId {
        QUEUE_ID0
    }

    fn config(&self) -> QueueConfig {
        queue_config()
    }

    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        self.0.with_task(|inner| inner.submit_rx(buffer))
    }

    fn reclaim(&mut self) -> Option<RxCompletion> {
        self.0.with_task(|inner| {
            let was_running = inner.running();
            let completion = inner.reclaim_rx();
            if was_running && inner.state == RunState::Faulted {
                // RX cannot return a fault through the completion interface.
                // Stop here rather than waiting for a poll round to go idle.
                let _ = self.0.stop_faulted(inner);
            }
            completion
        })
    }
}

struct IrqControl<L: NetLocks>(Arc<PollGroup<L>>);

impl<L: NetLocks> NetPollIrqControl for IrqControl<L> {
    fn quiesce(&mut self) -> Result<(), NetError> {
        self.0.quiesce()
    }

    fn shutdown(&mut self) -> Result<(), NetError> {
        self.0.shutdown()
    }

    fn rearm_and_check(&mut self, _now_nanos: u64) -> Result<NetRearmResult, NetError> {
        self.0.rearm_and_check()
    }
}

struct OwnerStartup<L: NetLocks>(Arc<PollGroup<L>>);

impl<L: NetLocks> NetOwnerStartup for OwnerStartup<L> {
    fn start(&mut self, _now_nanos: u64) -> Result<NetOwnerStartupProgress, NetError> {
        self.0.with_task(NetInner::start)
    }

    fn advance(&mut self, now_nanos: u64) -> Result<NetOwnerStartupProgress, NetError> {
        self.start(now_nanos)
    }

    fn cancel(&mut self) -> Result<(), NetError> {
        self.0.shutdown()
    }
}

struct IrqHandler {
    interrupt: Interrupt,
    state: Arc<IrqState>,
}

impl NetHardIrqHandler for IrqHandler {
    fn handle_irq(&mut self) -> NetHardIrqResult {
        let status = self.interrupt.ack();
        let mut snapshot = NetIrqSnapshot::empty();
        if status.contains(InterruptStatus::QUEUE_INTERRUPT) {
            snapshot = NetIrqSnapshot::all_queue_work();
        }
        if status.contains(InterruptStatus::DEVICE_CONFIGURATION_INTERRUPT) {
            self.state
                .configuration_changed
                .store(true, Ordering::Release);
            snapshot = snapshot.union(NetIrqSnapshot::ERROR);
        }
        if snapshot == NetIrqSnapshot::empty() {
            return NetHardIrqResult::Spurious;
        }
        self.state.notifications.mask();
        self.state.pending.store(true, Ordering::Release);
        NetHardIrqResult::Schedule(snapshot)
    }
}

/// The lifetime guard is intentionally erased: the IRQ endpoint can keep the
/// ring allocations alive, but cannot reach the task mutex or packet state.
struct IrqState {
    notifications: NotificationMask,
    pending: AtomicBool,
    configuration_changed: AtomicBool,
    _ring_lifetime: Arc<dyn Send + Sync>,
}

/// Independently movable RDIF task endpoints serialize access to one group
/// owner. In production these endpoints all run on the same pinned CPU.
struct PollGroup<L: NetLocks> {
    irq: Arc<IrqState>,
    task: Arc<L::Mutex<NetInner>>,
}

impl<L: NetLocks> PollGroup<L> {
    fn new(inner: NetInner) -> Arc<Self> {
        let backing = inner.backing.as_ref().expect("new group has queue backing");
        // SAFETY: the two rings move into `task`, whose allocation `irq`
        // retains. No other CPU accessor touches these notification words.
        let notifications = unsafe { NotificationMask::new(&backing.rx, &backing.tx) };
        notifications.mask();
        let task = Arc::new(L::Mutex::new(inner));
        let irq = Arc::new(IrqState {
            notifications,
            pending: AtomicBool::new(false),
            configuration_changed: AtomicBool::new(false),
            _ring_lifetime: task.clone(),
        });
        Arc::new(Self { irq, task })
    }

    fn with_task<R>(&self, f: impl FnOnce(&mut NetInner) -> R) -> R {
        let mut inner = self.task.lock();
        let result = f(&mut inner);
        if matches!(
            inner.state,
            RunState::Faulted | RunState::Stopped | RunState::Unconfirmed
        ) {
            self.irq.notifications.mask();
        }
        result
    }

    fn shutdown(&self) -> Result<(), NetError> {
        self.with_task(|inner| {
            self.irq.notifications.mask();
            inner.stop()
        })
    }

    fn quiesce(&self) -> Result<(), NetError> {
        // Called before the first queue operation of an owner round, even if
        // the IRQ only reported a configuration change and no packets.
        self.irq.notifications.mask();
        self.with_task(|inner| {
            if self.irq.configuration_changed.swap(false, Ordering::AcqRel) {
                inner.check_device_status();
            }
            self.stop_faulted(inner)
        })
    }

    fn stop_faulted(&self, inner: &mut NetInner) -> Result<(), NetError> {
        if inner.state != RunState::Faulted {
            return Ok(());
        }
        self.irq.notifications.mask();
        // Any later hard IRQ owns only the ISR and atomic flag words. Their
        // backing survives the reset and remains live until the IRQ is dropped.
        inner.stop()?;
        Err(NetError::Stopped)
    }

    fn rearm_and_check(&self) -> Result<NetRearmResult, NetError> {
        self.with_task(|inner| {
            if !inner.running() {
                return Err(NetError::Stopped);
            }
            inner.check_device_status();
            self.stop_faulted(inner)?;
            let backing = inner.backing.as_ref().ok_or(NetError::Stopped)?;
            Ok(self.arm_and_check(|| backing.rx.used_count() != 0 || backing.tx.used_count() != 0))
        })
    }

    fn arm_and_check(&self, has_completion: impl FnOnce() -> bool) -> NetRearmResult {
        // Old hints are superseded by the used indices. An IRQ during
        // enable may remask either ring: the latch forces both masked
        // again and another round. A later IRQ schedules that round itself.
        self.irq.pending.swap(false, Ordering::AcqRel);
        self.irq.notifications.enable();
        mbarrier::mb();
        let pending = has_completion();
        let interrupted = self.irq.pending.swap(false, Ordering::AcqRel);
        if pending || interrupted {
            self.irq.notifications.mask();
            NetRearmResult::WorkPending(NetIrqSnapshot::all_queue_work())
        } else {
            NetRearmResult::Idle
        }
    }
}

impl<L: NetLocks> Drop for PollGroup<L> {
    fn drop(&mut self) {
        // No task endpoint can re-enable the flags. An independently alive
        // IRQ callback can still mask them and retains their allocations.
        self.irq.notifications.mask();
    }
}

/// The first driver-area word is the split-ring notification flag; the device
/// only reads it. No task borrows the flags via the ring API after construction.
struct NotificationMask([NonNull<u16>; 2]);

// SAFETY: the heap-backed ring areas remain at fixed addresses while IrqState
// retains the backing. Every CPU access to these two words uses AtomicU16.
unsafe impl Send for NotificationMask {}
// SAFETY: concurrent CPU accesses to the flags are atomic; no reference to
// the ring or mutable descriptor state is held in this capability.
unsafe impl Sync for NotificationMask {}

impl NotificationMask {
    /// # Safety
    /// Both rings must outlive the mask and all of its uses. The caller must
    /// ensure there are no non-atomic CPU accesses to these two flags.
    unsafe fn new(rx: &SplitRing<QUEUE_SIZE>, tx: &SplitRing<QUEUE_SIZE>) -> Self {
        Self([rx.driver_flags(), tx.driver_flags()])
    }

    fn mask(&self) {
        self.set(false);
        mbarrier::mb();
    }

    fn enable(&self) {
        self.set(true);
    }

    fn set(&self, enabled: bool) {
        const NO_INTERRUPT: u16 = 1_u16.to_le();
        for flag in self.0 {
            // SAFETY: the split-ring driver area is aligned for a 16-bit
            // access and the live group retains its allocation.
            let flags = unsafe { AtomicU16::from_ptr(flag.as_ptr()) };
            if enabled {
                flags.fetch_and(!NO_INTERRUPT, Ordering::Release);
            } else {
                flags.fetch_or(NO_INTERRUPT, Ordering::Release);
            }
        }
    }
}

fn queue_config() -> QueueConfig {
    QueueConfig {
        dma_mask: u64::MAX,
        align: BUFFER_ALIGN,
        buf_size: BUFFER_SIZE,
        ring_size: RING_SIZE,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RunState {
    Prepared,
    Running,
    Faulted,
    Stopped,
    Unconfirmed,
}

enum PacketQueue {
    Tx,
    Rx,
}

struct NetInner {
    dma: DeviceDma,
    header_len: usize,
    state: RunState,
    // Kept even after successful reset because the IRQ mask borrows the ring
    // flag words. Completed packet pools need not wait for the last group Arc.
    backing: Option<NetBacking>,
}

impl NetInner {
    fn start(&mut self) -> Result<NetOwnerStartupProgress, NetError> {
        match self.state {
            RunState::Prepared => {}
            RunState::Running => return Ok(NetOwnerStartupProgress::Ready),
            _ => return Err(NetError::Stopped),
        }
        let backing = self.backing.as_mut().ok_or(NetError::Stopped)?;
        if let Err(error) = backing.device.finish() {
            self.state = RunState::Faulted;
            log::warn!("virtio-net: device failed owner startup: {error:?}");
            return Err(NetError::DeviceNotPresent);
        }
        // RDIF calls owner startup only after the action has been registered
        // and enabled on the fixed CPU. The ring flags are still masked.
        if let Err(error) = backing.set_irq_masked(false) {
            self.state = RunState::Faulted;
            return Err(error);
        }
        self.state = RunState::Running;
        Ok(NetOwnerStartupProgress::Ready)
    }

    fn running(&self) -> bool {
        self.state == RunState::Running
    }

    fn check_device_status(&mut self) {
        if self.running()
            && self
                .backing
                .as_ref()
                .is_some_and(|backing| backing.device.needs_reset())
        {
            log::warn!("virtio-net: device status requires reset");
            self.state = RunState::Faulted;
        }
    }

    fn stop(&mut self) -> Result<(), NetError> {
        let backing = self
            .backing
            .as_mut()
            .ok_or(NetError::DmaShutdownUnconfirmed)?;
        let masked = backing.set_irq_masked(true);
        if self.state == RunState::Stopped {
            return masked;
        }
        // A failed platform mask does not establish a DMA stop, nor should it
        // prevent an attempt to obtain one. Report failure even if reset works.
        self.state = RunState::Unconfirmed;
        if let Err(error) = backing.device.reset() {
            log::error!("virtio-net: DMA shutdown not confirmed: {error:?}");
            return Err(NetError::DmaShutdownUnconfirmed);
        }
        self.state = RunState::Stopped;
        // SAFETY: reset readback proved the device can no longer reach either
        // ring or any packet. These tokens return to the pool unread.
        unsafe {
            backing.tx_inflight.complete_after_stop();
            backing.rx_inflight.complete_after_stop();
            if let Some(buffer) = backing.orphan.take() {
                buffer.complete_from_cpu_after_stop();
            }
        }
        masked
    }

    fn submit_tx(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        if !self.running() {
            return Err(SubmitError::new(buffer, NetError::Stopped));
        }
        // The address this chain publishes is only meaningful if the buffer came
        // from this device's own capability: a token from another scope names memory
        // the device never agreed to reach, whatever its device address says.
        let len = buffer.len();
        if len == 0 {
            // A zero-length buffer cannot be expressed by a descriptor, and this
            // device type never transmits an empty frame.
            return Err(SubmitError::new(buffer, NetError::InvalidParts));
        }
        if let Err(error) = buffer.validate_for_device(
            &self.dma,
            len,
            NonZeroUsize::MIN,
            dma_api::DmaDirection::ToDevice,
        ) {
            return Err(SubmitError::new(buffer, error));
        }
        let header_len = self.header_len;
        let Some(backing) = self.backing.as_mut() else {
            return Err(SubmitError::new(buffer, NetError::Stopped));
        };
        let header = match Buffer::new(backing.tx_header.dma_addr(), header_len, false) {
            Ok(header) => header,
            Err(error) => return Err(SubmitError::new(buffer, map_net_error(error))),
        };
        let packet = match Buffer::new(DmaAddr::from(buffer.bus_addr()), len, false) {
            Ok(packet) => packet,
            Err(error) => return Err(SubmitError::new(buffer, map_net_error(error))),
        };
        if let Err(error) = buffer.prepare_and_mark_in_flight() {
            return Err(SubmitError::new(buffer, error));
        }
        // SAFETY: the header is a read-only constant the device never writes, and
        // the packet buffer stays owned by `tx_inflight` until the token this
        // chain publishes is reclaimed. Both name device ranges of the capability
        // that created the ring and the packet pool.
        let token = match unsafe { backing.tx.add(&[header, packet]) } {
            Ok(token) => token,
            Err(error) => {
                // SAFETY: `add` failed before publishing the TX chain to hardware.
                unsafe { buffer.rollback_unpublished_to_cpu() };
                return Err(SubmitError::new(buffer, map_net_error(error)));
            }
        };
        Self::register_published(backing, &mut self.state, PacketQueue::Tx, token, buffer);
        Ok(())
    }

    fn reclaim_tx(&mut self) -> Option<DmaBuffer> {
        if !self.running() {
            return None;
        }
        let backing = self.backing.as_mut()?;
        let tx = &mut backing.tx;
        let inflight = &backing.tx_inflight;
        // The transmit report carries no length contract: a device may report
        // bytes it did not write, and no status byte follows the frame, so only
        // the identifier decides which packet completed. The ownership check runs
        // before the used entry is consumed, so a token this queue already retired
        // retires nothing.
        let (token, _) = match tx.reclaim_next(None, |token| inflight.owns(token)) {
            Ok(entry) => entry,
            Err(Error::NotReady) => return None,
            Err(error) => {
                log::warn!("virtio-net: transmit queue refused a completion: {error:?}");
                self.state = RunState::Faulted;
                return None;
            }
        };
        let buffer = backing.tx_inflight.take(token)?;
        // SAFETY: `reclaim_next` retired this TX descriptor chain from hardware ownership.
        unsafe { buffer.complete_tx() };
        Some(buffer)
    }

    fn submit_rx(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        if !self.running() {
            return Err(SubmitError::new(buffer, NetError::Stopped));
        }
        // The published descriptor must name memory this device may reach, which is
        // exactly the memory its own capability produced.
        // The descriptor below spans the whole allocation, because the device decides
        // where inside it the frame ends. A buffer of any other size would make the
        // receive bound describe space the device was never given.
        if buffer.capacity() != BUFFER_SIZE || buffer.len() != BUFFER_SIZE {
            return Err(SubmitError::new(buffer, NetError::InvalidParts));
        }
        if let Err(error) = buffer.validate_for_device(
            &self.dma,
            BUFFER_SIZE,
            NonZeroUsize::MIN,
            dma_api::DmaDirection::FromDevice,
        ) {
            return Err(SubmitError::new(buffer, error));
        }
        let Some(backing) = self.backing.as_mut() else {
            return Err(SubmitError::new(buffer, NetError::Stopped));
        };
        // Without mergeable buffers a device delivers one frame in exactly one
        // buffer, so the header and the frame share this descriptor.
        let descriptor = match Buffer::new(DmaAddr::from(buffer.bus_addr()), BUFFER_SIZE, true) {
            Ok(descriptor) => descriptor,
            Err(error) => return Err(SubmitError::new(buffer, map_net_error(error))),
        };
        if let Err(error) = buffer.prepare_and_mark_in_flight() {
            return Err(SubmitError::new(buffer, error));
        }
        // SAFETY: the descriptor names the device range of this buffer, which
        // stays owned by `rx_inflight` until the token is reclaimed.
        let token = match unsafe { backing.rx.add(&[descriptor]) } {
            Ok(token) => token,
            Err(error) => {
                // SAFETY: `add` failed before publishing the RX chain to hardware.
                unsafe { buffer.rollback_unpublished_to_cpu() };
                return Err(SubmitError::new(buffer, map_net_error(error)));
            }
        };
        Self::register_published(backing, &mut self.state, PacketQueue::Rx, token, buffer);
        Ok(())
    }

    fn reclaim_rx(&mut self) -> Option<RxCompletion> {
        if !self.running() {
            return None;
        }
        let header_len = self.header_len;
        let backing = self.backing.as_mut()?;
        let rx = &mut backing.rx;
        let inflight = &backing.rx_inflight;
        // The used entry must describe a write inside the published descriptor.
        // Reject an invalid completion before either the ring or the token
        // table changes ownership. In-bounds malformed frames may be recycled.
        let (token, reported) =
            match rx.reclaim_next(Some(BUFFER_SIZE as u32), |token| inflight.owns(token)) {
                Ok(entry) => entry,
                Err(Error::NotReady) => return None,
                Err(error) => {
                    log::warn!("virtio-net: receive queue refused a completion: {error:?}");
                    self.state = RunState::Faulted;
                    return None;
                }
            };
        let mut buffer = backing.rx_inflight.take(token)?;
        // The device writes the header and payload. Finish this handoff
        // before reading the header or moving payload bytes in place.
        // SAFETY: `reclaim_next` retired the chain. A device may have written
        // more than used.len (VirtIO 1.2 §2.6.8.1); reclaim the entire posted
        // range, but expose only the checked prefix to the parser below.
        unsafe { buffer.complete_for_cpu(BUFFER_SIZE) };
        // The runtime expects the payload at offset zero. Only inspect
        // header fields covered by the completion, then strip the header.
        let packet_len = buffer.write_with_cpu(|bytes| {
            if reported < header_len as u32 {
                return None;
            }
            let len =
                received_frame_len(&bytes[..HEADER_PREFIX], reported, bytes.len(), header_len)?;
            bytes.copy_within(header_len..header_len + len, 0);
            Some(len)
        });
        let Some(packet_len) = packet_len else {
            self.recycle_rx(buffer);
            return None;
        };
        if let Err(error) = buffer.set_len(packet_len) {
            log::warn!("virtio-net: cannot record the received length: {error:?}");
            self.recycle_rx(buffer);
            return None;
        }
        Some(RxCompletion::from_cpu(buffer, packet_len))
    }

    /// Publishes a receive buffer again after a completion carried no usable frame.
    ///
    /// The ring already retired that chain, but the runtime's posted count still
    /// includes this buffer, so publishing it again in the same call keeps that count
    /// true instead of leaving a posted slot nobody owns. The queue has room for it by
    /// construction: the reclamation this follows just released one descriptor and
    /// one slot. A refusal is reported, never retried in a loop.
    fn recycle_rx(&mut self, buffer: DmaBuffer) {
        if let Err(error) = self.submit_rx(buffer) {
            log::error!(
                "virtio-net: cannot recycle receive buffer: {:?}",
                error.error()
            );
            self.state = RunState::Faulted;
        }
    }

    fn register_published(
        backing: &mut NetBacking,
        state: &mut RunState,
        queue: PacketQueue,
        token: u16,
        buffer: DmaBuffer,
    ) {
        let (ring, inflight, name) = match queue {
            PacketQueue::Tx => (&backing.tx, &mut backing.tx_inflight, "TX"),
            PacketQueue::Rx => (&backing.rx, &mut backing.rx_inflight, "RX"),
        };
        if let Err(buffer) = inflight.try_insert(token, buffer) {
            // Publication already transferred ownership. Keep the buffer until
            // reset is confirmed and reject further submissions to either queue.
            log::error!("virtio-net: published {name} token already owned");
            backing.orphan = Some(buffer);
            *state = RunState::Faulted;
            return;
        }
        if ring.should_notify() {
            ring.notify();
        }
    }
}

impl Drop for NetInner {
    fn drop(&mut self) {
        if !matches!(self.state, RunState::Stopped | RunState::Unconfirmed) {
            let _ = self.stop();
        }
        let stopped = self.state == RunState::Stopped;
        if !stopped && let Some(mut backing) = self.backing.take() {
            // Last-resort isolation if a caller discards the group despite a
            // failed stop. Keep the DMA scope, rings and MMIO owners alive.
            backing.tx_inflight.quarantine_all();
            backing.rx_inflight.quarantine_all();
            if let Some(buffer) = &backing.orphan {
                buffer.quarantine();
            }
            core::mem::forget(backing);
        }
    }
}

struct NetBacking {
    device: Device,
    irq_mask: Option<TaskIrqMask>,
    rx: SplitRing<QUEUE_SIZE>,
    tx: SplitRing<QUEUE_SIZE>,
    tx_header: ContiguousBox<[u8; HEADER_LEN_MAX]>,
    tx_inflight: Inflight,
    rx_inflight: Inflight,
    // A published chain rejected by the private token table. This can only
    // happen once: the first failure permanently disables submission.
    orphan: Option<DmaBuffer>,
}

impl NetBacking {
    fn set_irq_masked(&mut self, masked: bool) -> Result<(), NetError> {
        match &mut self.irq_mask {
            Some(set_masked) => set_masked(masked),
            None => Ok(()),
        }
    }
}

/// Tokens of the chains one queue has published and not reclaimed.
///
/// A token is the descriptor index that starts its chain, so one slot per
/// descriptor bounds this table by the ring itself: publishing a chain stores its
/// buffer in that slot and reclaiming it takes the buffer out again, so a
/// submission allocates nothing and a queue that has published every slot it owns
/// reports `QueueFull` instead of growing.
struct Inflight {
    slots: Box<[Option<DmaBuffer>]>,
}

impl Inflight {
    fn new() -> Self {
        let slots = (0..QUEUE_SIZE)
            .map(|_| None)
            .collect::<alloc::vec::Vec<_>>();
        Self {
            slots: slots.into_boxed_slice(),
        }
    }

    /// Whether `token` is a chain this queue still holds.
    ///
    /// A completion naming anything else is not this owner's to retire, so the
    /// check runs before the used entry is consumed.
    fn owns(&self, token: u16) -> bool {
        self.slots
            .get(usize::from(token))
            .is_some_and(Option::is_some)
    }

    /// Takes ownership of `buffer` under the token its chain was published with.
    ///
    /// Hardware returns only slot numbers, so a slot must be drained (empty)
    /// before a new generation may reuse it.
    fn try_insert(&mut self, token: u16, buffer: DmaBuffer) -> Result<(), DmaBuffer> {
        let Some(entry) = self.slots.get_mut(usize::from(token)) else {
            return Err(buffer);
        };
        if entry.is_some() {
            return Err(buffer);
        }
        *entry = Some(buffer);
        Ok(())
    }

    /// Returns the buffer of the chain `token` names.
    fn take(&mut self, token: u16) -> Option<DmaBuffer> {
        self.slots.get_mut(usize::from(token))?.take()
    }

    /// Marks every still-in-flight token quarantined prior to leaking backing.
    fn quarantine_all(&mut self) {
        for slot in &mut self.slots {
            if let Some(buffer) = slot.as_ref() {
                buffer.quarantine();
            }
        }
    }

    /// Completes every still-in-flight token back to CPU ownership after a
    /// confirmed device reset so dropping the table returns slots to their pools.
    ///
    /// # Safety
    ///
    /// The caller must have confirmed the device reset completed so hardware can
    /// no longer read or write any descriptor buffer in this table.
    unsafe fn complete_after_stop(&mut self) {
        for slot in &mut self.slots {
            if let Some(buffer) = slot.take() {
                // SAFETY: caller confirmed the virtio device reset completed.
                unsafe { buffer.complete_from_cpu_after_stop() };
            }
        }
    }

    #[cfg(test)]
    fn in_flight_len(&self) -> usize {
        self.slots.iter().filter(|slot| slot.is_some()).count()
    }
}

/// Bytes of the frame one receive completion carries, when it carries one.
///
/// The reported length has to cover this layout's header and stay inside the
/// buffer the device was given, and, with no offload feature negotiated, the
/// header prefix has to be the all-zero one this driver expects: a device that
/// asks for a partial checksum or a segmentation this driver never accepted
/// cannot have produced a complete frame, so the completion is not a packet.
fn received_frame_len(
    prefix: &[u8],
    reported: u32,
    capacity: usize,
    header_len: usize,
) -> Option<usize> {
    if prefix.iter().any(|byte| *byte != 0) {
        return None;
    }
    let reported = reported as usize;
    let limit = capacity.min(BUFFER_SIZE);
    if reported <= header_len || reported > limit {
        return None;
    }
    Some(reported - header_len)
}

fn map_net_error(error: Error) -> NetError {
    match error {
        Error::QueueFull | Error::NotReady => NetError::Retry,
        Error::DmaError => NetError::NoMemory,
        Error::Unsupported => NetError::NotSupported,
        other => NetError::Other(Box::new(other)),
    }
}

#[cfg(test)]
mod tests;
