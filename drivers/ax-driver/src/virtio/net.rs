extern crate alloc;

use alloc::{boxed::Box, collections::BTreeMap, format, sync::Arc, vec};
use core::{
    cell::UnsafeCell,
    hint::spin_loop,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_sync::PreemptIrqSaveGuard;
use rd_net::{
    DmaBuffer, FixedNetControl, IRxQueue, ITxQueue, NetDevice, NetDeviceInfo, NetDeviceParts,
    NetError, NetHardIrqEndpoint, NetHardIrqHandler, NetHardIrqResult, NetIrqSnapshot,
    NetIrqSourceId, NetPollGroupId, NetPollGroupParts, NetPollIrqControl, NetQueueId,
    NetQueuePairParts, NetRearmResult, QueueConfig, RxCompletion, SubmitError, TxNotify,
    TxSubmitOptions,
};
use rdrive::{DriverGeneric, PlatformDevice, probe::OnProbeError};
#[cfg(feature = "pci")]
use virtio_drivers::transport::DeviceType;
use virtio_drivers::{
    Error as VirtIoError,
    device::net::VirtIONetRaw,
    transport::{InterruptStatus, Transport},
};

#[cfg(feature = "pci")]
use crate::{PciIrqRequirement, binding_info_from_pci};
use crate::{
    binding_info_from_fdt,
    net::PlatformDeviceNet,
    virtio::{self, VirtIoHalImpl, VirtIoTransport},
};

mod transport;
use transport::ResettableTransport;

const DEFAULT_QUEUE_SIZE: usize = 64;
const LARGE_QUEUE_SIZE: usize = 256;
const VIRTIO_NET_RX_QUEUE: u16 = 0;
const VIRTIO_NET_TX_QUEUE: u16 = 1;
const BUFFER_SIZE: usize = 2048;
const QUEUE_ID0: NetQueueId = NetQueueId::new(0);
const GROUP_ID0: NetPollGroupId = NetPollGroupId::new(0);
const IRQ_SOURCE0: NetIrqSourceId = NetIrqSourceId::new(0);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum VirtioNetQueueSize {
    Queue64,
    Queue256,
}

impl VirtioNetQueueSize {
    fn detect<T: VirtIoTransport>(
        transport: &mut ResettableTransport<T>,
    ) -> Result<Self, VirtIoError> {
        // VirtIO MMIO permits QueueNumMax reads only while the selected queue is
        // inactive. VirtIONetRaw will reset before setup, but the capability
        // probe happens first, so reset only when a stale RX/TX queue is active.
        if (transport.queue_used(VIRTIO_NET_RX_QUEUE) || transport.queue_used(VIRTIO_NET_TX_QUEUE))
            && !transport.reset()
        {
            return Err(VirtIoError::NotReady);
        }

        // Queue setup reselects explicit TX/RX indices, so these probes cannot
        // change the queues chosen by VirtIONetRaw::new.
        Ok(Self::from_limits(
            transport.max_queue_size(VIRTIO_NET_RX_QUEUE),
            transport.max_queue_size(VIRTIO_NET_TX_QUEUE),
        ))
    }

    fn from_limits(rx_max: u32, tx_max: u32) -> Self {
        if rx_max >= LARGE_QUEUE_SIZE as u32 && tx_max >= LARGE_QUEUE_SIZE as u32 {
            Self::Queue256
        } else {
            Self::Queue64
        }
    }
}

#[cfg(feature = "pci")]
crate::model_register!(
    name: "VirtIO Net",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci {
        on_probe: probe_pci,
    }],
);

struct VirtIoNetDevice<T: VirtIoTransport, const RING_SIZE: usize> {
    inner: Arc<VirtioNetInnerCell<T, RING_SIZE>>,
    rx_header_len: usize,
}

impl<T: VirtIoTransport, const RING_SIZE: usize> VirtIoNetDevice<T, RING_SIZE> {
    fn new(transport: ResettableTransport<T>) -> Result<Self, VirtIoError> {
        let mut raw = VirtIONetRaw::<VirtIoHalImpl, ResettableTransport<T>, RING_SIZE>::new(
            transport.clone(),
        )?;
        raw.disable_interrupts();
        let mut header = [0_u8; 16];
        let rx_header_len = raw.fill_buffer_header(&mut header)?;
        Ok(Self {
            inner: Arc::new(VirtioNetInnerCell::new(NetInner::new(raw, transport))),
            rx_header_len,
        })
    }
}

