//! Namespace ownership and per-CPU transport processing.
//!
//! Socket operation order is serialized by its shard. Device work and user
//! copies run outside that lock. TCP hashes canonical wire tuples so
//! handshakes, accepted sockets and TIME_WAIT stay on a single worker.
//! UDP keeps a port index because connect can change peers without moving
//! already queued datagrams. Lock order is socket state, UDP bucket, engine.
//! Worker ingress queues never need the engine lock to publish a packet.
use alloc::{
    borrow::Cow,
    collections::{BTreeMap, VecDeque},
    sync::Weak,
};
use core::{
    hash::BuildHasher,
    net::SocketAddr,
    sync::atomic::{AtomicU16, AtomicU64, AtomicUsize},
};

use ax_net::{Config, SocketId, Stack};

use super::*;

type FrameHandler = dyn Fn(InterfaceId, &[u8]) + Send + Sync;

/// A subscription remains active until its last handle is dropped.
#[derive(Clone)]
pub struct FrameSubscription(Arc<FrameHandler>);

#[derive(Clone, Default)]
pub(crate) struct Taps(Arc<ax_sync::RawSpinLock<Vec<Weak<FrameHandler>>>>);
impl Taps {
    pub(crate) fn deliver(&self, id: InterfaceId, packet: &[u8]) {
        let listeners: Vec<_> = self.0.lock().iter().filter_map(Weak::upgrade).collect();
        for listener in listeners {
            listener(id, packet);
        }
    }
}

static SPACES: LazyLock<Mutex<Vec<Weak<NetworkNamespace>>>> =
    LazyLock::new(|| Mutex::new_initialized(Vec::new()));
static WORKERS: OnceLock<Vec<ProtocolPollRuntime>> = OnceLock::new();
static HANDLES: Mutex<Vec<ax_task::thread::ThreadHandle>> = Mutex::new(Vec::new());
static SEQUENCE: AtomicU64 = AtomicU64::new(1);

pub(crate) struct Interest {
    pub poll: Arc<PollSet>,
    pub version: AtomicU64,
}
impl Interest {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            poll: Arc::new(PollSet::new()),
            version: AtomicU64::new(0),
        })
    }
    pub fn publish(&self, events: IoEvents) {
        self.version.fetch_add(1, Ordering::Release);
        if !events.is_empty() {
            defer_poll_wake(self.poll.clone(), events)
        }
    }
}
#[derive(Clone, Copy)]
enum Delivery {
    Normal,
    Broadcast,
    RawOnly,
}

struct Input {
    id: InterfaceId,
    packet: Vec<u8>,
    delivery: Delivery,
}

const INGRESS_LIMIT: usize = 512;
const POLL_BATCH: usize = 64;

#[derive(Default)]
struct Ingress {
    packets: VecDeque<Input>,
    drops: BTreeMap<InterfaceId, u64>,
}

pub(crate) struct Engine {
    pub stack: Stack,
    // Account loopback on the producing worker without touching the device service.
    local_bytes: u64,
    local_packets: u64,
    // Connect is the only owned operation submitted by this runtime.
    // Drain completed opens even if a nonblocking caller only uses epoll.
    // Each live socket retains at most one result, consumed by status or close.
    pub connects: BTreeMap<ax_net::RequestId, ax_net::R<()>>,
    pub interests: BTreeMap<SocketId, Weak<Interest>>,
}

/// The UDP index mirrors only routing and bind constraints. Queued data
/// and the endpoint itself remain exclusively on the selected shard.
pub(crate) struct UdpRoute {
    pub local: SocketAddr,
    pub peer: Option<SocketAddr>,
    pub opts: ax_net::Options,
    pub shard: usize,
    pub id: SocketId,
    pub closed: bool,
}

impl UdpRoute {
    pub fn conflicts(&self, local: SocketAddr, opts: ax_net::Options) -> bool {
        let dual =
            |a: SocketAddr, o: ax_net::Options| a.ip() == Ipv6Addr::UNSPECIFIED && !o.v6_only;
        (local.is_ipv6() == self.local.is_ipv6()
            || dual(local, opts)
            || dual(self.local, self.opts))
            && (local.ip().is_unspecified()
                || self.local.ip().is_unspecified()
                || self.local.ip() == local.ip())
            && !(opts.reuse_port && self.opts.reuse_port)
            && !(opts.reuse_addr && self.opts.reuse_addr)
    }

