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

mod ipv6;
mod loopback;
pub(super) mod worker;

pub(crate) use loopback::ReadyBatch;

type FrameHandler = dyn Fn(InterfaceId, &[u8]) + Send + Sync;

/// A subscription remains active until its last handle is dropped.
#[derive(Clone)]
pub struct FrameSubscription(Arc<FrameHandler>);

/// Owned by one router. Subscription changes arrive on its command queue.
#[derive(Default)]
pub(crate) struct Taps(Vec<Weak<FrameHandler>>);
impl Taps {
    pub(crate) fn deliver(&mut self, id: InterfaceId, packet: &[u8]) {
        self.0.retain(|entry| {
            let Some(listener) = entry.upgrade() else {
                return false;
            };
            listener(id, packet);
            true
        });
    }

    fn subscribe(&mut self, handler: Weak<FrameHandler>) {
        self.0.retain(|entry| entry.strong_count() != 0);
        self.0.push(handler);
    }
}

static WORKERS: OnceLock<Vec<ProtocolPollRuntime>> = OnceLock::new();
static SEQUENCE: AtomicU64 = AtomicU64::new(1);

pub(crate) struct Interest {
    pub poll: Arc<PollSet>,
    pub version: AtomicU64,
    pub closing: OnceLock<Box<ax_task::sync::WaitQueue>>,
}
impl Interest {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            poll: Arc::new(PollSet::new()),
            version: AtomicU64::new(0),
            closing: OnceLock::new(),
        })
    }
    pub fn publish(&self, events: IoEvents) {
        self.version.fetch_add(1, Ordering::Release);
        if let Some(waiters) = self.closing.get() {
            waiters.notify_all();
        }
        if !events.is_empty() {
            // SAFETY: drive collected the events in task context and released
            // the engine before publishing the sequence or invoking wakers.
            unsafe { self.poll.wake(events) };
        }
    }
}
enum Delivery {
    Normal,
    Broadcast,
    Fanout(Arc<ax_net::UdpFanout>),
    RawOnly,
}

struct Input {
    id: InterfaceId,
    packet: Vec<u8>,
    delivery: Delivery,
}

const INGRESS_LIMIT: usize = 512;
pub(crate) const POLL_BATCH: usize = 64;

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
    // A worker may need to release the engine to take a UDP bind bucket.
    // Later senders must not pass packets waiting for this routing step.
    routing_local: bool,
    tx_drops: BTreeMap<InterfaceId, u64>,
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
        if self.peer.is_some_and(|p| p != peer)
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
    // The boot slot table is immutable. Later TUN/TAP slots all belong
    // to worker zero, which serializes dynamic link registration.
    owners: Vec<usize>,
    ports: Vec<worker::Port>,
    mtu_writer: Mutex<()>,
    pub(crate) shards: Vec<Mutex<Engine>>,
    fragments: Mutex<Stack>,
    ephemeral: AtomicU16,
    hash: hashbrown::DefaultHashBuilder,
    ingress: Vec<Mutex<Ingress>>,
    udp: Vec<Mutex<BTreeMap<u16, Vec<UdpRoute>>>>,
    // Only a subscribed raw protocol needs a copy on the control shard.
    pub(crate) raw_listeners: [AtomicUsize; 256],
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
impl Drop for NetworkNamespace {
    fn drop(&mut self) {
        // Workers retain only Weak references. Wake idle owners to retire
        // their private device state even when there are no timers left.
        for index in 0..self.ports.len() {
            schedule(index);
        }
    }
}

pub(crate) fn physical_owner(order: usize) -> usize {
    order % (1 + WORKERS.get().map_or(0, Vec::len))
}

