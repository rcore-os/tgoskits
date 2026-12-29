//! TUN/TAP devices driven by `/dev/net/tun`.
//!
//! Userspace is the link. A TUN exchanges bare IP packets and a TAP exchanges
//! Ethernet frames with the attached file through two bounded queues. Like
//! loopback, these devices stay outside the IRQ-backed queue runtime: a write
//! publishes protocol work with [`crate::request_poll`], and the router polls
//! the device directly.

use alloc::{boxed::Box, collections::VecDeque, string::String, sync::Arc};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use ax_sync::RawSpinLock;
use axpoll::IoEvents;
use axpoll_set::PollSet;

use crate::{
    IpAddress,
    config::InterfaceId,
    consts::STANDARD_MTU,
    device::{
        Device, EthernetDevice, EthernetFramePort, NetDeviceError, NetDeviceResult,
        ProtocolEthernetFrame,
    },
};

/// Frames buffered per direction, Linux `TUN_READQ_SIZE`.
const TUN_QUEUE_LEN: usize = 500;

/// `ETH_HLEN`, the link header a TAP carries on top of its MTU.
const ETH_HLEN: usize = 14;

struct TunQueue(RawSpinLock<VecDeque<Box<[u8]>>>);

impl TunQueue {
    const fn new() -> Self {
        Self(RawSpinLock::new(VecDeque::new()))
    }

    /// Appends a frame, or returns `false` when the queue is full.
    fn push_back(&self, frame: &[u8]) -> bool {
        let frame = Box::from(frame);
        let mut queue = self.0.lock_irqsave();
        if queue.len() >= TUN_QUEUE_LEN {
            return false;
        }
        queue.push_back(frame);
        true
    }

    fn pop_front(&self) -> Option<Box<[u8]>> {
        self.0.lock_irqsave().pop_front()
    }

    fn is_empty(&self) -> bool {
        self.0.lock_irqsave().is_empty()
    }

    fn clear(&self) {
        self.0.lock_irqsave().clear();
    }
}

/// Owner of the interface's single queue.
///
/// `Dying` is terminal, so a `TUNSETIFF` racing the last close cannot attach a
/// device that is about to be unregistered.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AttachState {
    Free,
    Attached,
    Dying,
}

/// State shared by the router-side device and the `/dev/net/tun` file.
pub struct TunShared {
    name: String,
    /// Frames written by userspace, drained by the protocol executor.
    rx: TunQueue,
    /// Frames the stack routed to the interface, drained by `read(2)`.
    tx: TunQueue,
    readers: Arc<PollSet>,
    attach: RawSpinLock<AttachState>,
    /// Device-level `IFF_PERSIST`, shared by every file that attaches.
    persist: AtomicBool,
    up: AtomicBool,
    /// MTU plus link header, the largest frame handed to `read(2)`.
    frame_limit: AtomicUsize,
    header_len: usize,
    rx_dropped: AtomicU64,
    tx_dropped: AtomicU64,
}

impl TunShared {
    fn new(name: String, header_len: usize) -> Arc<Self> {
        Arc::new(Self {
            name,
            rx: TunQueue::new(),
            tx: TunQueue::new(),
            readers: Arc::new(PollSet::new()),
            attach: RawSpinLock::new_initialized(AttachState::Free),
            persist: AtomicBool::new(false),
            up: AtomicBool::new(false),
            frame_limit: AtomicUsize::new(STANDARD_MTU + header_len),
            header_len,
            rx_dropped: AtomicU64::new(0),
            tx_dropped: AtomicU64::new(0),
        })
    }

    /// Creates state that is not registered with the network service and
    /// carries no traffic, for exercising the attach state machine.
    pub fn detached(name: String) -> Arc<Self> {
        Self::new(name, 0)
    }

    /// Returns the initial driver label. Use `tun_interface` for the live network name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Claims the single queue, as Linux `tun_attach` does for a device without
    /// `IFF_MULTI_QUEUE`.
    pub fn try_attach(&self) -> bool {
        let mut state = self.attach.lock_irqsave();
        let free = *state == AttachState::Free;
        if free {
            *state = AttachState::Attached;
        }
        free
    }

    /// Releases the queue unless the device is dying. Frames nobody read are
    /// dropped, as `__tun_detach` purges the read queue.
    pub fn detach(&self) {
        {
            let mut state = self.attach.lock_irqsave();
            if *state == AttachState::Attached {
                *state = AttachState::Free;
            }
        }
        self.tx.clear();
    }

    /// Makes every later [`try_attach`](Self::try_attach) fail.
    pub fn mark_dying(&self) {
        *self.attach.lock_irqsave() = AttachState::Dying;
    }

    /// Returns whether a TUN file currently owns this interface's queue.
    pub fn is_attached(&self) -> bool {
        *self.attach.lock_irqsave() == AttachState::Attached
    }

    /// Returns whether the interface has entered the terminal dying state.
    pub fn is_dying(&self) -> bool {
        *self.attach.lock_irqsave() == AttachState::Dying
    }

    /// Returns whether the interface remains registered after its last close
    /// (`IFF_PERSIST`).
    pub fn is_persistent(&self) -> bool {
        self.persist.load(Ordering::Acquire)
    }

    /// Updates whether the interface remains registered after its last close.
    pub fn set_persist(&self, persist: bool) {
        self.persist.store(persist, Ordering::Release);
    }