impl<T: VirtIoTransport, const RING_SIZE: usize> DriverGeneric for VirtIoNetDevice<T, RING_SIZE> {
    fn name(&self) -> &str {
        "virtio-net"
    }
}

impl<T: VirtIoTransport + 'static, const RING_SIZE: usize> NetDevice
    for VirtIoNetDevice<T, RING_SIZE>
{
    fn into_parts(self: Box<Self>) -> Result<NetDeviceParts, NetError> {
        let rx_header_len = self.rx_header_len;
        let inner = self.inner;
        let mac = inner.with_task(|state| state.raw.mac_address());

        Ok(NetDeviceParts {
            info: NetDeviceInfo::new("virtio-net", mac),
            control: Box::new(FixedNetControl::new(mac)),
            wifi_control: None,
            poll_groups: vec![NetPollGroupParts {
                id: GROUP_ID0,
                queues: NetQueuePairParts {
                    tx: Box::new(NetTxQueue {
                        inner: Arc::clone(&inner),
                    }),
                    rx: Box::new(NetRxQueue {
                        inner: Arc::clone(&inner),
                        rx_header_len,
                    }),
                },
                irq_control: Box::new(VirtioNetIrqControl {
                    inner: Arc::clone(&inner),
                }),
                owner_startup: None,
                irq_endpoints: vec![NetHardIrqEndpoint::new(
                    IRQ_SOURCE0,
                    Box::new(VirtioNetIrqHandler { inner }),
                )],
            }],
        })
    }
}

enum SelectedVirtIoNetDevice<T: VirtIoTransport> {
    Queue64(VirtIoNetDevice<T, DEFAULT_QUEUE_SIZE>),
    Queue256(VirtIoNetDevice<T, LARGE_QUEUE_SIZE>),
}

impl<T: VirtIoTransport> DriverGeneric for SelectedVirtIoNetDevice<T> {
    fn name(&self) -> &str {
        "virtio-net"
    }
}

impl<T: VirtIoTransport + 'static> NetDevice for SelectedVirtIoNetDevice<T> {
    fn into_parts(self: Box<Self>) -> Result<NetDeviceParts, NetError> {
        match *self {
            Self::Queue64(device) => NetDevice::into_parts(Box::new(device)),
            Self::Queue256(device) => NetDevice::into_parts(Box::new(device)),
        }
    }
}

struct VirtioNetInnerCell<T: VirtIoTransport, const RING_SIZE: usize> {
    inner: UnsafeCell<NetInner<T, RING_SIZE>>,
    access_active: AtomicBool,
    irq_ack_pending: AtomicBool,
}

unsafe impl<T: VirtIoTransport, const RING_SIZE: usize> Send for VirtioNetInnerCell<T, RING_SIZE> {}
unsafe impl<T: VirtIoTransport, const RING_SIZE: usize> Sync for VirtioNetInnerCell<T, RING_SIZE> {}

impl<T: VirtIoTransport, const RING_SIZE: usize> VirtioNetInnerCell<T, RING_SIZE> {
    fn new(inner: NetInner<T, RING_SIZE>) -> Self {
        Self {
            inner: UnsafeCell::new(inner),
            access_active: AtomicBool::new(false),
            irq_ack_pending: AtomicBool::new(false),
        }
    }

    fn queue_config(&self) -> QueueConfig {
        QueueConfig {
            dma_mask: u64::MAX,
            align: 0x1000,
            buf_size: BUFFER_SIZE,
            ring_size: RING_SIZE,
        }
    }

    fn with_task<R>(&self, f: impl FnOnce(&mut NetInner<T, RING_SIZE>) -> R) -> R {
        let _guard = PreemptIrqSaveGuard::new();
        let _active = VirtioNetAccessGuard::enter_task(&self.access_active);
        // SAFETY: `access_active` serializes all mutable access to the shared
        // raw transport. Task-side callers also keep local IRQ/preemption off.
        let inner = unsafe { &mut *self.inner.get() };
        self.flush_pending_irq_ack(inner);
        let ret = f(inner);
        self.flush_pending_irq_ack(inner);
        ret
    }

    fn try_with_irq<R>(&self, f: impl FnOnce(&mut NetInner<T, RING_SIZE>) -> R) -> Option<R> {
        let _active = VirtioNetAccessGuard::try_enter_irq(&self.access_active)?;
        // SAFETY: `access_active` serializes IRQ-side access with task-side
        // queue operations. IRQ context never waits for task-side access.
        Some(f(unsafe { &mut *self.inner.get() }))
    }

