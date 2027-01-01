//! VirtIO network queues shared by PCI and MMIO transports.
//!
//! Rings, the immutable transmit header and all packets use one device DMA
//! capability. Each transmit chain points at the header and the packet. Each
//! receive buffer holds one header and one frame, without merge or offload.
//! Queue memory stays with the owner until reset is confirmed.

extern crate alloc;

use alloc::{boxed::Box, format, sync::Arc, vec};
use core::{
    hint::spin_loop,
    num::NonZeroUsize,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_sync::RawSpinLock;
use ax_virtio_queue::{Buffer, SplitRing};
use dma_api::{ContiguousBox, DeviceDma, DmaAddr, DmaDirection, DmaSegment};
use rd_net::{
    DmaBuffer, FixedNetControl, IRxQueue, ITxQueue, NetDevice, NetDeviceInfo, NetDeviceParts,
    NetError, NetHardIrqEndpoint, NetHardIrqHandler, NetHardIrqResult, NetIrqSnapshot,
    NetIrqSourceId, NetOwnerStartup, NetOwnerStartupProgress, NetPollGroupId, NetPollGroupParts,
    NetPollIrqControl, NetQueueId, NetQueuePairParts, NetRearmResult, QueueConfig, RxCompletion,
    SubmitError,
};
use rdrive::{DriverGeneric, PlatformDevice, probe::OnProbeError};
use virtio_drivers::{
    Error as VirtIoError,
    transport::{DeviceStatus, InterruptStatus, Transport},
};

use super::map_virtio_error;
use crate::{binding_info_from_fdt, net::PlatformDeviceNet};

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

/// `VIRTIO_F_VERSION_1`, the feature a modern transport has to offer.
const FEATURE_VERSION_1: u64 = virtio_drivers::device::common::Feature::VERSION_1.bits();

/// Use the platform DMA domain when required by the transport.
const SUPPORTED_FEATURES: u64 = FEATURE_MAC | FEATURE_VERSION_1 | super::FEATURE_ACCESS_PLATFORM;

/// Guest page size the legacy MMIO layout expresses queue addresses in.
const GUEST_PAGE_SIZE: usize = 0x1000;

/// Status reads spent waiting for the device to acknowledge the initial reset.
const RESET_CONFIRM_READS: usize = 1024;

/// Time the shutdown path gives the device to confirm its reset.
const SHUTDOWN_CONFIRM_NANOS: u64 = 100_000_000;

const QUEUE_ID0: NetQueueId = NetQueueId::new(0);
const GROUP_ID0: NetPollGroupId = NetPollGroupId::new(0);
const IRQ_SOURCE0: NetIrqSourceId = NetIrqSourceId::new(0);

crate::model_register!(
    name: "VirtIO Net",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci { on_probe: probe_pci }],
);

fn probe_pci(mut probe: rdrive::probe::pci::ProbePci<'_>) -> Result<(), OnProbeError> {
    use virtio_drivers::transport::DeviceType;
    if crate::pci::virtio_endpoint_type(probe.endpoint()) != Some(DeviceType::Network) {
        return Err(OnProbeError::NotMatch);
    }
    let info = probe.info();
    let binding = crate::binding_info_from_pci(info, crate::PciIrqRequirement::Required)?;
    let transport = crate::pci::take_virtio_net_transport(probe.endpoint_mut())?;
    let (net, dma) = VirtioNet::new(transport, |platform| {
        if platform {
            return crate::pci::device_dma(&probe, u64::MAX);
        }
        if info.iommu.is_some() || !info.dma_coherent {
            return Err(OnProbeError::other(
                "virtio-net requires coherent guest RAM without ACCESS_PLATFORM",
            ));
        }
        super::bind_guest_dma("virtio-net")
    })?;
    probe
        .into_platform_device()
        .register_net_with_info("virtio-net", net, dma, binding)
}

/// Registers a VirtIO network transport discovered from an FDT node.
///
/// The FDT node supplies the interrupt binding and the DMA addressing, which
/// the shared VirtIO MMIO resolver turns into the requester the device uses.
/// At least one wired IRQ source is required.
///
/// # Errors
///
/// Returns [`OnProbeError`] if the network device cannot be initialized, the
/// FDT interrupt binding cannot be resolved, or the DMA binding is refused.
pub(super) fn register_fdt_transport<T: Transport + Send + 'static>(
    info: &rdrive::register::FdtInfo<'_>,
    plat_dev: PlatformDevice,
    transport: T,
) -> Result<(), OnProbeError> {
    let binding = binding_info_from_fdt(info)?;
    if binding.irq_sources().is_empty() {
        return Err(OnProbeError::other("virtio-net requires a wired IRQ"));
    }
    use crate::binding_resolver::{VirtioAddressing, bind_virtio_mmio_dma};
    let legacy = transport.requires_legacy_layout();
    let (net, dma) = VirtioNet::new(transport, |platform| {
        let addressing = if platform || legacy {
            VirtioAddressing::Platform
        } else {
            VirtioAddressing::GuestPhysical
        };
        bind_virtio_mmio_dma(info, addressing)
    })?;
    plat_dev.register_net_with_info("virtio-net", net, dma, binding)
}

