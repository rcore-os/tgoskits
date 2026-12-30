//! VirtIO network queues shared by PCI and MMIO transports.
//!
//! Rings, per-chain transmit headers and all packets use one device DMA
//! capability. Each transmit chain points at the header and the packet. Each
//! receive buffer holds one header and one frame, without merge or offload.
//! Queue memory stays with the owner until reset is confirmed.

#![no_std]
extern crate alloc;
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{hint::spin_loop, num::NonZeroU16};

use ax_virtio_queue::{Buffer, RingInterrupt, SplitRing};
use dma_api::{CoherentArray, DeviceDma, DmaAddr};
use rd_net::{
    DmaBuffer, NetError, NetIrqSnapshot, QueueConfig, RxCompletion, SubmitError,
    TxChecksumCapabilities, TxSubmitOptions,
};
use virtio_drivers::{
    Error as VirtIoError,
    transport::{DeviceStatus, Transport},
};

mod header;
mod multiqueue;

use header::{
    HEADER_LEN_MAX, HEADER_PREFIX, negotiated_header_len, prepare_tx_header, received_frame_len,
};
pub use multiqueue::{Device, RegisterLock, Registers};
use multiqueue::{Layout, PendingControl};

const FEATURE_CTRL_VQ: u64 = 1 << 17;
const FEATURE_MQ: u64 = 1 << 22;

/// Descriptors, available-ring slots and used-ring slots of each queue.
///
/// One transmit chain costs two descriptors and one receive chain costs one, so
/// this depth carries `RING_SIZE - 1` chains of either direction at once.
const QUEUE_SIZE: usize = 128;

/// Chains one queue keeps in flight at once.
const RING_SIZE: usize = 64;

/// Bytes of a pooled receive buffer or ordinary transmit buffer.
///
/// This is the allocation the runtime pools and the descriptor length this
/// driver publishes, so it also bounds the frame a device may deliver.
const BUFFER_SIZE: usize = 2048;

/// Alignment every pooled packet buffer carries.
const BUFFER_ALIGN: usize = 0x1000;

/// `VIRTIO_NET_F_MAC`, the feature that makes the device's own address available.
const FEATURE_MAC: u64 = 1 << 5;

/// `VIRTIO_F_VERSION_1`, the feature a modern transport has to offer.
const FEATURE_VERSION_1: u64 = 1 << 32;

/// Use the platform DMA domain when required by the transport.
const FEATURE_ACCESS_PLATFORM: u64 = 1 << 33;
const FEATURE_CSUM: u64 = 1;
const FEATURE_HOST_TSO4: u64 = 1 << 11;
const FEATURE_HOST_TSO6: u64 = 1 << 12;
const SUPPORTED_FEATURES: u64 = FEATURE_MAC
    | FEATURE_VERSION_1
    | FEATURE_ACCESS_PLATFORM
    | FEATURE_CSUM
    | FEATURE_HOST_TSO4
    | FEATURE_HOST_TSO6;

/// Guest page size the legacy MMIO layout expresses queue addresses in.
const GUEST_PAGE_SIZE: usize = 0x1000;

/// Status reads spent waiting for the device to acknowledge the initial reset.
const RESET_CONFIRM_READS: usize = 1024;