    fn handle_irq(&self) -> NetHardIrqResult {
        let Some(queue_interrupt) = self.try_with_irq(|inner| {
            self.irq_ack_pending.store(false, Ordering::Release);
            let queue_interrupt = inner
                .raw
                .ack_interrupt()
                .contains(InterruptStatus::QUEUE_INTERRUPT);
            if queue_interrupt {
                inner.raw.disable_interrupts();
            }
            queue_interrupt
        }) else {
            return irq_gate_miss(&self.irq_ack_pending);
        };

        if !queue_interrupt {
            return NetHardIrqResult::Spurious;
        }
        NetHardIrqResult::Schedule(NetIrqSnapshot::all_queue_work())
    }

    fn flush_pending_irq_ack(&self, inner: &mut NetInner<T, RING_SIZE>) {
        if self.irq_ack_pending.swap(false, Ordering::AcqRel) {
            let _ = inner.raw.ack_interrupt();
        }
    }
}

fn irq_gate_miss(irq_ack_pending: &AtomicBool) -> NetHardIrqResult {
    irq_ack_pending.store(true, Ordering::Release);
    NetHardIrqResult::ProbeDeferred
}

struct VirtioNetAccessGuard<'a>(&'a AtomicBool);

impl<'a> VirtioNetAccessGuard<'a> {
    fn enter_task(active: &'a AtomicBool) -> Self {
        Self::enter(active)
    }

    fn try_enter_irq(active: &'a AtomicBool) -> Option<Self> {
        active
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
            .then_some(Self(active))
    }

    fn enter(active: &'a AtomicBool) -> Self {
        while active
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            spin_loop();
        }
        Self(active)
    }
}

struct VirtioNetIrqHandler<T: VirtIoTransport, const RING_SIZE: usize> {
    inner: Arc<VirtioNetInnerCell<T, RING_SIZE>>,
}

impl<T: VirtIoTransport + 'static, const RING_SIZE: usize> NetHardIrqHandler
    for VirtioNetIrqHandler<T, RING_SIZE>
{
    fn handle_irq(&mut self) -> NetHardIrqResult {
        self.inner.handle_irq()
    }
}

struct VirtioNetIrqControl<T: VirtIoTransport, const RING_SIZE: usize> {
    inner: Arc<VirtioNetInnerCell<T, RING_SIZE>>,
}

impl<T: VirtIoTransport + 'static, const RING_SIZE: usize> NetPollIrqControl
    for VirtioNetIrqControl<T, RING_SIZE>
{
    fn quiesce(&mut self) -> Result<(), NetError> {
        self.inner.with_task(|inner| inner.raw.disable_interrupts());
        Ok(())
    }

    fn shutdown(&mut self) -> Result<(), NetError> {
        self.inner.with_task(|inner| {
            inner.raw.disable_interrupts();
            if inner.transport.reset() {
                Ok(())
            } else {
                // IRQ masking is insufficient. Keep all DMA backing alive if
                // the device has not acknowledged reset before this returns.
                Err(NetError::DmaShutdownUnconfirmed)
            }
        })
    }

    fn rearm_and_check(&mut self, _now_nanos: u64) -> Result<NetRearmResult, NetError> {
        let pending = self.inner.with_task(|inner| {
            inner.raw.enable_interrupts();
            let interrupt = inner
                .raw
                .ack_interrupt()
                .contains(InterruptStatus::QUEUE_INTERRUPT);
            interrupt || inner.has_pending_completion()
        });
        if pending {
            self.inner.with_task(|inner| inner.raw.disable_interrupts());
            Ok(NetRearmResult::WorkPending(NetIrqSnapshot::all_queue_work()))
        } else {
            Ok(NetRearmResult::Idle)
        }
    }
}

impl Drop for VirtioNetAccessGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct NetInner<T: VirtIoTransport, const RING_SIZE: usize> {
    raw: VirtIONetRaw<VirtIoHalImpl, ResettableTransport<T>, RING_SIZE>,
    transport: ResettableTransport<T>,
    tx_inflight: BTreeMap<u16, TxInflight>,
    rx_inflight: BTreeMap<u16, RxInflight>,
}

unsafe impl<T: VirtIoTransport, const RING_SIZE: usize> Send for NetInner<T, RING_SIZE> {}