fn map_net_error(err: VirtIoError) -> NetError {
    match err {
        VirtIoError::QueueFull | VirtIoError::NotReady => NetError::Retry,
        VirtIoError::DmaError => NetError::NoMemory,
        VirtIoError::Unsupported => NetError::NotSupported,
        other => NetError::Other(Box::new(rd_net::KError::Unknown(map_virtio_error(other)))),
    }
}

// Host protocol tests have no kernel context provider.
#[cfg(all(feature = "host-test", feature = "virtio-net"))]
mod host_context_ops {
    struct HostContextOps;

    // SAFETY: this host fixture does not run kernel preemption or IRQ handling.
    // No external CPU state is changed; every simulated enter has a paired exit.
    #[ax_sync::impl_extern_trait]
    unsafe impl ax_sync::context::ContextOps for HostContextOps {
        fn enter(_context: u8) -> ax_sync::context::ContextState {
            ax_sync::context::ContextState::new(0, 0)
        }

        unsafe fn exit(_context: u8, _state: ax_sync::context::ContextState) {}
    }
}

/// Confirms the device reports the reset status before initialization starts.
///
/// `Transport::begin_init` writes status zero and continues immediately, so it
/// never reads back whether the device finished resetting. The probe performs one
/// explicit reset and a bounded read-back first: the read count is fixed, so a
/// device that never reports zero fails the probe instead of keeping the boot in
/// an unbounded spin.
fn confirm_reset(transport: &mut impl Transport) -> Result<(), VirtIoError> {
    transport.set_status(DeviceStatus::empty());
    for _ in 0..RESET_CONFIRM_READS {
        if transport.get_status().is_empty() {
            return Ok(());
        }
        spin_loop();
    }
    Err(VirtIoError::NotReady)
}

