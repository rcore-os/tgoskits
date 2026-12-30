//! TUN/TAP devices driven by `/dev/net/tun`.
//!
//! Userspace is the link. A TUN exchanges bare IP packets and a TAP exchanges
//! Ethernet frames with the attached file through two bounded queues. Like
//! loopback, these devices stay outside the IRQ-backed queue runtime: a write
//! publishes protocol work with [`crate::request_poll`], and the router polls
//! the device directly.

use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use core::{
    net::IpAddr,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

use ax_lazyinit::OnceLock;
use axpoll::IoEvents;
use axpoll_set::PollSet;
use concurrent_queue::ConcurrentQueue;

use crate::{
    NetError, NetResult,
    command::Commands,
    config::{InterfaceId, InterfaceKind},
    consts::STANDARD_MTU,
    device::{Device, EthernetDevice, EthernetPort, NetDeviceResult},
};

/// Frames buffered per direction, Linux `TUN_READQ_SIZE`.
const TUN_QUEUE_LEN: usize = 500;

/// `ETH_HLEN`, the link header a TAP carries on top of its MTU.
const ETH_HLEN: usize = 14;

const MAX_QUEUES: usize = 256;
const FLOW_SLOTS: usize = 1024;

/// One open file description owns its read queue and wait set. A new
/// activation number prevents late packets from teaching a stale flow.
pub struct TunEndpoint {
    shared: Arc<TunShared>,
    tx: ConcurrentQueue<Box<[u8]>>,
    readers: Arc<PollSet>,
    activation: AtomicU64,
    features: u16,
}

impl TunEndpoint {
    pub fn is_enabled(&self) -> bool {
        self.activation.load(Ordering::Acquire) != 0
    }

    /// Device framing selected when the first queue was opened.
    pub fn features(&self) -> u16 {
        self.features
    }

    pub fn pop_tx(&self) -> Option<Box<[u8]>> {
        self.tx.pop().ok()
    }

    pub fn has_tx(&self) -> bool {
        !self.tx.is_empty()
    }

    /// The framing of the link owning this endpoint.
    pub fn kind(&self) -> InterfaceKind {
        if self.shared.header_len == ETH_HLEN {
            InterfaceKind::Tap
        } else {
            InterfaceKind::Tun
        }
    }

    /// The device that owns this queue, including while disabled.
    pub fn shared(&self) -> &Arc<TunShared> {
        &self.shared
    }

    /// Unregistration closes both active and disabled queues.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
    /// Disabling a queue also purges its packets before the owner replies.
    pub fn set_queue_enabled(self: &Arc<Self>, enable: bool) -> bool {
        let endpoint = self.clone();
        self.shared
            .change(move |state, shared| {
                if shared.multi.get() != Some(&true) || state.dying {
                    return Err(NetError::InvalidInput);
                }
                let index = state
                    .files
                    .iter()
                    .position(|file| Arc::ptr_eq(file, &endpoint))
                    .ok_or(NetError::NotFound)?;
                if enable == (index < state.active) {
                    return Err(NetError::InvalidInput);
                }
                if enable {
                    state.enable(index);
                } else {
                    state.disable(index);
                }
                Ok(())
            })
            .is_ok()
    }

    /// Returns true only to the owner responsible for unregistering the device.
    pub fn close_queue(self: &Arc<Self>) -> bool {
        let endpoint = self.clone();
        self.shared
            .change(move |state, shared| {
                let mut index = state
                    .files
                    .iter()
                    .position(|file| Arc::ptr_eq(file, &endpoint))
                    .ok_or(NetError::NotFound)?;
                if index < state.active {
                    state.disable(index);
                    index = state.active;
                }
                state.files.swap_remove(index);
                state.dying = state.files.is_empty() && !shared.is_persistent();
                Ok(state.dying)
            })
            .unwrap_or(false)
    }

    /// The owner learns the reverse flow only after successful enqueue.
    pub fn push_rx(&self, frame: &[u8]) {
        if frame.len() > STANDARD_MTU + self.shared.header_len {
            self.shared.rx_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let packet = Ingress {
            activation: self.activation.load(Ordering::Acquire),
            bytes: Box::from(frame),
        };
        if self.shared.rx.push(packet).is_ok() {
            crate::request_poll();
        } else {
            self.shared.rx_dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

struct Ingress {
    activation: u64,
    bytes: Box<[u8]>,
}

/// Only the link worker reads or changes the active prefix, queue assignments
/// and reverse flow table. File operations use bounded packet queues.
struct AttachState {
    files: Vec<Arc<TunEndpoint>>,
    active: usize,
    next_activation: u64,
    dying: bool,
    flows: Vec<Option<(u32, usize)>>,
}

impl AttachState {
    fn enable(&mut self, index: usize) {
        self.files.swap(index, self.active);
        self.next_activation = self.next_activation.wrapping_add(1).max(1);
        self.files[self.active]
            .activation
            .store(self.next_activation, Ordering::Release);
        self.active += 1;
        if self.active == 2 && self.flows.is_empty() {
            self.flows.resize(FLOW_SLOTS, None);
        }
    }

    fn disable(&mut self, index: usize) {
        self.active -= 1;
        self.files.swap(index, self.active);
        let queue = &self.files[self.active];
        queue.activation.store(0, Ordering::Release);
        while queue.tx.pop().is_ok() {}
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

    fn learn(&mut self, activation: u64, packet: &[u8]) {
        if self.active > 1
            && activation != 0
            && let Some(hash) = flow_key(packet)
            && let Some(index) = self.files[..self.active]
                .iter()
                .position(|file| file.activation.load(Ordering::Relaxed) == activation)
        {
            self.flows[hash as usize % FLOW_SLOTS] = Some((hash, index));
        }
    }

    fn select(&self, packet: &[u8]) -> Option<&TunEndpoint> {
        if self.active <= 1 {
            return self.files[..self.active].first().map(Arc::as_ref);
        }
        let hash = flow_key(packet).unwrap_or(0);
        let index = self.flows[hash as usize % FLOW_SLOTS]
            .filter(|&(key, _)| key == hash)
            .map_or_else(
                || ((u64::from(hash) * self.active as u64) >> 32) as usize,
                |(_, index)| index,
            );
        Some(&self.files[index])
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

/// Shared file-facing queues and the device owner's published state.
pub struct TunShared {
    name: String,
    rx: ConcurrentQueue<Ingress>,
    commands: Commands<AttachState>,
    multi: OnceLock<bool>,
    active: AtomicUsize,
    attached: AtomicBool,
    persist: AtomicBool,
    up: AtomicBool,
    wake_writers: AtomicBool,
    /// MTU plus link header, the largest frame handed to read(2).
    frame_limit: AtomicUsize,
    header_len: usize,
    rx_dropped: AtomicU64,
    tx_dropped: AtomicU64,
}

impl TunShared {
    fn new(name: String, header_len: usize) -> Arc<Self> {
        Arc::new(Self {
            name,
            rx: ConcurrentQueue::bounded(TUN_QUEUE_LEN),
            commands: Commands::new(),
            multi: OnceLock::new(),
            active: AtomicUsize::new(0),
            attached: AtomicBool::new(false),
            persist: AtomicBool::new(false),
            up: AtomicBool::new(false),
            wake_writers: AtomicBool::new(false),
            frame_limit: AtomicUsize::new(STANDARD_MTU + header_len),
            header_len,
            rx_dropped: AtomicU64::new(0),
            tx_dropped: AtomicU64::new(0),
        })
    }

    /// Returns the initial driver label. Use tun_interface for the live network name.
    pub fn name(&self) -> &str {
        &self.name
    }

    fn change<R: Send + 'static>(
        self: &Arc<Self>,
        operation: impl FnOnce(&mut AttachState, &Arc<Self>) -> NetResult<R> + Send + 'static,
    ) -> NetResult<R> {
        if crate::SHUTDOWN_STARTED.load(Ordering::Acquire) {
            return Err(NetError::BadState);
        }
        let shared = self.clone();
        self.commands.submit(
            move |state| {
                let result = operation(state, &shared)?;
                shared.active.store(state.active, Ordering::Release);
                shared
                    .attached
                    .store(!state.files.is_empty(), Ordering::Release);
                Ok(result)
            },
            crate::request_poll,
        )
    }

    /// Whether an existing device accepts the requested queue mode.
    pub fn supports_mode(&self, multi: bool) -> bool {
        self.multi.get().is_none_or(|mode| *mode == multi)
    }

    /// The first file selects the queue mode for the lifetime of the device.
    pub fn open_queue(
        self: &Arc<Self>,
        multi: bool,
        features: u16,
        readers: Arc<PollSet>,
    ) -> Option<Arc<TunEndpoint>> {
        self.change(move |state, shared| {
            if state.dying
                || !shared.supports_mode(multi)
                || state.files.len() >= if multi { MAX_QUEUES } else { 1 }
            {
                return Err(NetError::ResourceBusy);
            }
            shared.multi.call_once(|| multi);
            let endpoint = Arc::new(TunEndpoint {
                tx: ConcurrentQueue::bounded(TUN_QUEUE_LEN),
                readers,
                shared: shared.clone(),
                activation: AtomicU64::new(0),
                features: state.files.first().map_or(features, |file| file.features),
            });
            let index = state.files.len();
            state.files.push(endpoint.clone());
            state.enable(index);
            Ok(endpoint)
        })
        .ok()
    }

    /// Snapshot of maximum and currently active combined channels.
    pub fn channels(&self) -> (u32, u32) {
        let active = self.active.load(Ordering::Acquire);
        let max = if self.multi.get() == Some(&true) {
            MAX_QUEUES
        } else {
            1
        };
        (max as u32, active as u32)
    }

    /// Carrier remains present while a disabled file still owns the device.
    pub fn is_attached(&self) -> bool {
        self.attached.load(Ordering::Acquire)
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
        if !self.up.swap(up, Ordering::AcqRel) && up {
            self.wake_writers.store(true, Ordering::Release);
            crate::request_poll();
        }
    }

    pub(crate) fn set_mtu(&self, mtu: usize) {
        self.frame_limit
            .store(mtu + self.header_len, Ordering::Release);
    }
}

/// Link state stays with the router, including for Ethernet over TAP.
pub(crate) struct TunDevice {
    shared: Arc<TunShared>,
    queues: AttachState,
}

impl TunDevice {
    fn new(shared: &Arc<TunShared>) -> Self {
        Self {
            shared: shared.clone(),
            queues: AttachState {
                files: Vec::new(),
                active: 0,
                next_activation: 0,
                dying: false,
                flows: Vec::new(),
            },
        }
    }

    pub(super) fn pop_rx(&mut self) -> Option<Box<[u8]>> {
        if self
            .shared
            .commands
            .dispatch(&mut self.queues, crate::namespace::POLL_BATCH)
        {
            crate::request_poll();
        }
        if self.shared.wake_writers.swap(false, Ordering::AcqRel) {
            for endpoint in &self.queues.files {
                crate::defer_poll_wake(endpoint.readers.clone(), IoEvents::OUT);
            }
        }
        let packet = self.shared.rx.pop().ok()?;
        if let Some(ip) = packet.bytes.get(self.shared.header_len..) {
            self.queues.learn(packet.activation, ip);
        }
        Some(packet.bytes)
    }

    // The same owner selects, enqueues, detaches and purges each endpoint.
    pub(super) fn push_tx(&self, frame: impl AsRef<[u8]> + Into<Box<[u8]>>) -> bool {
        let bytes = frame.as_ref();
        let endpoint = bytes
            .get(self.shared.header_len..)
            .and_then(|ip| self.queues.select(ip));
        if bytes.len() <= self.shared.frame_limit.load(Ordering::Acquire)
            && let Some(endpoint) = endpoint
            && endpoint.tx.push(frame.into()).is_ok()
        {
            crate::defer_poll_wake(endpoint.readers.clone(), IoEvents::IN);
            true
        } else {
            self.shared.tx_dropped.fetch_add(1, Ordering::Relaxed);
            false
        }
    }
}

impl Drop for TunDevice {
    fn drop(&mut self) {
        self.shared.commands.close();
        // The router owns every queue, including the disabled suffix. A file
        // can still upgrade its weak reference during an in-flight operation.
        for endpoint in &self.queues.files {
            endpoint.tx.close();
            while endpoint.tx.pop().is_ok() {}
            crate::defer_poll_wake(endpoint.readers.clone(), IoEvents::ERR);
        }
    }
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
        let Some(packet) = self.pop_rx() else {
            return 0;
        };
        deliver(&packet);
        packet.len()
    }
    fn send(&mut self, _: IpAddr, packet: &[u8], _: u64) -> NetDeviceResult<usize> {
        Ok(if self.push_tx(packet) {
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

/// A locally administered unicast MAC derived from the interface id; Linux
/// picks a random one when it sets up a TAP device.
pub(crate) fn tap_mac(interface_id: InterfaceId) -> [u8; 6] {
    let [a, b, c, d] = interface_id.get().to_be_bytes();
    [0x02, 0x00, a, b, c, d]
}

/// Creates a TUN router device and the state its file keeps.
pub(crate) fn create_tun(name: String) -> (TunDevice, Arc<TunShared>) {
    let shared = TunShared::new(name, 0);
    (TunDevice::new(&shared), shared)
}

/// Attaches a TAP file directly to an Ethernet link.
pub(crate) fn create_tap(
    interface_id: InterfaceId,
    name: String,
    mac: [u8; 6],
    routes: crate::router::SharedRouteTable,
) -> (EthernetDevice, Arc<TunShared>) {
    let shared = TunShared::new(name.clone(), ETH_HLEN);
    let port = EthernetPort::Tap(TunDevice::new(&shared));
    let device = EthernetDevice::new(interface_id, name, mac, port, None, routes);
    // `eth_type_trans` passes multicast frames up; unicast frames for another
    // host become `PACKET_OTHERHOST` and IP/ARP drop them.

    (device, shared)
}