    fn rank(&self, local: SocketAddr, peer: SocketAddr) -> Option<(bool, bool)> {
        if self.closed
            || self.peer.is_some_and(|p| p != peer)
            || (self.local.is_ipv6() != local.is_ipv6()
                && !(self.local.is_ipv6() && !self.opts.v6_only))
            || (!self.local.ip().is_unspecified() && self.local.ip() != local.ip())
        {
            return None;
        }
        Some((self.peer.is_some(), !self.local.ip().is_unspecified()))
    }
}

/// A network namespace is kept alive by each of its open sockets.
pub struct NetworkNamespace {
    pub(crate) control: Arc<NetControl>,
    pub(crate) service: Mutex<Service>,
    pub(crate) shards: Vec<Mutex<Engine>>,
    fragments: Mutex<Stack>,
    ephemeral: AtomicU16,
    hash: hashbrown::DefaultHashBuilder,
    ingress: Vec<Mutex<Ingress>>,
    udp: Vec<Mutex<BTreeMap<u16, Vec<UdpRoute>>>>,
    // Only a subscribed raw protocol needs a copy on the control shard.
    pub(crate) raw_listeners: [AtomicUsize; 256],
    taps: Taps,
}

fn stack(random: &mut ChaCha20Rng) -> Stack {
    let mut s = Stack::new(Config {
        seed: random.next_u64(),
        ..Default::default()
    });
    s.set_loopback_mtu(consts::LOOPBACK_MTU)
        .expect("valid loopback MTU");
    let mut entropy = [0; 32];
    random.fill_bytes(&mut entropy);
    s.seed_tcp(entropy);
    s.advance(service::now(), 0);
    s
}
fn spaces() -> Vec<Arc<NetworkNamespace>> {
    let mut spaces = SPACES.lock();
    spaces.retain(|w| w.strong_count() > 0);
    spaces.iter().filter_map(Weak::upgrade).collect()
}
pub(super) fn prepare_workers(owner: usize) {
    let cpus: Vec<_> = ax_task::sched::active_cpu_set()
        .expect("network CPU topology")
        .iter()
        .map(ax_task::sched::CpuId::as_usize)
        .filter(|&cpu| cpu != owner)
        .collect();
    let workers = WORKERS.call_once(|| {
        (0..cpus.len())
            .map(|_| ProtocolPollRuntime::new())
            .collect()
    });
    for (i, cpu) in cpus.into_iter().enumerate() {
        let mut set = ax_task::sched::CpuSet::empty(ax_percpu::cpu_num());
        assert!(set.insert(ax_task::sched::CpuId::new(cpu as u32)));
        let worker = &workers[i];
        let thread = ax_task::thread::ThreadBuilder::new(format!("net-flow-{cpu}"))
            .affinity(set)
            .spawn(move || {
                assert_eq!(ax_percpu::this_cpu_id(), cpu);
                let mut budget = ProtocolPollBudget::new(ax_time::monotonic_time_nanos());
                loop {
                    let generation = worker.requested_generation();
                    let mut next = None;
                    for ns in spaces() {
                        if let Some(deadline) = ns.drive(i + 1) {
                            next = Some(next.map_or(deadline, |t: u64| t.min(deadline)));
                        }
                    }
                    worker.complete(generation);
                    if worker.stopped() {
                        break;
                    }
                    if budget.consume(ax_time::monotonic_time_nanos()).is_some() {
                        yield_network_thread();
                        budget.reset(ax_time::monotonic_time_nanos());
                    }
                    if worker.finish_cycle(|| false) {
                        continue;
                    }
                    if let Some(t) = next {
                        worker
                            .wait_timeout(Duration::from_millis(t.saturating_sub(service::now())));
                    } else {
                        worker.wait();
                    }
                }
            })
            .expect("pin network flow worker");
        HANDLES.lock().push(thread);
    }
}
pub(super) fn shutdown_workers() -> Result<(), NetworkRuntimeError> {
    if let Some(workers) = WORKERS.get() {
        for worker in workers {
            worker.stop();
        }
    }
    let handles = core::mem::take(&mut *HANDLES.lock());
    for worker in handles {
        worker.join().map_err(NetworkRuntimeError::WorkerJoin)?;
    }
    Ok(())
}
pub(crate) fn schedule(shard: usize) {
    if shard == 0 {
        request_poll()
    } else {
        WORKERS.get().expect("network worker")[shard - 1].request();
    }
}
pub(super) fn poll_devices() -> bool {
    let mut more = false;
    for ns in spaces() {
        more |= ns
            .service
            .lock()
            .poll(|id, bytes| ns.receive(id, Cow::Borrowed(bytes)));
        ns.fragments.lock().advance(service::now(), 0);
        ns.drive(0);
    }
    more
}
pub(super) fn deadline() -> Option<u64> {
    spaces()
        .into_iter()
        .filter_map(|ns| {
            let device = ns.service.lock().deadline();
            let fragments = ns.fragments.lock().next_deadline();
            let flow = ns.shards[0].lock().stack.next_deadline();
            device.into_iter().chain(flow).chain(fragments).min()
        })
        .min()
}