impl<T: VirtIoTransport, const RING_SIZE: usize> NetInner<T, RING_SIZE> {
    fn new(
        raw: VirtIONetRaw<VirtIoHalImpl, ResettableTransport<T>, RING_SIZE>,
        transport: ResettableTransport<T>,
    ) -> Self {
        Self {
            raw,
            transport,
            tx_inflight: BTreeMap::new(),
            rx_inflight: BTreeMap::new(),
        }
    }

    fn submit_tx(&mut self, buffer: DmaBuffer, notify: TxNotify) -> Result<(), SubmitError> {
        let _tx_notify = self.transport.begin_tx_notify(notify);
        let mut header = [0_u8; 16];
        let header_len = match self.raw.fill_buffer_header(&mut header) {
            Ok(header_len) => header_len,
            Err(error) => return Err(SubmitError::new(buffer, map_net_error(error))),
        };
        let packet_len = buffer.len();
        let mut staging = alloc::vec![0; header_len + packet_len];
        let header_len = match self.raw.fill_buffer_header(&mut staging) {
            Ok(header_len) => header_len,
            Err(error) => return Err(SubmitError::new(buffer, map_net_error(error))),
        };
        buffer.read_with_cpu(packet_len, |packet| {
            staging[header_len..header_len + packet_len].copy_from_slice(packet);
        });
        let token = match unsafe { self.raw.transmit_begin(&staging) } {
            Ok(token) => token,
            Err(error) => return Err(SubmitError::new(buffer, map_net_error(error))),
        };
        self.tx_inflight
            .insert(token, TxInflight { buffer, staging });
        Ok(())
    }

    fn flush_tx(&mut self) {
        self.transport.flush_deferred_tx();
    }

    fn reclaim_tx(&mut self) -> Option<DmaBuffer> {
        let token = self.raw.poll_transmit()?;
        let completed = {
            let inflight = self.tx_inflight.get(&token)?;
            // SAFETY: The token came from `poll_transmit`, and the task/IRQ
            // gate keeps the staging buffer stable until completion returns.
            unsafe { self.raw.transmit_complete(token, &inflight.staging) }
        };
        if completed.is_err() {
            return None;
        }
        self.tx_inflight
            .remove(&token)
            .map(|inflight| inflight.buffer)
    }

    fn submit_rx(&mut self, mut buffer: DmaBuffer) -> Result<(), SubmitError> {
        let capacity = buffer.capacity();
        if let Err(error) = buffer.set_len(capacity) {
            return Err(SubmitError::new(buffer, error));
        }

        let submit_result = {
            // SAFETY: The task/IRQ gate excludes concurrent queue access, and
            // `buffer` uniquely owns the allocation submitted for this token.
            let rx_buffer =
                unsafe { core::slice::from_raw_parts_mut(buffer.as_ptr().as_ptr(), capacity) };
            // SAFETY: `rx_buffer` is the full allocation previously submitted
            // to the receive queue, and the device does not access it until the
            // descriptor is made available by this call.
            unsafe { self.raw.receive_begin(rx_buffer) }
        };
        let token = match submit_result {
            Ok(token) => token,
            Err(error) => return Err(SubmitError::new(buffer, map_net_error(error))),
        };
        self.rx_inflight.insert(token, RxInflight { buffer });
        Ok(())
    }

    fn begin_rx_refill(&mut self) {
        self.transport.begin_rx_refill();
    }

    fn flush_rx(&mut self) {
        self.transport.flush_deferred_rx();
    }

    fn reclaim_rx(&mut self) -> Option<RxCompletion> {
        let token = self.raw.poll_receive()?;
        let result = {
            let inflight = self.rx_inflight.get(&token)?;
            // SAFETY: `inflight` uniquely owns the allocation, and the
            // task/IRQ gate excludes concurrent queue access.
            let rx_buffer = unsafe {
                core::slice::from_raw_parts_mut(
                    inflight.buffer.as_ptr().as_ptr(),
                    inflight.buffer.capacity(),
                )
            };
            // SAFETY: `token` came from `poll_receive`, `rx_buffer` is the same
            // allocation originally passed for that token, and no concurrent
            // queue operation can recycle the descriptor during this call.
            unsafe { self.raw.receive_complete(token, rx_buffer) }
        };

        match result {
            Ok((header_len, packet_len)) => {
                // Return the complete device-written length so the runtime can
                // synchronize it for the CPU before removing the fixed
                // virtio-net header reported by `IRxQueue::rx_prefix_len`.
                let total_len = header_len.saturating_add(packet_len);
                let inflight = self.rx_inflight.remove(&token)?;
                Some(RxCompletion {
                    buffer: inflight.buffer,
                    packet_len: total_len,
                })
            }
            Err(VirtIoError::IoError) => {
                // `receive_complete` already popped a descriptor whose used
                // length was shorter than the virtio-net header.
                let inflight = self.rx_inflight.remove(&token)?;
                Some(RxCompletion {
                    buffer: inflight.buffer,
                    packet_len: 0,
                })
            }
            Err(_) => None,
        }
    }