fn map_net_error(err: VirtIoError) -> NetError {
    match err {
        VirtIoError::QueueFull | VirtIoError::NotReady => NetError::Retry,
        VirtIoError::DmaError => NetError::NoMemory,
        VirtIoError::Unsupported => NetError::NotSupported,
        _ => NetError::InvalidParts,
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

fn select_features(offered: u64, legacy: bool) -> u64 {
    // Legacy MMIO has a 32-bit feature word and a ten-byte network header.
    let offered = if legacy {
        offered & u64::from(u32::MAX)
    } else {
        offered
    };
    let mut negotiated = offered & SUPPORTED_FEATURES;
    if negotiated & FEATURE_CSUM == 0 {
        negotiated &= !(FEATURE_HOST_TSO4 | FEATURE_HOST_TSO6);
    }
    negotiated | multiqueue::features(offered, legacy)
}

/// Negotiate only after reset confirmation. Legacy MMIO has a page-size
/// register and no FEATURES_OK handshake.
fn begin_init_after_confirmed_reset(
    transport: &mut impl Transport,
    multi: bool,
) -> Result<u64, VirtIoError> {
    let driver = DeviceStatus::ACKNOWLEDGE | DeviceStatus::DRIVER;
    transport.set_status(DeviceStatus::ACKNOWLEDGE);
    transport.set_status(driver);
    let legacy = transport.requires_legacy_layout();
    let mut negotiated = select_features(transport.read_device_features(), legacy);
    if !multi {
        negotiated &= !(FEATURE_CTRL_VQ | FEATURE_MQ);
    }
    transport.write_driver_features(negotiated);
    if legacy {
        transport.set_guest_page_size(GUEST_PAGE_SIZE as u32);
    } else {
        let accepted = driver | DeviceStatus::FEATURES_OK;
        transport.set_status(accepted);
        let status = transport.get_status();
        if negotiated & FEATURE_VERSION_1 == 0
            || !status.contains(accepted)
            || status.intersects(DeviceStatus::FAILED | DeviceStatus::DEVICE_NEEDS_RESET)
        {
            transport.set_status(status | DeviceStatus::FAILED);
            return Err(VirtIoError::Unsupported);
        }
    }
    Ok(negotiated)
}

/// A device after reset and feature negotiation. Queue programming follows DMA binding.
pub struct Negotiated<T>(T, u64, Layout);
impl<T: Transport> Negotiated<T> {
    /// Reset and negotiate features without publishing any device addresses.
    /// The caller bounds the number of active pairs by its execution and
    /// memory budget. The device determines the control queue index.
    pub fn new(mut transport: T, pair_limit: NonZeroU16) -> Result<Self, VirtIoError> {
        confirm_reset(&mut transport)?;
        let features = begin_init_after_confirmed_reset(&mut transport, pair_limit.get() > 1)?;
        let layout = Layout::read(&transport, features, pair_limit)?;
        Ok(Self(transport, features, layout))
    }
    /// Whether this device uses the platform's DMA domain.
    pub fn access_platform(&self) -> bool {
        self.1 & FEATURE_ACCESS_PLATFORM != 0
    }
    /// Set up interrupt routing after negotiation, before enabling any queue.
    pub fn configure<R>(&mut self, configure: impl FnOnce(&mut T, u16) -> R) -> R {
        configure(&mut self.0, self.2.pairs)
    }

    /// Allocate and program queues. DRIVER_OK remains clear until owner startup.
    pub fn prepare<L: RegisterLock<T>>(
        self,
        dma: &DeviceDma,
    ) -> Result<Prepared<T, L>, VirtIoError> {
        let Self(mut transport, features, layout) = self;
        if features & FEATURE_MAC == 0 {
            // Without the device's own address this driver has nothing to publish
            // as the interface's hardware address, and inventing one would
            // describe a device that is not the one probed here.
            transport.set_status(transport.get_status() | DeviceStatus::FAILED);
            return Err(VirtIoError::Unsupported);
        }
        let mac: [u8; 6] = transport.read_consistent(|| transport.read_config_space(0))?;
        let header_len = negotiated_header_len(features);
        // Complete all fallible allocations before programming any queue.
        let mut pairs = Vec::with_capacity(usize::from(layout.pairs));
        for id in 0..layout.pairs {
            pairs.push((
                SplitRing::<QUEUE_SIZE>::allocate(&mut transport, 2 * id, dma)?,
                SplitRing::<QUEUE_SIZE>::allocate(&mut transport, 2 * id + 1, dma)?,
                dma.coherent_array_zero::<[u8; HEADER_LEN_MAX]>(RING_SIZE)
                    .map_err(|_| VirtIoError::DmaError)?,
                Inflight::new(),
                Inflight::new(),
            ));
        }
        let control = PendingControl::allocate(&mut transport, dma, layout)?;
        let mut queues = Vec::with_capacity(pairs.len());
        for (rx, tx, tx_header, rx_inflight, tx_inflight) in pairs {
            // SAFETY: the regions belong to this transport. No queue becomes
            // live before all pairs and their shared reset owner are installed.
            let (rx, tx) = unsafe {
                (
                    SplitRing::program(&mut transport, rx),
                    SplitRing::program(&mut transport, tx),
                )
            };
            rx.set_driver_notify(false);
            tx.set_driver_notify(false);
            queues.push(NetBacking {
                rx,
                tx,
                tx_header,
                free_headers: u64::MAX,
                header_slots: [0; QUEUE_SIZE],
                features,
                tx_inflight,
                rx_inflight,
            });
        }
        let control = control.map(|c| c.program(&mut transport));
        let device = Arc::new(Device::new(transport, control, layout.pairs));
        let pairs = (0..layout.pairs)
            .zip(queues)
            .map(|(id, backing)| QueuePair {
                device: device.clone(),
                dma: dma.clone(),
                id,
                header_len,
                backing: Some(backing),
                notifier: None,
            })
            .collect();

        Ok(Prepared { mac, pairs, device })
    }
}

/// Queue pairs and register access for a single physical function.
pub struct Prepared<T: Transport, L: RegisterLock<T>> {
    /// Device Ethernet address.
    pub mac: [u8; 6],
    /// Independently owned queue pairs.
    pub pairs: Vec<QueuePair<T, L>>,
    /// Shared register window and control virtqueue.
    pub device: Arc<Device<T, L>>,
}

/// State of the device relative to the reset this driver issues.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResetState {
    /// Queues and packets may be published.
    Running,
    /// No new notifications are accepted. Existing doorbell writes may finish.
    Stopping,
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
    fn insert(&mut self, token: u16, buffer: DmaBuffer) {
        let slot = usize::from(token);
        // The ring hands out a token only while that chain is in flight, so two
        // chains never share one identifier; a break here would mean the token the
        // queue just published is already owned.
        debug_assert!(self.slots.get(slot).is_some_and(Option::is_none));
        self.slots[slot] = Some(buffer);
    }

    /// Returns the buffer of the chain `token` names.
    fn take(&mut self, token: u16) -> Option<DmaBuffer> {
        self.slots.get_mut(usize::from(token))?.take()
    }
}

/// Everything the device can still reach until a reset is confirmed.
///
/// The rings, the header pool and every in-flight packet buffer are released
/// together: a device that keeps writing into a ring or a packet after the driver
/// returned that memory to its allocator is exactly the failure this grouping
/// prevents.
struct NetBacking {
    rx: SplitRing<QUEUE_SIZE>,
    tx: SplitRing<QUEUE_SIZE>,
    tx_header: CoherentArray<[u8; HEADER_LEN_MAX]>,
    free_headers: u64,
    header_slots: [u8; QUEUE_SIZE],
    features: u64,
    tx_inflight: Inflight,
    rx_inflight: Inflight,
}

/// Interrupt endpoint for a single receive/transmit pair. The endpoint
/// cannot inspect descriptors, transfer packets, or access another pair.
pub struct QueueInterrupt {
    rx: RingInterrupt,
    tx: RingInterrupt,
}

impl QueueInterrupt {
    /// Claim and suppress this pair only if it holds unmasked completions.
    pub fn claim(&mut self) -> bool {
        if !self.rx.pending() && !self.tx.pending() {
            return false;
        }
        self.rx.suppress();
        self.tx.suppress();
        true
    }
}

/// A pre-resolved doorbell taking the physical virtqueue index.
pub type QueueNotifier = Box<dyn Fn(u16) + Send + Sync>;

/// Each pair retains its DMA allocations until the shared device reset
/// completes. No pair can restart the device after a sibling requested reset.
pub struct QueuePair<T: Transport, L: RegisterLock<T>> {
    device: Arc<Device<T, L>>,
    dma: DeviceDma,
    id: u16,
    header_len: usize,
    backing: Option<NetBacking>,
    notifier: Option<QueueNotifier>,
}

impl<T: Transport, L: RegisterLock<T>> QueuePair<T, L> {
    /// Retain the IRQ words before registering the pair with the runtime.
    pub fn interrupt(&self) -> Option<QueueInterrupt> {
        let backing = self.backing.as_ref()?;
        Some(QueueInterrupt {
            rx: backing.rx.interrupt(),
            tx: backing.tx.interrupt(),
        })
    }

    /// Use an independently mapped doorbell instead of the shared queue selector.
    pub fn set_notifier(&mut self, notify: QueueNotifier) {
        self.notifier = Some(notify);
    }

    /// Index in the device queue-pair array.
    pub fn id(&self) -> u16 {
        self.id
    }
    /// Retire device-accessible memory only after reset confirmation.
    /// Drop the returned storage outside the adapter critical section.
    pub fn stop(&mut self) -> Option<impl Sized + use<T, L>> {
        self.observe_reset().then(|| self.backing.take())
    }
    /// Pool geometry for an ordinary packet ring.
    pub fn queue_config() -> QueueConfig {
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
    pub fn running(&self) -> bool {
        self.device.running() && self.backing.is_some()
    }

    /// Checksum and segmentation capabilities negotiated for this device.
    pub fn tx_capabilities(&self) -> TxChecksumCapabilities {
        let features = self.backing.as_ref().map_or(0, |b| b.features);
        if features & FEATURE_CSUM == 0 {
            return TxChecksumCapabilities::NONE;
        }
        let mut caps = TxChecksumCapabilities::TCP_UDP;
        if features & FEATURE_HOST_TSO4 != 0 {
            caps = caps.union(TxChecksumCapabilities::TSO_IPV4);
        }
        if features & FEATURE_HOST_TSO6 != 0 {
            caps = caps.union(TxChecksumCapabilities::TSO_IPV6);
        }
        caps
    }

    /// Publish a transmit chain, returning the packet on failure.
    pub fn submit_tx(
        &mut self,
        mut buffer: DmaBuffer,
        options: TxSubmitOptions,
    ) -> Result<(), SubmitError> {
        if !self.running() {
            return Err(SubmitError::new(buffer, NetError::Stopped));
        }
        // The address this chain publishes is only meaningful if the buffer came
        // from this device's own capability: a token from another scope names memory
        // the device never agreed to reach, whatever its device address says.
        if !buffer.belongs_to(&self.dma) {
            return Err(SubmitError::new(buffer, NetError::InvalidParts));
        }
        let header_len = self.header_len;
        let Some(backing) = self.backing.as_mut() else {
            return Err(SubmitError::new(buffer, NetError::Stopped));
        };
        let len = buffer.len();
        if len == 0 {
            // A zero-length buffer cannot be expressed by a descriptor, and this
            // device type never transmits an empty frame.
            return Err(SubmitError::new(buffer, NetError::InvalidParts));
        }
        if backing.free_headers == 0 || backing.tx.available_desc() < 2 {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }
        let slot = backing.free_headers.trailing_zeros() as usize;
        let Some(address) = backing
            .tx_header
            .dma_addr()
            .checked_add((slot * HEADER_LEN_MAX) as u64)
        else {
            return Err(SubmitError::new(buffer, NetError::InvalidParts));
        };
        let header = match Buffer::new(address, header_len, false) {
            Ok(header) => header,
            Err(error) => return Err(SubmitError::new(buffer, map_net_error(error))),
        };
        let packet = match Buffer::new(DmaAddr::from(buffer.bus_addr()), len, false) {
            Ok(packet) => packet,
            Err(error) => return Err(SubmitError::new(buffer, map_net_error(error))),
        };
        let mut fields = [0; HEADER_LEN_MAX];
        if options.checksum.is_some() || options.tso_mss.is_some() {
            buffer.complete_for_cpu(len);
            let result = buffer.write_with_cpu(|bytes| {
                prepare_tx_header(backing.features, options, bytes, &mut fields)
            });
            if let Err(err) = result {
                return Err(SubmitError::new(buffer, err));
            }
            buffer.prepare_for_device();
        }
        backing.tx_header.set_cpu(slot, fields);
        // SAFETY: the header slot remains exclusively assigned to this chain and
        // the packet buffer stays owned by `tx_inflight` until the token this
        // chain publishes is reclaimed. Both name device ranges of the capability
        // that created the ring and the packet pool.
        let token = match unsafe { backing.tx.add(&[header, packet]) } {
            Ok(token) => token,
            Err(error) => return Err(SubmitError::new(buffer, map_net_error(error))),
        };
        backing.free_headers &= !(1u64 << slot);
        backing.header_slots[usize::from(token)] = slot as u8;
        backing.tx_inflight.insert(token, buffer);
        self.notify_tx();
        Ok(())
    }

    /// Return one completed transmit packet.
    pub fn reclaim_tx(&mut self) -> Option<DmaBuffer> {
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
        backing.free_headers |= 1u64 << backing.header_slots[usize::from(token)];
        backing.tx_inflight.take(token)
    }

    /// Publish one empty receive buffer.
    pub fn submit_rx(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        if !self.running() {
            return Err(SubmitError::new(buffer, NetError::Stopped));
        }
        // The published descriptor must name memory this device may reach, which is
        // exactly the memory its own capability produced.
        if !buffer.belongs_to(&self.dma) {
            return Err(SubmitError::new(buffer, NetError::InvalidParts));
        }
        // The descriptor below spans the whole allocation, because the device decides
        // where inside it the frame ends. A buffer of any other size would make the
        // receive bound describe space the device was never given.
        if buffer.capacity() != BUFFER_SIZE || buffer.len() != BUFFER_SIZE {
            return Err(SubmitError::new(buffer, NetError::InvalidParts));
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
        // SAFETY: the descriptor names the device range of this buffer, which
        // stays owned by `rx_inflight` until the token is reclaimed.
        let token = match unsafe { backing.rx.add(&[descriptor]) } {
            Ok(token) => token,
            Err(error) => return Err(SubmitError::new(buffer, map_net_error(error))),
        };
        backing.rx_inflight.insert(token, buffer);
        self.notify_rx();
        Ok(())
    }

    /// Return a completed frame, recycling malformed frames.
    pub fn reclaim_rx(&mut self) -> Option<RxCompletion> {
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
        buffer.complete_for_cpu((reported as usize).min(buffer.len()));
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
        buffer.prepare_for_device();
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

    /// Suppress used notifications for both rings.
    pub fn suppress_interrupts(&self) {
        self.set_driver_notify(false);
    }

    /// Whether a queue already holds work, without consuming anything.
    pub fn has_pending_completion(&self) -> bool {
        self.backing
            .as_ref()
            .is_some_and(|backing| backing.rx.used_count() > 0 || backing.tx.used_count() > 0)
    }

    /// Re-arms notifications and reports the work that is pending after that.
    pub fn rearm(&mut self) -> Option<NetIrqSnapshot> {
        if !self.running() {
            return None;
        }
        self.set_driver_notify(true);
        // Order the notification enable before checking for completions
        // that raced with it. Never read the shared ISR from a queue.
        if let Some(backing) = &self.backing {
            backing.rx.order_before_notify();
        }
        let pending = self.has_pending_completion();
        if pending {
            self.suppress_interrupts();
        }
        pending.then(NetIrqSnapshot::all_queue_work)
    }

    fn notify_tx(&mut self) {
        self.notify(2 * self.id + 1, |backing| &backing.tx);
    }

    fn notify_rx(&mut self) {
        self.notify(2 * self.id, |backing| &backing.rx);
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
        if let Some(notify) = &self.notifier {
            self.device.notify_direct(self.id, || notify(queue));
        } else {
            self.device.notify(queue);
        }
    }

    /// Starts, or observes, the reset that has to precede any release.
    ///
    /// VirtIO 1.2 sections 2.4 and 4.1.4.3: writing status zero asks the device to
    /// reset, and only a device that reports status zero states that it stopped
    /// accessing queues, descriptors and packet buffers.
    fn observe_reset(&mut self) -> bool {
        self.suppress_interrupts();
        self.device.observe_reset()
    }
}

impl<T: Transport, L: RegisterLock<T>> Drop for QueuePair<T, L> {
    fn drop(&mut self) {
        if self.backing.is_none() || self.observe_reset() {
            return;
        }
        if let Some(backing) = self.backing.take() {
            log::error!(
                "virtio-net: owner released without a confirmed stop; keeping its rings and \
                 in-flight packets owned"
            );
            core::mem::forget(backing);
        }
    }
}