fn endpoints(p: &[u8]) -> Option<(IpAddr, IpAddr, usize, u8, bool)> {
    match p.first()? >> 4 {
        4 => {
            let h = etherparse::Ipv4HeaderSlice::from_slice(p).ok()?;
            Some((
                h.source_addr().into(),
                h.destination_addr().into(),
                h.slice().len(),
                h.protocol().0,
                h.is_fragmenting_payload(),
            ))
        }
        6 => {
            let h = etherparse::Ipv6HeaderSlice::from_slice(p).ok()?;
            let mut n = 40;
            let mut proto = h.next_header().0;
            while matches!(proto, 0 | 43 | 60) {
                proto = *p.get(n)?;
                n += 8 * (1 + usize::from(*p.get(n + 1)?));
            }
            Some((
                h.source_addr().into(),
                h.destination_addr().into(),
                n,
                proto,
                proto == 44,
            ))
        }
        _ => None,
    }
}
impl NetworkNamespace {
    /// Returns the namespace containing the hardware network devices.
    pub fn root() -> Arc<Self> {
        ROOT.get().expect("network not initialized").clone()
    }
    /// Creates an isolated namespace with only an administratively down loopback.
    pub fn new() -> Arc<Self> {
        let routes = Arc::new(ax_sync::RawSpinRwLock::new_initialized(RouteTable::new()));
        let mut router = Router::new(routes.clone());
        let mut interfaces = Vec::new();
        register_loopback(&mut router, &mut interfaces);
        interfaces[0]
            .flags
            .remove(InterfaceFlags::UP | InterfaceFlags::RUNNING);
        let control = Arc::new(NetControl::new(interfaces, routes, Vec::new()));
        Self::from_parts(control.clone(), Service::new(router, control))
    }
    pub(super) fn from_parts(control: Arc<NetControl>, service: Service) -> Arc<Self> {
        let count = 1 + WORKERS.get().map_or(0, Vec::len);
        // Each namespace consumes a distinct stream, separate from the
        // Wi-Fi stream (zero). Some bare platforms have no boot entropy.
        let stream = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let mut random = ax_plat::boot::boot_entropy().map_or_else(
            || ChaCha20Rng::seed_from_u64(ax_time::monotonic_time_nanos()),
            ChaCha20Rng::from_seed,
        );
        random.set_stream(stream);
        let shards = (0..count)
            .map(|_| {
                Mutex::new_initialized(Engine {
                    stack: stack(&mut random),
                    local_bytes: 0,
                    local_packets: 0,
                    interests: BTreeMap::new(),
                    connects: BTreeMap::new(),
                })
            })
            .collect();
        let taps = service.router.taps.clone();
        let ns = Arc::new(Self {
            control,
            service: Mutex::new_initialized(service),
            shards,
            fragments: Mutex::new_initialized(stack(&mut random)),
            raw_listeners: [const { AtomicUsize::new(0) }; 256],
            ephemeral: AtomicU16::new(random.next_u32() as u16),
            hash: hashbrown::DefaultHashBuilder::default(),
            ingress: (0..count)
                .map(|_| Mutex::new_initialized(Ingress::default()))
                .collect(),
            udp: (0..count)
                .map(|_| Mutex::new_initialized(BTreeMap::new()))
                .collect(),
            taps,
        });
        SPACES.lock().push(Arc::downgrade(&ns));
        ns
    }
    /// Registers an ingress observer. Its callback must not reenter the device.
    pub fn subscribe_frames(&self, callback: Arc<FrameHandler>) -> FrameSubscription {
        let handle = FrameSubscription(callback);
        let mut taps = self.taps.0.lock();
        taps.retain(|v| v.strong_count() > 0);
        taps.push(Arc::downgrade(&handle.0));
        handle
    }
    /// Submits one complete Ethernet frame on this namespace's device.
    pub fn send_frame(&self, id: InterfaceId, frame: &[u8]) -> NetResult<usize> {
        if frame.len() < 14 {
            return Err(NetError::InvalidInput);
        }
        let ret = self.service.lock().router.send_frame(id, frame);
        request_poll();
        ret
    }
    pub(crate) fn port(&self) -> u16 {
        49152 + (self.ephemeral.fetch_add(1, Ordering::Relaxed) & 16383)
    }
    pub(crate) fn udp_bucket(&self, port: u16) -> &Mutex<BTreeMap<u16, Vec<UdpRoute>>> {
        &self.udp[usize::from(port) % self.udp.len()]
    }

