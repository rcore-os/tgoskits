//! TUN/TAP devices driven by `/dev/net/tun`.
//!
//! Userspace is the link. A TUN exchanges bare IP packets and a TAP exchanges
//! Ethernet frames with the attached file through two bounded queues. Like
//! loopback, these devices stay outside the IRQ-backed queue runtime: a write
//! publishes protocol work with [`crate::request_poll`], and the router polls
//! the device directly.

use alloc::{boxed::Box, collections::VecDeque, string::String, sync::Arc, vec, vec::Vec};
use core::{
    net::IpAddr,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

use ax_sync::RawSpinLock;
use axpoll::IoEvents;
use axpoll_set::PollSet;

use crate::{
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
    fn new() -> Self {
        Self(RawSpinLock::new_initialized(VecDeque::with_capacity(
            TUN_QUEUE_LEN,
        )))
    }

    /// Appends a frame, or returns `false` when the queue is full.
    fn push_back(&self, frame: Box<[u8]>) -> bool {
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

const MAX_QUEUES: usize = 256;
const FLOW_SLOTS: usize = 1024;

/// One open file description owns a separate read queue and wait set.
/// A disabled endpoint stays alive and can be attached again.
pub struct TunEndpoint {
    tx: TunQueue,
    readers: Arc<PollSet>,
    enabled: AtomicBool,
    features: u16,
}

impl TunEndpoint {
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// Device framing selected when the first queue was opened.
    pub fn features(&self) -> u16 {
        self.features
    }

    pub fn pop_tx(&self) -> Option<Box<[u8]>> {
        self.tx.pop_front()
    }

    pub fn has_tx(&self) -> bool {
        !self.tx.is_empty()
    }

    pub fn readers(&self) -> &PollSet {
        &self.readers
    }
}

struct AttachState {
    // The active prefix is the routing table. Disabled files occupy the
    // suffix and still count towards both the limit and last-close check.
    files: Vec<Arc<TunEndpoint>>,
    active: usize,
    multi: Option<bool>,
    dying: bool,
    flows: Vec<Option<(u32, usize)>>,
}

impl AttachState {
    fn disable(&mut self, index: usize) {
        self.active -= 1;
        self.files.swap(index, self.active);
        let queue = &self.files[self.active];
        queue.enabled.store(false, Ordering::Release);
        queue.tx.clear();
        for slot in &mut self.flows {
            if let Some((_, target)) = slot {
                if *target == index {
                    *slot = None;
                } else if *target == self.active {
                    *target = index;
                }
            }
        }
    }
}

/// Symmetric IPv4/IPv6 flow key. A reply swaps both addresses and ports.
/// Fragments share one key regardless of transport header availability.
fn flow_key(packet: &[u8]) -> Option<u32> {
    let (src, dst, protocol, offset, fragment) = match packet.first()? >> 4 {
        4 if packet.len() >= 20 => (
            &packet[12..16],
            &packet[16..20],
            packet[9],
            usize::from(packet[0] & 15) * 4,
            packet[6] & 0x3f != 0 || packet[7] != 0,
        ),
        6 if packet.len() >= 40 => (
            &packet[8..24],
            &packet[24..40],
            packet[6],
            40,
            packet[6] == 44,
        ),
        _ => return None,
    };
    let (a, b) = if !fragment && matches!(protocol, 6 | 17) {
        let ports = packet.get(offset..offset + 4)?;
        (&ports[..2], &ports[2..])
    } else {
        (&[][..], &[][..])
    };
    let mut endpoints = [(src, a), (dst, b)];
    endpoints.sort_unstable();
    Some(
        endpoints
            .into_iter()
            .flat_map(|(addr, port)| addr.iter().chain(port))
            .fold(u32::from(protocol), |hash, &byte| {
                hash.rotate_left(5)
                    .wrapping_add(u32::from(byte))
                    .wrapping_mul(0x9e3779b1)
            }),
    )
}

/// State shared by the router-side device and the `/dev/net/tun` file.
pub struct TunShared {
    name: String,
    /// Frames written by userspace, drained by the protocol executor.
    rx: TunQueue,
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
            attach: RawSpinLock::new_initialized(AttachState {
                files: Vec::with_capacity(MAX_QUEUES),
                active: 0,
                multi: None,
                dying: false,
                flows: vec![None; FLOW_SLOTS],
            }),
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

    /// Whether an existing device accepts the requested queue mode.
    pub fn supports_mode(&self, multi: bool) -> bool {
        self.attach
            .lock_irqsave()
            .multi
            .is_none_or(|mode| mode == multi)
    }

    /// The first file selects the queue mode for the lifetime of the device.
    pub fn open_queue(&self, multi: bool, features: u16) -> Option<Arc<TunEndpoint>> {
        let mut endpoint = Arc::new(TunEndpoint {
            tx: TunQueue::new(),
            readers: Arc::new(PollSet::new()),
            enabled: AtomicBool::new(true),
            features,
        });
        let mut state = self.attach.lock_irqsave();
        if state.dying
            || state.multi.is_some_and(|mode| mode != multi)
            || state.files.len() >= if multi { MAX_QUEUES } else { 1 }
        {
            return None;
        }
        if let Some(first) = state.files.first() {
            Arc::get_mut(&mut endpoint)?.features = first.features;
        }
        state.multi = Some(multi);
        let index = state.active;
        state.files.insert(index, endpoint.clone());
        state.active += 1;
        Some(endpoint)
    }

    /// Disable purges only this endpoint. Re-enabling appends it to the
    /// active prefix without allocating another slot.
    pub fn set_queue_enabled(&self, endpoint: &Arc<TunEndpoint>, enable: bool) -> bool {
        let mut state = self.attach.lock_irqsave();
        if state.multi != Some(true) || state.dying {
            return false;
        }
        let Some(index) = state
            .files
            .iter()
            .position(|file| Arc::ptr_eq(file, endpoint))
        else {
            return false;
        };
        if enable == (index < state.active) {
            return false;
        }
        if enable {
            let next = state.active;
            state.files.swap(next, index);
            state.active += 1;
            endpoint.enabled.store(true, Ordering::Release);
        } else {
            state.disable(index);
        }
        true
    }

    /// Returns true only to the owner responsible for unregistering the device.
    pub fn close_queue(&self, endpoint: &Arc<TunEndpoint>) -> bool {
        let mut state = self.attach.lock_irqsave();
        let Some(mut index) = state
            .files
            .iter()
            .position(|file| Arc::ptr_eq(file, endpoint))
        else {
            return false;
        };
        if index < state.active {
            state.disable(index);
            index = state.active;
        }
        state.files.swap_remove(index);
        state.dying = state.files.is_empty() && !self.is_persistent();
        state.dying
    }

    /// Snapshot of maximum and currently active combined channels.
    pub fn channels(&self) -> (u32, u32) {
        let state = self.attach.lock_irqsave();
        (
            if state.multi == Some(true) {
                MAX_QUEUES as u32
            } else {
                1
            },
            state.active as u32,
        )
    }

    /// Carrier remains present while a disabled file still owns the device.
    pub fn is_attached(&self) -> bool {
        !self.attach.lock_irqsave().files.is_empty()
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
            let mut readers = Vec::with_capacity(MAX_QUEUES);
            readers.extend(
                self.attach
                    .lock_irqsave()
                    .files
                    .iter()
                    .map(|file| file.readers.clone()),
            );
            for waiter in readers {
                crate::defer_poll_wake(waiter, IoEvents::OUT);
            }
        }
    }

    pub(crate) fn set_mtu(&self, mtu: usize) {
        self.frame_limit
            .store(mtu + self.header_len, Ordering::Release);
    }

    /// Userspace writes share protocol ingress. Remember the incoming
    /// endpoint so the reverse flow can be routed back to the same file.
    pub fn push_rx(&self, endpoint: &Arc<TunEndpoint>, frame: &[u8]) {
        if frame.len() > STANDARD_MTU + self.header_len {
            self.rx_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if let Some(hash) = flow_key(&frame[self.header_len.min(frame.len())..]) {
            let mut state = self.attach.lock_irqsave();
            if state.active > 1
                && let Some(index) = state.files[..state.active]
                    .iter()
                    .position(|file| Arc::ptr_eq(file, endpoint))
            {
                state.flows[hash as usize % FLOW_SLOTS] = Some((hash, index));
            }
        }
        if self.rx.push_back(Box::from(frame)) {
            crate::request_poll();
        } else {
            self.rx_dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Serialize selection and publication with detach so a purged queue
    /// can never receive a late frame from its previous attachment.
    fn push_tx(&self, frame: &[u8]) -> bool {
        if frame.len() > self.frame_limit.load(Ordering::Acquire) {
            self.tx_dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let hash = frame.get(self.header_len..).and_then(flow_key).unwrap_or(0);
        let frame = Box::from(frame);
        let readers = {
            let state = self.attach.lock_irqsave();
            let index = state.flows[hash as usize % FLOW_SLOTS]
                .filter(|&(key, _)| key == hash)
                .map_or_else(
                    || ((u64::from(hash) * state.active as u64) >> 32) as usize,
                    |(_, index)| index,
                );
            let Some(endpoint) = state.files[..state.active].get(index) else {
                self.tx_dropped.fetch_add(1, Ordering::Relaxed);
                return false;
            };
            if !endpoint.tx.push_back(frame) {
                self.tx_dropped.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            endpoint.readers.clone()
        };
        crate::defer_poll_wake(readers, IoEvents::IN);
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

    fn receive(
        &mut self,
        _: u64,
        _: &mut crate::namespace::Taps,
        deliver: &mut dyn FnMut(&[u8]),
    ) -> usize {
        let Some(packet) = self.shared.rx.pop_front() else {
            return 0;
        };
        deliver(&packet);
        packet.len()
    }
    fn send(&mut self, _: IpAddr, packet: &[u8], _: u64) -> NetDeviceResult<usize> {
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
    routes: crate::router::SharedRouteTable,
) -> (EthernetDevice, Arc<TunShared>) {
    let shared = TunShared::new(name.clone(), ETH_HLEN);
    let port = TapPort {
        shared: shared.clone(),
        mac,
    };
    let device = EthernetDevice::new(interface_id, name, Box::new(port), None, routes);
    // `eth_type_trans` passes multicast frames up; unicast frames for another
    // host become `PACKET_OTHERHOST` and IP/ARP drop them.

    (device, shared)
}