    fn has_pending_completion(&mut self) -> bool {
        // `VirtIONetRaw::poll_*` are non-consuming used-ring probes backed by
        // `VirtQueue::peek_used`. Queue reclaim remains the only path that
        // calls `*_complete` and releases the corresponding inflight token.
        self.raw.poll_receive().is_some() || self.raw.poll_transmit().is_some()
    }
}

struct NetTxQueue<T: VirtIoTransport, const RING_SIZE: usize> {
    inner: Arc<VirtioNetInnerCell<T, RING_SIZE>>,
}

impl<T: VirtIoTransport, const RING_SIZE: usize> ITxQueue for NetTxQueue<T, RING_SIZE> {
    fn id(&self) -> NetQueueId {
        QUEUE_ID0
    }

    fn config(&self) -> QueueConfig {
        self.inner.queue_config()
    }

    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        self.inner
            .with_task(|inner| inner.submit_tx(buffer, TxNotify::Immediate))
    }

    fn submit_with_options(
        &mut self,
        buffer: DmaBuffer,
        options: TxSubmitOptions,
    ) -> Result<(), SubmitError> {
        if options.checksum.is_some() {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        }
        self.inner
            .with_task(|inner| inner.submit_tx(buffer, options.notify))
    }

    fn flush(&mut self) {
        self.inner.with_task(NetInner::flush_tx);
    }

    fn reclaim(&mut self) -> Option<DmaBuffer> {
        self.inner.with_task(NetInner::reclaim_tx)
    }
}

struct NetRxQueue<T: VirtIoTransport, const RING_SIZE: usize> {
    inner: Arc<VirtioNetInnerCell<T, RING_SIZE>>,
    rx_header_len: usize,
}

impl<T: VirtIoTransport, const RING_SIZE: usize> IRxQueue for NetRxQueue<T, RING_SIZE> {
    fn id(&self) -> NetQueueId {
        QUEUE_ID0
    }

    fn config(&self) -> QueueConfig {
        self.inner.queue_config()
    }

    fn rx_prefix_len(&self) -> usize {
        self.rx_header_len
    }

    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        self.inner.with_task(|inner| inner.submit_rx(buffer))
    }

    fn begin_refill(&mut self) {
        self.inner.with_task(NetInner::begin_rx_refill);
    }

    fn flush(&mut self) {
        self.inner.with_task(NetInner::flush_rx);
    }

    fn reclaim(&mut self) -> Option<RxCompletion> {
        self.inner.with_task(NetInner::reclaim_rx)
    }
}

struct TxInflight {
    buffer: DmaBuffer,
    staging: alloc::vec::Vec<u8>,
}

struct RxInflight {
    buffer: DmaBuffer,
}

#[cfg(feature = "pci")]
fn probe_pci(mut probe: rdrive::probe::pci::ProbePci<'_>) -> Result<(), OnProbeError> {
    let transport = crate::pci::take_virtio_transport(probe.endpoint_mut(), DeviceType::Network)?;
    register_pci_transport(probe, transport)
}

pub fn register_transport<T: Transport + 'static>(
    _plat_dev: PlatformDevice,
    _transport: T,
) -> Result<(), OnProbeError> {
    Err(OnProbeError::other(
        "static VirtIO net registration has no IRQ binding",
    ))
}

pub fn register_fdt_transport<T: Transport + 'static>(
    info: &rdrive::register::FdtInfo<'_>,
    plat_dev: PlatformDevice,
    transport: T,
) -> Result<(), OnProbeError> {
    let net = make_net(transport)?;
    let binding = binding_info_from_fdt(info)?;
    let dma = axklib::dma::device(dma_api::DmaDeviceInfo::new(
        dma_api::DmaDomainId::Direct,
        crate::binding_resolver::dma_coherency_from_fdt(info),
        dma_api::DmaConstraints::new(u64::MAX),
    ));
    plat_dev.register_net_with_info("virtio-net", net, dma, binding)?;
    log::info!("registered virtio network device with mandatory IRQ binding");
    Ok(())
}