    fn flow_hash(&self, local: SocketAddr, peer: SocketAddr) -> usize {
        self.hash.hash_one((local, peer)) as usize
    }

    pub(crate) fn tcp_owner(&self, local: SocketAddr, peer: SocketAddr) -> usize {
        // Keep both halves of a loopback connection on one owner. Independent
        // connections to the same listener still hash by the complete tuple.
        let hash = if local > peer {
            self.flow_hash(peer, local)
        } else {
            self.flow_hash(local, peer)
        };
        hash % self.shards.len()
    }

    fn udp_owner(&self, local: SocketAddr, peer: SocketAddr) -> usize {
        let bucket = self.udp_bucket(local.port()).lock();
        let Some(routes) = bucket.get(&local.port()) else {
            return 0;
        };
        let Some(rank) = routes.iter().filter_map(|r| r.rank(local, peer)).max() else {
            return 0;
        };
        let mut matches = routes
            .iter()
            .rev()
            .filter(|r| r.rank(local, peer) == Some(rank));
        let count = matches.clone().count();
        let index = if matches.clone().all(|r| r.opts.reuse_port) {
            self.flow_hash(local, peer) % count
        } else {
            0
        };
        matches.nth(index).map_or(0, |r| r.shard)
    }

    fn receive(&self, id: InterfaceId, packet: Cow<'_, [u8]>) {
        let p = packet.as_ref();
        let Some((src, dst, offset, proto, fragment)) = endpoints(p) else {
            return;
        };
        let broadcast = self.control.is_input_broadcast(id, dst);
        if !broadcast && !dst.is_multicast() && !self.control.owns(dst) {
            return;
        }
        if fragment {
            let packet = self.fragments.lock().reassemble(p, id.get());
            if let Ok(Some(packet)) = packet {
                self.receive(id, Cow::Owned(packet));
            }
            return;
        }
        let tuple = match proto {
            6 | 17 => {
                let Some(ports) = p.get(offset..offset + 4) else {
                    // Let the transport parser account for a truncated header once.
                    self.enqueue(
                        0,
                        id,
                        packet,
                        if broadcast {
                            Delivery::Broadcast
                        } else {
                            Delivery::Normal
                        },
                    );
                    return;
                };
                let peer = SocketAddr::new(src, u16::from_be_bytes([ports[0], ports[1]]));
                let local = SocketAddr::new(dst, u16::from_be_bytes([ports[2], ports[3]]));
                if proto == 17 && (broadcast || dst.is_multicast()) {
                    // Every member receives one copy. Only shard zero has raw sockets.
                    let bucket = self.udp_bucket(local.port()).lock();
                    let routes = bucket.get(&local.port()).map_or(&[][..], Vec::as_slice);
                    let delivery = if broadcast {
                        Delivery::Broadcast
                    } else {
                        Delivery::Normal
                    };
                    let unmatched = !routes.iter().any(|r| r.rank(local, peer).is_some());
                    for owner in 0..self.shards.len() {
                        if (owner == 0 && unmatched)
                            || routes
                                .iter()
                                .any(|r| r.shard == owner && r.rank(local, peer).is_some())
                        {
                            self.enqueue(owner, id, Cow::Borrowed(p), delivery);
                        } else if owner == 0 && self.raw_listeners[17].load(Ordering::Acquire) != 0
                        {
                            // A raw observer must not count as a second UDP receiver.
                            self.enqueue(0, id, Cow::Borrowed(p), Delivery::RawOnly);
                        }
                    }
                    return;
                }
                Some((proto, local, peer))
            }
            1 | 58 => ax_net::quoted_flow(p),
            _ => None,
        };
        let owner = match tuple {
            Some((6, local, peer)) => self.tcp_owner(local, peer),
            Some((17, local, peer)) => self.udp_owner(local, peer),
            _ => 0,
        };
        if owner != 0 && self.raw_listeners[usize::from(proto)].load(Ordering::Acquire) != 0 {
            self.enqueue(0, id, Cow::Borrowed(p), Delivery::RawOnly);
        }
        self.enqueue(
            owner,
            id,
            packet,
            if broadcast {
                Delivery::Broadcast
            } else {
                Delivery::Normal
            },
        );
    }