pub(super) fn prepare_workers(owner: usize) -> Vec<ax_task::thread::ThreadHandle> {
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
    worker::prepare(workers.len() + 1);
    let mut handles = Vec::with_capacity(workers.len());
    for (i, cpu) in cpus.into_iter().enumerate() {
        let mut set = ax_task::sched::CpuSet::empty(ax_percpu::cpu_num());
        assert!(set.insert(ax_task::sched::CpuId::new(cpu as u32)));
        let worker = &workers[i];
        let thread = ax_task::thread::ThreadBuilder::new(format!("net-flow-{cpu}"))
            .affinity(set)
            .spawn(move || {
                assert_eq!(ax_percpu::this_cpu_id(), cpu);
                worker::run(i + 1, worker);
            })
            .expect("pin network flow worker");
        handles.push(thread);
    }
    handles
}
pub(super) fn stop_workers() {
    if let Some(workers) = WORKERS.get() {
        for worker in workers {
            worker.stop();
        }
    }
}
pub(crate) fn schedule(shard: usize) {
    if shard == 0 {
        request_poll()
    } else {
        WORKERS.get().expect("network worker")[shard - 1].request();
    }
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
        routes.write().clear_ipv6(InterfaceId::LOOPBACK);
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
                    routing_local: false,
                    tx_drops: BTreeMap::new(),
                    interests: BTreeMap::new(),
                    connects: BTreeMap::new(),
                })
            })
            .collect();
        let ns = Arc::new(Self {
            control,
            owners: (0..service.router.slot_count())
                .map(|slot| physical_owner(slot.saturating_sub(1)))
                .collect(),
            ports: (0..count).map(worker::Port::new).collect(),
            mtu_writer: Mutex::new_initialized(()),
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
        });
        worker::register(&ns, service);
        ns
    }

    fn device_owner(&self, dev: usize) -> usize {
        self.owners.get(dev).copied().unwrap_or(0)
    }

    pub(super) fn configure<R: Send + 'static>(
        &self,
        id: InterfaceId,
        operation: impl FnOnce(&mut Service) -> NetResult<R> + Send + 'static,
    ) -> NetResult<R> {
        // At boot, public ids start at one and slots start at zero.
        // Dynamic links use the virtual link owner even after deletion.
        let index = self.device_owner((id.get() as usize).saturating_sub(1));
        self.ports[index].submit(operation)
    }

    fn collect_devices<T: Send + 'static>(&self, operation: fn(&Service) -> Vec<T>) -> Vec<T> {
        let mut entries = Vec::new();
        for (index, port) in self.ports.iter().enumerate() {
            if self.owners.contains(&index)
                && let Ok(batch) = port.submit(move |service| Ok(operation(service)))
            {
                entries.extend(batch);
            }
        }
        entries
    }

    /// Registers an ingress observer on each interface owner.
    ///
    /// Callbacks run on the receiving worker. They must not block or issue
    /// synchronous device commands. Dropping the last handle prevents new
    /// deliveries once any callbacks already in progress return.
    pub fn subscribe_frames(
        &self,
        callback: impl Fn(InterfaceId, &[u8]) + Send + Sync + 'static,
    ) -> NetResult<FrameSubscription> {
        let handle = FrameSubscription(Arc::new(callback));
        for (index, port) in self.ports.iter().enumerate() {
            if self.owners.contains(&index) {
                let handler = Arc::downgrade(&handle.0);
                port.submit(move |service| {
                    service.router.taps.subscribe(handler);
                    Ok(())
                })?;
            }
        }
        Ok(handle)
    }

    /// Submits one complete Ethernet frame on this namespace's device.
    pub fn send_frame(&self, id: InterfaceId, frame: &[u8]) -> NetResult<usize> {
        if frame.len() < 14 {
            return Err(NetError::InvalidInput);
        }
        let frame = frame.to_vec();
        self.configure(id, move |service| service.router.send_frame(id, &frame))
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
            if p.first().is_some_and(|v| v >> 4 == 4) {
                self.fragments.lock().record_ipv4_rejection(true);
            }
            return;
        };
        let broadcast = self.control.is_input_broadcast(id, dst);
        if !broadcast && !dst.is_multicast() && !self.control.owns(dst) {
            if dst.is_ipv4() {
                self.fragments.lock().record_ipv4_rejection(false);
            }
            return;
        }
        if fragment {
            let packet = self.fragments.lock().reassemble(p, id.get());
            schedule(0);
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
                    let mut owners: Vec<_> = (0..self.shards.len())
                        .filter(|&owner| {
                            routes
                                .iter()
                                .any(|r| r.shard == owner && r.rank(local, peer).is_some())
                        })
                        .collect();
                    drop(bucket);
                    if owners.is_empty() {
                        owners.push(0);
                    } else if owners[0] != 0 && self.raw_listeners[17].load(Ordering::Acquire) != 0
                    {
                        self.enqueue(0, id, Cow::Borrowed(p), Delivery::RawOnly);
                    }
                    let fanout = Arc::new(ax_net::UdpFanout::new(owners.len()));
                    for owner in owners {
                        self.enqueue(
                            owner,
                            id,
                            Cow::Borrowed(p),
                            Delivery::Fanout(fanout.clone()),
                        );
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
            drop(queue);
            match delivery {
                Delivery::Fanout(fanout) => fanout.skip(),
                Delivery::RawOnly => {}
                _ if p.first().is_some_and(|v| v >> 4 == 4) => {
                    self.fragments.lock().record_ipv4_discard();
                }
                _ => {}
            }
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
        // Claim the engine before removing packets from the input FIFO.
        // An inline sender can never overtake a batch between dequeue and input.
        let mut e = self.shards[index].lock();
        let mut queue = self.ingress[index].lock();
        let count = queue.packets.len().min(POLL_BATCH);
        let batch: Vec<_> = queue.packets.drain(..count).collect();
        let pending = !queue.packets.is_empty();
        drop(queue);
        e.stack.advance(now, POLL_BATCH);
        // Preserve order across interfaces and raw/broadcast delivery boundaries.
        for run in batch.chunk_by(|a, b| {
            a.id == b.id
                && matches!(
                    (&a.delivery, &b.delivery),
                    (Delivery::Normal, Delivery::Normal)
                )
        }) {
            let first = &run[0];
            let interface = first.id.get();
            match &first.delivery {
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
                Delivery::Fanout(fanout) => {
                    let _ = e.stack.ingress_fanout(interface, &first.packet, fanout);
                }
                Delivery::RawOnly => {
                    let _ = e.stack.ingress_raw(interface, &first.packet);
                }
            }
        }
        // Direct delivery can itself generate ACKs or resets. Charge each
        // emitted packet, including those replies, against the same budget.
        let mut local = Vec::new();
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
                let route = self
                    .control
                    .routes
                    .read()
                    .select_route_for_source(&dst, &src);
                if let Some(route) = route {
                    let port = &self.ports[self.device_owner(route.dev)];
                    if !port.transmit(route.dev, route.next_hop, packet) {
                        *e.tx_drops.entry(route.interface_id).or_default() += 1;
                    }
                } else if dst.is_ipv4() {
                    e.stack.record_ipv4_no_route();
                }
                continue;
            }
            e.count_local(packet.len());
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
        let mut wakes = ReadyBatch::default();
        wakes.collect(&mut e, usize::MAX);
        let routing = !local.is_empty();
        e.routing_local = routing;
        let next = e.stack.next_deadline();
        let more = pending || emitted == POLL_BATCH;
        drop(e);
        if more {
            schedule(index);
        }
        for packet in local {
            self.receive(InterfaceId::LOOPBACK, Cow::Owned(packet));
        }
        if routing {
            self.shards[index].lock().routing_local = false;
        }
        wakes.publish();
        next
    }
}