#[cfg(feature = "pci")]
fn register_pci_transport<T: Transport + 'static>(
    probe: rdrive::probe::pci::ProbePci<'_>,
    transport: T,
) -> Result<(), OnProbeError> {
    let dma = crate::pci::device_dma(probe.info(), u64::MAX)?;
    let info = binding_info_from_pci(probe.info(), PciIrqRequirement::Required)?;
    let net = make_net(transport)?;
    probe
        .into_platform_device()
        .register_net_with_info("virtio-net", net, dma, info)?;
    log::info!("registered virtio network device with mandatory IRQ binding");
    Ok(())
}

fn make_net<T: Transport + 'static>(
    transport: T,
) -> Result<SelectedVirtIoNetDevice<T>, OnProbeError> {
    let mut transport = ResettableTransport::new(transport);
    let queue_size =
        VirtioNetQueueSize::detect(&mut transport).map_err(net_initialization_error)?;
    match queue_size {
        VirtioNetQueueSize::Queue64 => VirtIoNetDevice::new(transport)
            .map(SelectedVirtIoNetDevice::Queue64)
            .map_err(net_initialization_error),
        VirtioNetQueueSize::Queue256 => VirtIoNetDevice::new(transport)
            .map(SelectedVirtIoNetDevice::Queue256)
            .map_err(net_initialization_error),
    }
}

fn net_initialization_error(err: VirtIoError) -> OnProbeError {
    OnProbeError::other(format!(
        "failed to initialize static VirtIO net device: {err:?}"
    ))
}

fn map_net_error(err: VirtIoError) -> NetError {
    match err {
        VirtIoError::QueueFull | VirtIoError::NotReady => NetError::Retry,
        VirtIoError::DmaError => NetError::NoMemory,
        VirtIoError::Unsupported => NetError::NotSupported,
        other => NetError::Other(Box::new(rd_net::KError::Unknown(virtio::map_virtio_error(
            other,
        )))),
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::sync::atomic::{AtomicBool, Ordering};

    use rd_net::NetHardIrqResult;

    use super::{VirtioNetAccessGuard, VirtioNetQueueSize, irq_gate_miss};

    #[test]
    fn selects_256_only_when_rx_and_tx_queues_support_it() {
        use VirtioNetQueueSize::{Queue64, Queue256};

        assert_eq!(VirtioNetQueueSize::from_limits(256, 256), Queue256);
        assert_eq!(VirtioNetQueueSize::from_limits(256, 128), Queue64);
        assert_eq!(VirtioNetQueueSize::from_limits(128, 256), Queue64);
        assert_eq!(VirtioNetQueueSize::from_limits(128, 128), Queue64);
        assert_eq!(VirtioNetQueueSize::from_limits(64, 64), Queue64);
    }

    #[test]
    fn irq_access_returns_none_when_task_access_is_active() {
        let active = AtomicBool::new(false);
        let task_guard = VirtioNetAccessGuard::enter_task(&active);

        assert!(VirtioNetAccessGuard::try_enter_irq(&active).is_none());
        drop(task_guard);
        assert!(VirtioNetAccessGuard::try_enter_irq(&active).is_some());
    }

    #[test]
    fn skipped_irq_access_records_pending_ack_without_queue_event() {
        let access_active = AtomicBool::new(false);
        let irq_ack_pending = AtomicBool::new(false);
        let task_guard = VirtioNetAccessGuard::enter_task(&access_active);

        let result = if VirtioNetAccessGuard::try_enter_irq(&access_active).is_none() {
            irq_gate_miss(&irq_ack_pending)
        } else {
            NetHardIrqResult::Schedule(rd_net::NetIrqSnapshot::all_queue_work())
        };

        assert_eq!(result, NetHardIrqResult::ProbeDeferred);
        assert!(irq_ack_pending.load(Ordering::Acquire));
        drop(task_guard);
        assert!(VirtioNetAccessGuard::try_enter_irq(&access_active).is_some());
        assert!(irq_ack_pending.swap(false, Ordering::AcqRel));
        assert!(!irq_ack_pending.load(Ordering::Acquire));
    }
}