    fn enqueue(&self, owner: usize, id: InterfaceId, p: Cow<'_, [u8]>, delivery: Delivery) {
        let mut queue = self.ingress[owner].lock();
        if queue.packets.len() >= INGRESS_LIMIT {
            let count = queue.drops.entry(id).or_default();
            *count = count.saturating_add(1);
            return;
        }
        queue.packets.push_back(Input {
            id,
            packet: p.into_owned(),
            delivery,
        });
        drop(queue);
        schedule(owner);
    }
    fn drive(&self, index: usize) -> Option<u64> {
        let now = service::now();
        let mut queue = self.ingress[index].lock();
        let count = queue.packets.len().min(POLL_BATCH);
        let batch: Vec<_> = queue.packets.drain(..count).collect();
        let pending = !queue.packets.is_empty();
        drop(queue);
        let mut e = self.shards[index].lock();
        e.stack.advance(now, POLL_BATCH);
        // Preserve order across interfaces and raw/broadcast delivery boundaries.
        for run in batch.chunk_by(|a, b| {
            a.id == b.id
                && matches!(
                    (a.delivery, b.delivery),
                    (Delivery::Normal, Delivery::Normal)
                )
        }) {
            let first = &run[0];
            let interface = first.id.get();
            match first.delivery {
                Delivery::Normal => {
                    let mut views = [&[][..]; POLL_BATCH];
                    for (slot, input) in views.iter_mut().zip(run) {
                        *slot = &input.packet;
                    }
                    let _ = e.stack.ingress_batch(interface, &views[..run.len()]);
                }
                Delivery::Broadcast => {
                    let _ = e.stack.ingress_broadcast(interface, &first.packet);
                }
                Delivery::RawOnly => {
                    let _ = e.stack.ingress_raw(interface, &first.packet);
                }
            }
        }
        // Direct delivery can itself generate ACKs or resets. Charge each
        // emitted packet, including those replies, against the same budget.
        let mut local = Vec::new();
        let mut outbound = Vec::new();
        let mut emitted = 0;
        while emitted < POLL_BATCH {
            let Some(packet) = e.stack.pop_packet() else {
                break;
            };
            emitted += 1;
            let Some((src, dst, offset, proto, fragment)) = endpoints(&packet) else {
                continue;
            };
            if !self.control.owns(dst) {
                outbound.push((src, dst, packet));
                continue;
            }
            e.local_bytes = e.local_bytes.saturating_add(packet.len() as u64);
            e.local_packets = e.local_packets.saturating_add(1);
            // UDP needs its bind bucket, which precedes the shard lock. Raw
            // observers and fragments must also pass through normal fan-out.
            if proto == 6
                && !fragment
                && src.is_loopback()
                && dst.is_loopback()
                && self.raw_listeners[6].load(Ordering::Acquire) == 0
                && let Some(ports) = packet.get(offset..offset + 4)
                && self.tcp_owner(
                    SocketAddr::new(dst, u16::from_be_bytes([ports[2], ports[3]])),
                    SocketAddr::new(src, u16::from_be_bytes([ports[0], ports[1]])),
                ) == index
            {
                let _ = e.stack.ingress_on(InterfaceId::LOOPBACK.get(), &packet);
            } else {
                local.push(packet);
            }
        }
        while let Some((token, completion)) = e.stack.pop_completion() {
            let result = completion
                .map(|outcome| {
                    debug_assert!(matches!(outcome, ax_net::Outcome::Connected));
                })
                .map_err(|(_, error)| error);
            e.connects.insert(token, result);
        }
        let mut wakes = Vec::new();
        while let Some(id) = e.stack.pop_event() {
            if let Some(w) = e.interests.get(&id).and_then(Weak::upgrade) {
                wakes.push((w, crate::inet::events(e.stack.readiness(id))));
            }
        }
        let next = e.stack.next_deadline();
        let more = pending || emitted == POLL_BATCH;
        drop(e);
        if more {
            schedule(index);
        }
        for packet in local {
            self.receive(InterfaceId::LOOPBACK, Cow::Owned(packet));
        }
        if !outbound.is_empty() {
            let mut svc = self.service.lock();
            for (src, dst, packet) in outbound {
                if let Some(route) = self
                    .control
                    .routes
                    .read()
                    .select_route_for_source(&dst, &src)
                {
                    svc.router
                        .enqueue_on_device(route.dev, route.next_hop, packet);
                }
            }
            svc.router.flush(now);
            drop(svc);
            if index != 0 {
                request_poll();
            }
        }
        for (w, events) in wakes {
            w.publish(events)
        }
        next
    }
}