/// Negotiates this driver's feature set on a device whose reset was confirmed.
///
/// The sequence never writes status zero again, so the acknowledgement below is
/// the one the device actually has to accept before any queue register is
/// programmed.
///
/// Legacy MMIO has no `FEATURES_OK` handshake, and its page frame numbers only
/// mean what this driver assumes once the guest page size is set, so the legacy
/// path keeps both without depending on the modern handshake.
fn begin_init_after_confirmed_reset(transport: &mut impl Transport) -> Result<u64, VirtIoError> {
    transport.set_status(DeviceStatus::ACKNOWLEDGE | DeviceStatus::DRIVER);
    let device_features = transport.read_device_features();
    let negotiated = device_features & SUPPORTED_FEATURES;
    transport.write_driver_features(negotiated);
    transport
        .set_status(DeviceStatus::ACKNOWLEDGE | DeviceStatus::DRIVER | DeviceStatus::FEATURES_OK);
    if !transport.requires_legacy_layout() {
        // VirtIO 1.2 section 3.1: a modern driver only proceeds with a feature
        // set the device accepted, and `VIRTIO_F_VERSION_1` is part of this one.
        let status = transport.get_status();
        if negotiated & FEATURE_VERSION_1 == 0 || !status.contains(DeviceStatus::FEATURES_OK) {
            transport.set_status(status | DeviceStatus::FAILED);
            return Err(VirtIoError::Unsupported);
        }
    }
    transport.set_guest_page_size(GUEST_PAGE_SIZE as u32);
    Ok(negotiated)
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

/// Bytes of the `virtio_net_hdr` the negotiated features require.
///
/// `VIRTIO_F_VERSION_1` is what selects the modern layout, and it is negotiated
/// exactly when the transport is not legacy.
fn negotiated_header_len(features: u64) -> usize {
    if features & FEATURE_VERSION_1 == 0 {
        HEADER_LEN_LEGACY
    } else {
        HEADER_LEN_MODERN
    }
}

/// One registered network device.
struct VirtioNet<T: Transport> {
    cell: Arc<NetCell<T>>,
}

impl<T: Transport> VirtioNet<T> {
    fn new(
        mut transport: T,
        bind: impl FnOnce(bool) -> Result<DeviceDma, OnProbeError>,
    ) -> Result<(Self, DeviceDma), OnProbeError> {
        let init_error =
            |error| OnProbeError::other(format!("virtio-net initialization: {error:?}"));
        confirm_reset(&mut transport).map_err(init_error)?;
        let features = begin_init_after_confirmed_reset(&mut transport).map_err(init_error)?;
        let dma = match bind(features & super::FEATURE_ACCESS_PLATFORM != 0) {
            Ok(dma) => dma,
            Err(error) => {
                transport.set_status(transport.get_status() | DeviceStatus::FAILED);
                return Err(error);
            }
        };
        let net = Self::prepare(transport, &dma, features).map_err(init_error)?;
        Ok((net, dma))
    }

    fn prepare(mut transport: T, dma: &DeviceDma, features: u64) -> Result<Self, VirtIoError> {
        if features & FEATURE_MAC == 0 {
            // Without the device's own address this driver has nothing to publish
            // as the interface's hardware address, and inventing one would
            // describe a device that is not the one probed here.
            transport.set_status(transport.get_status() | DeviceStatus::FAILED);
            return Err(VirtIoError::Unsupported);
        }
        let mac: [u8; 6] = transport.read_consistent(|| transport.read_config_space(0))?;
        let header_len = negotiated_header_len(features);
        // The transmit header is one constant zero header: no offload is
        // negotiated, so every field a transmit header carries is zero, and the
        // device only ever reads it. Sharing it keeps a packet submission free of
        // extra allocation, and several chains may name it because nothing writes
        // it while they are in flight.
        let tx_header = dma
            .contiguous_box_zero::<[u8; HEADER_LEN_MAX]>(DmaDirection::ToDevice)
            .map_err(|_| VirtIoError::DmaError)?;
        let nz_header_len = NonZeroUsize::new(header_len).ok_or(VirtIoError::Unsupported)?;
        dma.validate_segments(
            &[DmaSegment::new(tx_header.dma_addr(), nz_header_len)],
            nz_header_len,
            NonZeroUsize::MIN,
        )
        .map_err(|_| VirtIoError::DmaError)?;
        // Both queues are allocated and validated before the first queue register is
        // written, and the in-flight tables are allocated before it as well. Nothing
        // fallible is left after the last `program` below, so a failure cannot leave a
        // programmed queue whose owner is already gone.
        let rx_regions = SplitRing::<QUEUE_SIZE>::allocate(&mut transport, RX_QUEUE, dma)?;
        let tx_regions = SplitRing::<QUEUE_SIZE>::allocate(&mut transport, TX_QUEUE, dma)?;
        let rx_inflight = Inflight::new();
        let tx_inflight = Inflight::new();
        // SAFETY: both rings were allocated for this transport. The owner
        // retains them until confirmed reset once DRIVER_OK is published.
        let (rx, tx) = unsafe {
            (
                SplitRing::program(&mut transport, rx_regions),
                SplitRing::program(&mut transport, tx_regions),
            )
        };
        // `DRIVER_OK` stays clear: the device may not consume a descriptor before the
        // runtime has registered the IRQ endpoints, admitted the packet pools and
        // pinned the owner, and that happens after this probe returns. The owner
        // startup endpoint publishes it, which is also why no exit path of this probe
        // leaves a started device behind.
        Ok(Self {
            cell: Arc::new(NetCell::new(NetInner::new(
                transport,
                dma.clone(),
                mac,
                header_len,
                NetBacking {
                    rx,
                    tx,
                    tx_header,
                    tx_inflight,
                    rx_inflight,
                },
            ))),
        })
    }
}

impl<T: Transport + Send + 'static> DriverGeneric for VirtioNet<T> {
    fn name(&self) -> &str {
        "virtio-net"
    }
}

impl<T: Transport + Send + 'static> NetDevice for VirtioNet<T> {
    fn into_parts(self: Box<Self>) -> Result<NetDeviceParts, NetError> {
        let cell = self.cell;
        let mac = cell.with_task(|inner| inner.mac);
        Ok(NetDeviceParts {
            info: NetDeviceInfo::new("virtio-net", mac),
            control: Box::new(FixedNetControl::new(mac)),
            wifi_control: None,
            poll_groups: vec![NetPollGroupParts {
                id: GROUP_ID0,
                queues: NetQueuePairParts {
                    tx: Box::new(TxQueue {
                        cell: Arc::clone(&cell),
                    }),
                    rx: Box::new(RxQueue {
                        cell: Arc::clone(&cell),
                    }),
                },
                irq_control: Box::new(IrqControl {
                    cell: Arc::clone(&cell),
                }),
                // The probe keeps `DRIVER_OK` clear; this endpoint publishes it once the
                // runtime owns the device, and cancels through the same confirmed stop
                // the shutdown path uses.
                owner_startup: Some(Box::new(OwnerStartup {
                    cell: Arc::clone(&cell),
                })),
                irq_endpoints: vec![NetHardIrqEndpoint::new(
                    IRQ_SOURCE0,
                    Box::new(IrqHandler { cell }),
                )],
            }],
        })
    }
}

/// Serializes task-context queue access against the hard IRQ endpoint.
///
/// The IRQ endpoint never waits for a task: an interrupt that arrives while a
/// queue operation holds the cell reports itself as deferred and records that an
/// acknowledgement is still owed, which the next task-side access performs.
struct NetCell<T: Transport> {
    inner: RawSpinLock<NetInner<T>>,
    irq_ack_pending: AtomicBool,
}