    /// Whether the interface is administratively up (`IFF_UP`).
    pub fn is_up(&self) -> bool {
        self.up.load(Ordering::Acquire)
    }

    pub(crate) fn set_up(&self, up: bool) {
        let was_up = self.up.swap(up, Ordering::AcqRel);
        if up && !was_up {
            // Like Linux tun_device_event() calling sk_write_space() on
            // NETDEV_UP: a writer blocked on a down device wakes when it comes
            // up. Writers share the readers' poll set.
            crate::defer_poll_wake(self.readers.clone(), IoEvents::OUT);
        }
    }

    pub(crate) fn set_mtu(&self, mtu: usize) {
        self.frame_limit
            .store(mtu + self.header_len, Ordering::Release);
    }

    /// Injects a frame written by userspace. Linux `tun_get_user` does not check
    /// the MTU on this path; a frame the protocol buffers cannot hold, or one
    /// arriving with the backlog full, is dropped without failing the write.
    pub fn push_rx(&self, frame: &[u8]) {
        if frame.len() <= STANDARD_MTU + self.header_len && self.rx.push_back(frame) {
            crate::request_poll();
        } else {
            self.rx_dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Takes the next frame routed to the interface.
    pub fn pop_tx(&self) -> Option<Box<[u8]>> {
        self.tx.pop_front()
    }

    /// Returns whether at least one routed frame is queued for `read(2)`.
    pub fn has_tx(&self) -> bool {
        !self.tx.is_empty()
    }

    /// Readers blocked on routed frames.
    pub fn readers(&self) -> &PollSet {
        &self.readers
    }

    /// Queues a routed frame for `read(2)` and wakes its readers.
    fn push_tx(&self, frame: &[u8]) -> bool {
        let queued = self.enqueue_tx(frame);
        if queued {
            crate::defer_poll_wake(self.readers.clone(), IoEvents::IN);
        }
        queued
    }

    /// Like `tun_net_xmit`, a frame above the MTU or a full queue drops the
    /// frame instead of stalling egress.
    fn enqueue_tx(&self, frame: &[u8]) -> bool {
        if frame.len() > self.frame_limit.load(Ordering::Acquire) || !self.tx.push_back(frame) {
            self.tx_dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        true
    }
}

/// Router-side half of a TUN interface.
pub(crate) struct TunDevice {
    shared: Arc<TunShared>,
}

impl Device for TunDevice {
    fn name(&self) -> &str {
        self.shared.name()
    }

    fn receive(&mut self, _: u64, deliver: &mut dyn FnMut(&[u8])) -> usize {
        let Some(packet) = self.shared.rx.pop_front() else {
            return 0;
        };
        deliver(&packet);
        packet.len()
    }
    fn send(&mut self, _: IpAddress, packet: &[u8], _: u64) -> NetDeviceResult<usize> {
        Ok(if self.shared.push_tx(packet) {
            packet.len()
        } else {
            0
        })
    }
    fn drops(&mut self) -> (u64, u64) {
        (
            self.shared.rx_dropped.swap(0, Ordering::Relaxed),
            self.shared.tx_dropped.swap(0, Ordering::Relaxed),
        )
    }
}

/// Ethernet frame port whose "wire" is a TAP file's queues.
struct TapPort {
    shared: Arc<TunShared>,
    mac: [u8; 6],
}

impl EthernetFramePort for TapPort {
    fn device_name(&self) -> &str {
        self.shared.name()
    }

    fn mac_address(&self) -> [u8; 6] {
        self.mac
    }

    fn transmit(&mut self, frame: &ProtocolEthernetFrame) -> NetDeviceResult {
        if self.shared.push_tx(frame.packet()) {
            Ok(())
        } else {
            Err(NetDeviceError::Dropped)
        }
    }

    fn receive(&mut self) -> NetDeviceResult<ProtocolEthernetFrame> {
        let frame = self.shared.rx.pop_front().ok_or(NetDeviceError::Again)?;
        ProtocolEthernetFrame::copy_from_slice(&frame)
    }
}

/// A locally administered unicast MAC derived from the interface id; Linux
/// picks a random one when it sets up a TAP device.
pub(crate) fn tap_mac(interface_id: InterfaceId) -> [u8; 6] {
    let [a, b, c, d] = interface_id.get().to_be_bytes();
    [0x02, 0x00, a, b, c, d]
}

/// Creates a TUN router device and the state its file keeps.
pub(crate) fn create_tun(name: String) -> (TunDevice, Arc<TunShared>) {
    let shared = TunShared::new(name, 0);
    (
        TunDevice {
            shared: shared.clone(),
        },
        shared,
    )
}

/// Creates a TAP interface: the Ethernet adapter over a [`TapPort`].
pub(crate) fn create_tap(
    interface_id: InterfaceId,
    name: String,
    mac: [u8; 6],
) -> (EthernetDevice, Arc<TunShared>) {
    let shared = TunShared::new(name.clone(), ETH_HLEN);
    let port = TapPort {
        shared: shared.clone(),
        mac,
    };
    let device = EthernetDevice::new(interface_id, name, Box::new(port), None);
    // `eth_type_trans` passes multicast frames up; unicast frames for another
    // host become `PACKET_OTHERHOST` and IP/ARP drop them.

    (device, shared)
}