impl NetworkNamespace {
    /// Sum transport counters, sampling one engine at a time.
    pub fn snmp_stats(&self) -> ax_net::SnmpStats {
        let mut stats = self.fragments.lock().snmp_stats();
        for shard in &self.shards {
            stats += shard.lock().stack.snmp_stats();
        }
        stats
    }

    /// Returns ARP/neighbor entries collected from all devices.
    pub fn arp_entries(&self) -> Vec<ArpEntry> {
        self.collect_devices(Service::arp_entries)
    }
    /// Returns per-interface RX/TX byte and packet counters for `/proc/net/dev`.
    pub fn net_dev_stats(&self) -> Vec<NetDevStats> {
        let mut stats = self.collect_devices(Service::net_dev_stats);
        stats.sort_unstable_by_key(|dev| dev.interface_id);
        for shard in &self.shards {
            let engine = shard.lock();
            for dev in &mut stats {
                if let Some(&drops) = engine.tx_drops.get(&dev.interface_id) {
                    dev.tx_dropped = dev.tx_dropped.saturating_add(drops);
                }
                if dev.interface_id == InterfaceId::LOOPBACK {
                    dev.tx_bytes = dev.tx_bytes.saturating_add(engine.local_bytes);
                    dev.rx_bytes = dev.rx_bytes.saturating_add(engine.local_bytes);
                    dev.tx_packets = dev.tx_packets.saturating_add(engine.local_packets);
                    dev.rx_packets = dev.rx_packets.saturating_add(engine.local_packets);
                }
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
        self.configure(interface_id, move |service| {
            service.configure_static_ipv4(interface_id, ip, prefix_len)
        })
    }
    /// Removes a configured IPv4 address from an interface at runtime.
    pub fn remove_interface_ipv4(
        &self,
        interface_id: InterfaceId,
        ip: Ipv4Addr,
        prefix_len: u8,
    ) -> NetResult {
        self.configure(interface_id, move |service| {
            service.remove_static_ipv4(interface_id, ip, prefix_len)
        })
    }
    /// Creates a TUN or TAP interface driven by a `/dev/net/tun` file.
    pub fn create_tun(&self, name: &str, kind: InterfaceKind) -> NetResult<Arc<TunShared>> {
        let name = name.to_owned();
        self.ports[0].submit(move |service| service.create_tun(&name, kind))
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
        let name = name.to_owned();
        self.ports[0].submit(move |service| service.rename_tun(id, &name))
    }
    /// Removes only the interface still owning this non-persistent queue.
    pub fn destroy_tun(&self, shared: &Arc<TunShared>) {
        let shared = shared.clone();
        let control = self.control.clone();
        let removed = self.ports[0].submit(move |service| {
            let interface = control
                .tun_interface(&shared)
                .ok_or(NetError::NoSuchDevice)?;
            service.remove_tun_interface(interface.id);
            Ok(interface.id)
        });
        if let Ok(id) = removed {
            for ingress in &self.ingress {
                let mut queue = ingress.lock();
                queue.packets.retain(|p| p.id != id);
                queue.drops.remove(&id);
            }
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
            let _writer = self.mtu_writer.lock();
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
        self.configure(interface_id, move |service| {
            service.add_route(interface_id, destination, gateway)
        })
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
        self.configure(interface_id, move |service| {
            service.del_route(interface_id, destination, gateway)
        })
    }
    /// Returns the routing table in lookup order with destinations in network form.
    pub fn routes(&self) -> Vec<RouteInfo> {
        self.control
            .routes
            .read()
            .routes()
            .copied()
            .map(|mut route| {
                route.filter = match route.filter {
                    IpCidr::Ipv4(cidr) => cidr.network().into(),
                    IpCidr::Ipv6(ip, bits) => {
                        IpCidr::Ipv6(ipv6::subnet(ip, bits).expect("validated prefix"), bits)
                    }
                };
                route
            })
            .collect()
    }

    /// Resolves one destination using the same table and device binding as sockets.
    pub fn lookup_route(
        &self,
        destination: IpAddr,
        output: Option<InterfaceId>,
    ) -> NetResult<RouteInfo> {
        if let Some(id) = output
            && self.interface_by_id(id).is_none()
        {
            return Err(NetError::NoSuchDevice);
        }
        let filter = match destination {
            IpAddr::V4(ip) => Ipv4Cidr::new(ip, 32).into(),
            IpAddr::V6(ip) => IpCidr::Ipv6(ip, 128),
        };
        if self.control.owns(destination) && output.is_none_or(|id| id == InterfaceId::LOOPBACK) {
            return Ok(RouteInfo {
                filter,
                via: None,
                interface_id: InterfaceId::LOOPBACK,
                source: match destination {
                    IpAddr::V4(ip) if ip.is_loopback() => Ipv4Addr::LOCALHOST.into(),
                    _ => destination,
                },
                metric: 0,
            });
        }
        let route = self
            .control
            .select_route_with_binding(&destination, DeviceBinding { bound_if: output })
            .map_err(|err| match err {
                NetError::NoSuchDeviceOrAddress => NetError::NetworkUnreachable,
                other => other,
            })?;
        Ok(RouteInfo {
            filter,
            via: (route.next_hop != destination).then_some(route.next_hop),
            interface_id: route.interface_id,
            source: route.source,
            metric: route.metric,
        })
    }
}