impl<T: Transport> NetCell<T> {
    fn new(inner: NetInner<T>) -> Self {
        Self {
            inner: RawSpinLock::new(inner),
            irq_ack_pending: AtomicBool::new(false),
        }
    }

    fn with_task<R>(&self, f: impl FnOnce(&mut NetInner<T>) -> R) -> R {
        let mut inner = self.inner.lock_irqsave();
        self.flush_pending_irq_ack(&mut inner);
        let result = f(&mut inner);
        self.flush_pending_irq_ack(&mut inner);
        result
    }

    fn try_with_irq<R>(&self, f: impl FnOnce(&mut NetInner<T>) -> R) -> Option<R> {
        Some(f(&mut *self.inner.try_lock_irqsave()?))
    }

    fn shutdown(&self) -> Result<(), NetError> {
        let started = axklib::time::monotonic_nanos();
        loop {
            // Wait with interrupts enabled and release the packet pool outside
            // the queue lock. A timeout leaves every allocation in the owner.
            if let Some(backing) =
                self.with_task(|inner| inner.observe_reset().then(|| inner.backing.take()))
            {
                if let Some(mut backing) = backing {
                    backing.complete_after_stop();
                    drop(backing);
                }
                return Ok(());
            }
            if axklib::time::monotonic_nanos().wrapping_sub(started) >= SHUTDOWN_CONFIRM_NANOS {
                return Err(NetError::DmaShutdownUnconfirmed);
            }
            spin_loop();
        }
    }