impl NetworkNamespace {
    /// Sum transport counters, sampling one engine at a time.
    pub fn snmp_stats(&self) -> ax_net::SnmpStats {
        let mut stats = ax_net::SnmpStats::default();
        for shard in &self.shards {
            stats += shard.lock().stack.snmp_stats();
        }
        stats
    }

    /// Returns ARP/neighbor entries collected from all devices.
    pub fn arp_entries(&self) -> Vec<ArpEntry> {
        self.service.lock().arp_entries()
    }
    /// Returns per-interface RX/TX byte and packet counters for `/proc/net/dev`.
    pub fn net_dev_stats(&self) -> Vec<NetDevStats> {
        let mut stats = self.service.lock().net_dev_stats();
        if let Some(lo) = stats
            .iter_mut()
            .find(|dev| dev.interface_id == InterfaceId::LOOPBACK)
        {
            for shard in &self.shards {
                let engine = shard.lock();
                lo.tx_bytes = lo.tx_bytes.saturating_add(engine.local_bytes);
                lo.rx_bytes = lo.rx_bytes.saturating_add(engine.local_bytes);
                lo.tx_packets = lo.tx_packets.saturating_add(engine.local_packets);
                lo.rx_packets = lo.rx_packets.saturating_add(engine.local_packets);
            }
        }
        for ingress in &self.ingress {
            let queue = ingress.lock();
            for dev in &mut stats {
                if let Some(&count) = queue.drops.get(&dev.interface_id) {
                    dev.rx_dropped = dev.rx_dropped.saturating_add(count);
                }
            }
        }
        stats
    }
    /// Returns a snapshot of all configured network interfaces.
    pub fn interfaces(&self) -> Vec<InterfaceInfo> {
        self.control.interfaces()
    }
    /// Looks up an interface snapshot by name.
    pub fn interface_by_name(&self, name: &str) -> Option<InterfaceInfo> {
        self.control.interface_by_name(name)
    }
    /// Looks up an interface snapshot by stable interface id.
    pub fn interface_by_id(&self, id: InterfaceId) -> Option<InterfaceInfo> {
        self.control.interface_by_id(id)
    }
    /// Returns the IPv4 configuration for an interface by name.
    pub fn ipv4_config(&self, name: &str) -> Option<Ipv4InterfaceConfig> {
        self.control.ipv4_config(name)
    }
    /// Assigns a static IPv4 address to an interface at runtime.
    pub fn set_interface_ipv4(
        &self,
        interface_id: InterfaceId,
        ip: Ipv4Addr,
        prefix_len: u8,
    ) -> NetResult {
        {
            let mut service = self.service.lock();
            service.configure_static_ipv4(
                interface_id,
                Ipv4Address::from(ip.octets()),
                prefix_len,
            )?;
        }
        request_poll();
        Ok(())
    }
    /// Removes a configured IPv4 address from an interface at runtime.
    pub fn remove_interface_ipv4(
        &self,
        interface_id: InterfaceId,
        ip: Ipv4Addr,
        prefix_len: u8,
    ) -> NetResult {
        {
            let mut service = self.service.lock();
            service.remove_static_ipv4(interface_id, Ipv4Address::from(ip.octets()), prefix_len)?;
        }
        request_poll();
        Ok(())
    }
    /// Creates a TUN or TAP interface driven by a `/dev/net/tun` file.
    pub fn create_tun(&self, name: &str, kind: InterfaceKind) -> NetResult<Arc<TunShared>> {
        self.service.lock().create_tun(name, kind)
    }
    /// Finds the queue of a registered TUN or TAP interface by its stable index.
    pub fn tun_shared_by_id(&self, id: InterfaceId) -> Option<Arc<TunShared>> {
        self.control.tun_by_id(id)
    }
    /// Returns the current registration of a held TUN or TAP queue.
    pub fn tun_interface(&self, shared: &Arc<TunShared>) -> Option<InterfaceInfo> {
        self.control.tun_interface(shared)
    }
    /// Renames a TUN or TAP interface without changing its index or queues.
    pub fn rename_tun(&self, id: InterfaceId, name: &str) -> NetResult {
        self.service.lock().rename_tun(id, name)
    }
    /// Removes only the interface still owning this non-persistent queue.
    pub fn destroy_tun(&self, shared: &Arc<TunShared>) {
        let mut service = self.service.lock();
        if let Some(interface) = self.control.tun_interface(shared) {
            service.remove_tun_interface(interface.id);
            for ingress in &self.ingress {
                let mut queue = ingress.lock();
                queue.packets.retain(|p| p.id != interface.id);
                queue.drops.remove(&interface.id);
            }
            drop(service);
            request_poll();
        }
    }
    /// Brings loopback, TUN or TAP up or down (`SIOCSIFFLAGS`).
    pub fn set_interface_up(&self, interface_id: InterfaceId, up: bool) -> NetResult {
        self.control.set_up(interface_id, up)?;
        request_poll();
        Ok(())
    }
    /// Sets the MTU of loopback, TUN or TAP (`SIOCSIFMTU`).
    pub fn set_interface_mtu(&self, interface_id: InterfaceId, mtu: usize) -> NetResult {
        if interface_id == InterfaceId::LOOPBACK {
            // Serialize concurrent ioctl and rtnetlink changes. Each engine
            // uses the same validation before touching any state. Publish
            // the new control-plane value after updating every worker.
            let _service = self.service.lock();
            for (index, shard) in self.shards.iter().enumerate() {
                shard.lock().stack.set_loopback_mtu(mtu)?;
                schedule(index);
            }
            return self.control.set_loopback_mtu(mtu);
        }
        self.control.set_tun_mtu(interface_id, mtu)?.set_mtu(mtu);
        Ok(())
    }
    /// Adds an IPv4 route through an interface (`SIOCADDRT`).
    pub fn add_route(
        &self,
        interface_id: InterfaceId,
        destination: Ipv4Addr,
        prefix_len: u8,
        gateway: Option<Ipv4Addr>,
    ) -> NetResult {
        let destination = route_destination(destination, prefix_len)?;
        let gateway = gateway.map(|gateway| Ipv4Address::from(gateway.octets()));
        self.service
            .lock()
            .add_route(interface_id, destination, gateway)?;
        request_poll();
        Ok(())
    }
    /// Removes an IPv4 route from an interface (`SIOCDELRT`).
    pub fn del_route(
        &self,
        interface_id: InterfaceId,
        destination: Ipv4Addr,
        prefix_len: u8,
        gateway: Option<Ipv4Addr>,
    ) -> NetResult {
        let destination = route_destination(destination, prefix_len)?;
        let gateway = gateway.map(|gateway| Ipv4Address::from(gateway.octets()));
        self.service
            .lock()
            .del_route(interface_id, destination, gateway)?;
        request_poll();
        Ok(())
    }
    /// Returns public snapshots of configured IPv4 default routes.
    pub fn default_routes(&self) -> Vec<RouteInfo> {
        self.control.default_routes()
    }
}