    fn handle_irq(&self) -> NetHardIrqResult {
        let Some(queue_interrupt) = self.try_with_irq(|inner| {
            self.irq_ack_pending.store(false, Ordering::Release);
            let queue_interrupt = inner.ack_queue_interrupt();
            if queue_interrupt {
                inner.suppress_interrupts();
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

    fn flush_pending_irq_ack(&self, inner: &mut NetInner<T>) {
        if self.irq_ack_pending.swap(false, Ordering::AcqRel) {
            let _ = inner.ack_queue_interrupt();
        }
    }
}

fn irq_gate_miss(irq_ack_pending: &AtomicBool) -> NetHardIrqResult {
    irq_ack_pending.store(true, Ordering::Release);
    NetHardIrqResult::ProbeDeferred
}

/// State of the device relative to the reset this driver issues.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResetState {
    /// Queues and packets may be published.
    Running,
    /// A reset was requested and the device has not confirmed it yet.
    Resetting,
    /// The device confirmed the reset, so it reaches no queue byte any more.
    Stopped,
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

/// Everything the device can still reach until a reset is confirmed.
///
/// The rings, the constant header and every in-flight packet buffer are released
/// together: a device that keeps writing into a ring or a packet after the driver
/// returned that memory to its allocator is exactly the failure this grouping
/// prevents.
struct NetBacking {
    rx: SplitRing<QUEUE_SIZE>,
    tx: SplitRing<QUEUE_SIZE>,
    /// Constant driver-to-device header every transmit chain starts with.
    tx_header: ContiguousBox<[u8; HEADER_LEN_MAX]>,
    tx_inflight: Inflight,
    rx_inflight: Inflight,
}

impl NetBacking {
    fn complete_after_stop(&mut self) {
        // SAFETY: only called after `observe_reset()` confirmed device reset.
        unsafe {
            self.tx_inflight.complete_after_stop();
            self.rx_inflight.complete_after_stop();
        }
    }
}

/// One device instance and the capability its device addresses belong to.
///
/// `backing` is only released after [`NetCell::shutdown`] observed the device
/// confirm its reset. A stop the device does not confirm leaves the backing here
/// and reports [`NetError::DmaShutdownUnconfirmed`]; the network runtime answers
/// that by quarantining the complete poll group
/// (`queue_runtime::executor::release_or_quarantine`), so the retained owner has
/// exactly one place and no path here invents a second one.
///
/// `started` says whether `DRIVER_OK` was published. Until the owner startup
/// endpoint runs, the device may not consume a descriptor, so every path that ends
/// before it releases memory no device can reach.
struct NetInner<T: Transport> {
    transport: T,
    /// The capability every device address of this instance was allocated from.
    dma: DeviceDma,
    mac: [u8; 6],
    /// Bytes of the `virtio_net_hdr` this device layout prefixes to every frame.
    header_len: usize,
    /// Whether `DRIVER_OK` has been published to this device.
    started: bool,
    state: ResetState,
    backing: Option<NetBacking>,
}

impl<T: Transport> NetInner<T> {
    fn new(
        transport: T,
        dma: DeviceDma,
        mac: [u8; 6],
        header_len: usize,
        backing: NetBacking,
    ) -> Self {
        Self {
            transport,
            dma,
            mac,
            header_len,
            started: false,
            state: ResetState::Running,
            backing: Some(backing),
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

    /// Whether the device may consume a descriptor of this instance.
    ///
    /// `DRIVER_OK` has to be published as well, so a device the owner startup step
    /// has not reached yet cannot be handed work.
    fn running(&self) -> bool {
        self.state == ResetState::Running && self.started && self.backing.is_some()
    }

    /// Publishes `DRIVER_OK`, the step that lets the device consume work.
    fn start(&mut self) -> Result<NetOwnerStartupProgress, NetError> {
        if self.state != ResetState::Running || self.backing.is_none() {
            return Err(NetError::Stopped);
        }
        if !self.started {
            self.transport.finish_init();
            self.started = true;
        }
        let status = self.transport.get_status();
        if !status.contains(DeviceStatus::DRIVER_OK)
            || status.intersects(DeviceStatus::FAILED | DeviceStatus::DEVICE_NEEDS_RESET)
        {
            return Err(NetError::DeviceNotPresent);
        }
        Ok(NetOwnerStartupProgress::Ready)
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
        if let Err(buffer) = backing.tx_inflight.try_insert(token, buffer) {
            // The descriptor was already handed to the ring while its slot stayed
            // occupied; quarantine and request reset instead of overwriting it.
            buffer.quarantine();
            self.observe_reset();
            return Err(SubmitError::new(buffer, NetError::InvalidParts));
        }
        self.notify_tx();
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
            Err(VirtIoError::NotReady) => return None,
            Err(error) => {
                log::warn!("virtio-net: transmit queue refused a completion: {error:?}");
                self.observe_reset();
                return None;
            }
        };
        let buffer = backing.tx_inflight.take(token)?;
        // SAFETY: `pop_used` retired this TX descriptor chain from hardware ownership.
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
        if let Err(buffer) = backing.rx_inflight.try_insert(token, buffer) {
            buffer.quarantine();
            self.observe_reset();
            return Err(SubmitError::new(buffer, NetError::InvalidParts));
        }
        self.notify_rx();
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
        // Once the device returns a live head, consume that chain even if
        // the packet is malformed. A bad length must not wedge the queue.
        let (token, reported) = match rx.reclaim_next(None, |token| inflight.owns(token)) {
            Ok(entry) => entry,
            Err(VirtIoError::NotReady) => return None,
            Err(error) => {
                log::warn!("virtio-net: receive queue refused a completion: {error:?}");
                self.observe_reset();
                return None;
            }
        };
        let mut buffer = backing.rx_inflight.take(token)?;
        // The device writes the header and payload. Finish this handoff
        // before reading the header or moving payload bytes in place.
        // SAFETY: `pop_used` retired this RX descriptor chain from hardware ownership.
        unsafe { buffer.complete_for_cpu((reported as usize).min(buffer.len())) };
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
            self.observe_reset();
        }
    }

    /// Asks the device to suppress, or to resume, used-buffer notifications.
    fn set_driver_notify(&self, enabled: bool) {
        if let Some(backing) = self.backing.as_ref() {
            backing.rx.set_driver_notify(enabled);
            backing.tx.set_driver_notify(enabled);
        }
    }

    fn suppress_interrupts(&self) {
        self.set_driver_notify(false);
    }

    /// Acknowledges the device interrupt and reports whether a queue raised it.
    fn ack_queue_interrupt(&mut self) -> bool {
        self.transport
            .ack_interrupt()
            .contains(InterruptStatus::QUEUE_INTERRUPT)
    }

    /// Whether a queue already holds work, without consuming anything.
    fn has_pending_completion(&self) -> bool {
        self.backing
            .as_ref()
            .is_some_and(|backing| backing.rx.used_count() > 0 || backing.tx.used_count() > 0)
    }

    /// Re-arms notifications and reports the work that is pending after that.
    fn rearm(&mut self) -> Option<NetIrqSnapshot> {
        if !self.running() {
            return None;
        }
        self.set_driver_notify(true);
        let interrupt = self.ack_queue_interrupt();
        let pending = interrupt || self.has_pending_completion();
        if pending {
            self.suppress_interrupts();
        }
        pending.then(NetIrqSnapshot::all_queue_work)
    }

    fn notify_tx(&mut self) {
        self.notify(TX_QUEUE, |backing| &backing.tx);
    }

    fn notify_rx(&mut self) {
        self.notify(RX_QUEUE, |backing| &backing.rx);
    }

    /// Notifies `queue` when the device asked to keep being told about it.
    fn notify(&mut self, queue: u16, ring: impl Fn(&NetBacking) -> &SplitRing<QUEUE_SIZE>) {
        let Some(backing) = self.backing.as_ref() else {
            return;
        };
        let ring = ring(backing);
        if !ring.should_notify() {
            return;
        }
        // The published available index has to reach memory before the
        // notification register is written.
        ring.order_before_notify();
        self.transport.notify(queue);
    }

    /// Starts, or observes, the reset that has to precede any release.
    ///
    /// VirtIO 1.2 sections 2.4 and 4.1.4.3: writing status zero asks the device to
    /// reset, and only a device that reports status zero states that it stopped
    /// accessing queues, descriptors and packet buffers.
    fn observe_reset(&mut self) -> bool {
        if self.state == ResetState::Running {
            // Masking notifications first keeps the device from raising new work
            // while the reset request is in flight.
            self.suppress_interrupts();
            self.state = ResetState::Resetting;
            self.transport.set_status(DeviceStatus::empty());
        }
        if self.state == ResetState::Resetting && self.transport.get_status().is_empty() {
            self.state = ResetState::Stopped;
        }
        self.state == ResetState::Stopped
    }
}

impl<T: Transport> Drop for NetInner<T> {
    fn drop(&mut self) {
        // Every production exit releases this object after `shutdown` confirmed the
        // stop, so reaching Drop with a started device means an owner was left outside
        // that path. A device that was never started may not consume a descriptor, so
        // its backing is released without a reset round trip; a started one is only
        // released after one observation confirmed the reset, and an unconfirmed one
        // stays owned. That retention is a last-resort quarantine and is never
        // reported as proof that the device stopped.
        if !self.started || self.state == ResetState::Stopped {
            return;
        }
        if self.observe_reset() {
            if let Some(mut backing) = self.backing.take() {
                backing.complete_after_stop();
                drop(backing);
            }
            return;
        }
        if let Some(mut backing) = self.backing.take() {
            backing.tx_inflight.quarantine_all();
            backing.rx_inflight.quarantine_all();
            log::error!(
                "virtio-net: owner released without a confirmed stop; keeping its rings and \
                 in-flight packets owned"
            );
            core::mem::forget(backing);
        }
    }
}

struct TxQueue<T: Transport> {
    cell: Arc<NetCell<T>>,
}

impl<T: Transport + Send + 'static> ITxQueue for TxQueue<T> {
    fn id(&self) -> NetQueueId {
        QUEUE_ID0
    }

    fn config(&self) -> QueueConfig {
        NetInner::<T>::queue_config()
    }

    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        self.cell.with_task(|inner| inner.submit_tx(buffer))
    }

    fn reclaim(&mut self) -> Option<DmaBuffer> {
        self.cell.with_task(NetInner::reclaim_tx)
    }
}

struct RxQueue<T: Transport> {
    cell: Arc<NetCell<T>>,
}

impl<T: Transport + Send + 'static> IRxQueue for RxQueue<T> {
    fn id(&self) -> NetQueueId {
        QUEUE_ID0
    }

    fn config(&self) -> QueueConfig {
        NetInner::<T>::queue_config()
    }

    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        self.cell.with_task(|inner| inner.submit_rx(buffer))
    }

    fn reclaim(&mut self) -> Option<RxCompletion> {
        self.cell.with_task(NetInner::reclaim_rx)
    }
}

/// Publishes `DRIVER_OK` from the owner CPU once the runtime owns the device.
///
/// The probe leaves the device programmed but not started, so this is the only place
/// that lets it consume descriptors. It runs after the IRQ endpoints are registered,
/// the packet pools are admitted and the owner is pinned, and every step before it can
/// still cancel instead of reaching it. Cancellation owes the same proof a shutdown
/// owes, so an exit on either side of this point has an owner that can reach a
/// confirmed stop.
struct OwnerStartup<T: Transport> {
    cell: Arc<NetCell<T>>,
}

impl<T: Transport + Send + 'static> NetOwnerStartup for OwnerStartup<T> {
    fn start(&mut self, _now_nanos: u64) -> Result<NetOwnerStartupProgress, NetError> {
        self.cell.with_task(NetInner::start)
    }

    fn advance(&mut self, now_nanos: u64) -> Result<NetOwnerStartupProgress, NetError> {
        // Startup completes in one step, so an advance asks for the same step again.
        self.start(now_nanos)
    }

    fn cancel(&mut self) -> Result<(), NetError> {
        self.cell.shutdown()
    }
}

struct IrqHandler<T: Transport> {
    cell: Arc<NetCell<T>>,
}

impl<T: Transport + Send + 'static> NetHardIrqHandler for IrqHandler<T> {
    fn handle_irq(&mut self) -> NetHardIrqResult {
        self.cell.handle_irq()
    }
}

struct IrqControl<T: Transport> {
    cell: Arc<NetCell<T>>,
}

impl<T: Transport + Send + 'static> NetPollIrqControl for IrqControl<T> {
    fn quiesce(&mut self) -> Result<(), NetError> {
        self.cell.with_task(|inner| inner.suppress_interrupts());
        Ok(())
    }

    fn shutdown(&mut self) -> Result<(), NetError> {
        self.cell.shutdown()
    }

    fn rearm_and_check(&mut self, _now_nanos: u64) -> Result<NetRearmResult, NetError> {
        let pending = self.cell.with_task(|inner| {
            if !inner.running() {
                return Err(NetError::Stopped);
            }
            Ok(inner.rearm())
        })?;
        Ok(match pending {
            Some(snapshot) => NetRearmResult::WorkPending(snapshot),
            None => NetRearmResult::Idle,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A header the device writes when it offers no offload to the driver.
    const ZERO_HEADER: [u8; HEADER_PREFIX] = [0; HEADER_PREFIX];

    #[test]
    fn a_completion_is_a_frame_only_when_it_covers_the_header_inside_the_buffer() {
        assert_eq!(
            received_frame_len(&ZERO_HEADER, 24, BUFFER_SIZE, HEADER_LEN_LEGACY),
            Some(14)
        );
        // The modern layout reserves `num_buffers`, so the same completion
        // carries a frame two bytes shorter.
        assert_eq!(
            received_frame_len(&ZERO_HEADER, 24, BUFFER_SIZE, HEADER_LEN_MODERN),
            Some(12)
        );
        // The header alone carries no frame.
        assert_eq!(
            received_frame_len(&ZERO_HEADER, 12, BUFFER_SIZE, HEADER_LEN_MODERN),
            None
        );
        // A report that does not cover the header cannot describe one.
        assert_eq!(
            received_frame_len(&ZERO_HEADER, 4, BUFFER_SIZE, HEADER_LEN_LEGACY),
            None
        );
        // A report past the published buffer is not inside the space the device
        // was given, even when the pool would have room for it.
        assert_eq!(
            received_frame_len(
                &ZERO_HEADER,
                (BUFFER_SIZE + 1) as u32,
                BUFFER_SIZE,
                HEADER_LEN_LEGACY
            ),
            None
        );
        assert_eq!(
            received_frame_len(&ZERO_HEADER, 24, HEADER_LEN_LEGACY + 13, HEADER_LEN_LEGACY),
            None
        );
    }

    #[test]
    fn a_header_that_asks_for_an_unnegotiated_offload_is_not_a_packet() {
        // `VIRTIO_NET_HDR_F_NEEDS_CSUM` is a partial-checksum request this driver
        // never accepted, whatever the reported length says.
        let mut needs_csum = ZERO_HEADER;
        needs_csum[0] = 1;
        assert_eq!(
            received_frame_len(&needs_csum, 64, BUFFER_SIZE, HEADER_LEN_MODERN),
            None
        );

        // A GSO type without any segmentation feature is the same kind of claim.
        let mut segmented = ZERO_HEADER;
        segmented[1] = 1;
        assert_eq!(
            received_frame_len(&segmented, 64, BUFFER_SIZE, HEADER_LEN_MODERN),
            None
        );
    }

    #[test]
    fn inflight_rejects_reusing_an_undrained_slot_token() {
        use core::{alloc::Layout, ptr::NonNull};

        use dma_api::{
            DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache, DmaCoherency, DmaConstraints,
            DmaDeviceInfo, DmaDomainId, DmaError, DmaMapHandle, DmaStreaming,
        };

        struct HostDma;
        unsafe impl DmaAllocation for HostDma {
            fn page_size(&self) -> usize {
                4096
            }
            unsafe fn alloc_contiguous(
                &self,
                _: DmaConstraints,
                layout: Layout,
            ) -> Result<DmaAllocHandle, DmaError> {
                let ptr = NonNull::new(unsafe { alloc::alloc::alloc_zeroed(layout) })
                    .ok_or(DmaError::NoMemory)?;
                Ok(unsafe {
                    DmaAllocHandle::new(ptr, ptr, (ptr.as_ptr() as usize as u64).into(), layout)
                })
            }
            unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
                unsafe { alloc::alloc::dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
                Ok(())
            }
            unsafe fn alloc_coherent(
                &self,
                c: DmaConstraints,
                layout: Layout,
            ) -> Result<DmaAllocHandle, DmaError> {
                unsafe { self.alloc_contiguous(c, layout) }
            }
            unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
                unsafe { self.dealloc_contiguous(handle) }
            }
        }
        unsafe impl DmaStreaming for HostDma {
            unsafe fn map_streaming(
                &self,
                _: DmaConstraints,
                addr: NonNull<u8>,
                size: NonZeroUsize,
                _: DmaDirection,
            ) -> Result<DmaMapHandle, DmaError> {
                let layout = Layout::from_size_align(size.get(), 1)?;
                Ok(unsafe {
                    DmaMapHandle::new(addr, (addr.as_ptr() as usize as u64).into(), layout, None)
                })
            }
            unsafe fn unmap_streaming(&self, _: DmaMapHandle) -> Result<(), DmaError> {
                Ok(())
            }
        }
        impl DmaBinding for HostDma {}
        impl DmaCache for HostDma {}

        static DMA: HostDma = HostDma;
        let dma = DeviceDma::new(
            DmaDeviceInfo::new(
                DmaDomainId::Direct,
                DmaCoherency::Coherent,
                DmaConstraints::new(u64::MAX),
            ),
            &DMA,
        );
        let pool = dma_api::ContiguousBufferPool::new_fixed(
            dma,
            Layout::from_size_align(BUFFER_SIZE, 64).unwrap(),
            DmaDirection::Bidirectional,
            2,
        )
        .unwrap();
        let mut inflight = Inflight::new();
        let first = DmaBuffer::new(pool.alloc().unwrap(), 64).unwrap();
        let second = DmaBuffer::new(pool.alloc().unwrap(), 64).unwrap();

        assert!(inflight.try_insert(3, first).is_ok());
        assert_eq!(inflight.in_flight_len(), 1);
        let rejected = inflight.try_insert(3, second).unwrap_err();
        assert_eq!(inflight.in_flight_len(), 1);
        assert!(inflight.take(3).is_some());
        assert!(inflight.try_insert(3, rejected).is_ok());
        assert_eq!(inflight.in_flight_len(), 1);
        assert!(inflight.take(3).is_some());
    }

    #[test]
    fn inflight_complete_after_stop_and_unpublished_rollback_return_clean_tokens() {
        use core::{alloc::Layout, ptr::NonNull};

        use dma_api::{
            BufferHandoffState, DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache, DmaCoherency,
            DmaConstraints, DmaDeviceInfo, DmaDomainId, DmaError, DmaMapHandle, DmaStreaming,
        };

        struct HostDma;
        unsafe impl DmaAllocation for HostDma {
            fn page_size(&self) -> usize {
                4096
            }
            unsafe fn alloc_contiguous(
                &self,
                _: DmaConstraints,
                layout: Layout,
            ) -> Result<DmaAllocHandle, DmaError> {
                let ptr = NonNull::new(unsafe { alloc::alloc::alloc_zeroed(layout) })
                    .ok_or(DmaError::NoMemory)?;
                Ok(unsafe {
                    DmaAllocHandle::new(ptr, ptr, (ptr.as_ptr() as usize as u64).into(), layout)
                })
            }
            unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
                unsafe { alloc::alloc::dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
                Ok(())
            }
            unsafe fn alloc_coherent(
                &self,
                _: DmaConstraints,
                layout: Layout,
            ) -> Result<DmaAllocHandle, DmaError> {
                unsafe { self.alloc_contiguous(DmaConstraints::new(u64::MAX), layout) }
            }
            unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
                unsafe { self.dealloc_contiguous(handle) }
            }
        }
        unsafe impl DmaStreaming for HostDma {
            unsafe fn map_streaming(
                &self,
                _: DmaConstraints,
                _: NonNull<u8>,
                _: NonZeroUsize,
                _: dma_api::DmaDirection,
            ) -> Result<DmaMapHandle, DmaError> {
                Err(DmaError::NoMemory)
            }
            unsafe fn unmap_streaming(&self, _: DmaMapHandle) -> Result<(), DmaError> {
                Ok(())
            }
        }
        impl DmaBinding for HostDma {}
        impl DmaCache for HostDma {}

        static DMA: HostDma = HostDma;
        let dev = DeviceDma::new(
            DmaDeviceInfo::new(
                DmaDomainId::Direct,
                DmaCoherency::Coherent,
                DmaConstraints::new(u64::MAX),
            ),
            &DMA,
        );
        let pool = dma_api::ContiguousBufferPool::new_fixed(
            dev,
            Layout::from_size_align(64, 64).unwrap(),
            dma_api::DmaDirection::Bidirectional,
            1,
        )
        .unwrap();

        let unpublished = DmaBuffer::new(pool.alloc().unwrap(), 64).unwrap();
        unpublished.prepare_for_device().unwrap();
        unpublished.mark_in_flight().unwrap();
        assert_eq!(unpublished.handoff_state(), BufferHandoffState::InFlight);
        // SAFETY: simulated `add()` failure before descriptor publication.
        unsafe { unpublished.rollback_unpublished_to_cpu() };
        assert_eq!(unpublished.handoff_state(), BufferHandoffState::CpuOwned);
        drop(unpublished);

        let stopped = DmaBuffer::new(pool.alloc().unwrap(), 64).unwrap();
        stopped.prepare_for_device().unwrap();
        stopped.mark_in_flight().unwrap();
        let mut inflight = Inflight::new();
        assert!(inflight.try_insert(0, stopped).is_ok());
        // SAFETY: test simulates confirmed device reset before draining inflight table.
        unsafe { inflight.complete_after_stop() };
        assert!(pool.alloc().is_ok());
        assert_eq!(pool.stats().leaked_in_flight_drops, 0);
    }
}
