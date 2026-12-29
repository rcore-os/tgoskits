//! Namespace ownership and per-CPU transport processing.
//!
//! Socket operation order is serialized by its shard. Device work and user
//! copies run outside that lock. A local port always maps to the same shard,
//! including its listener, accepted connections and TIME_WAIT entries.
use alloc::{
    collections::{BTreeMap, VecDeque},
    sync::Weak,
};
use core::sync::atomic::{AtomicU16, AtomicU64, AtomicUsize};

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

pub(crate) struct Engine {
    pub stack: Stack,
    pub interests: BTreeMap<SocketId, Weak<Interest>>,
    ingress: VecDeque<Input>,
}

/// A network namespace is kept alive by each of its open sockets.
pub struct NetworkNamespace {
    pub(crate) control: Arc<NetControl>,
    pub(crate) service: Mutex<Service>,
    pub(crate) shards: Vec<Mutex<Engine>>,
    fragments: Mutex<Stack>,
    ephemeral: AtomicU16,
    // Only a subscribed raw protocol needs a copy on the control shard.
    pub(crate) raw_listeners: [AtomicUsize; 256],
    taps: Taps,
}

fn stack(random: &mut ChaCha20Rng) -> Stack {
    let mut s = Stack::new(Config {
        seed: random.next_u64(),
        ..Default::default()
    });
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
        more |= ns.service.lock().poll(|id, bytes| ns.receive(id, bytes));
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
                    interests: BTreeMap::new(),
                    ingress: VecDeque::new(),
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
    pub(crate) fn owner(&self, port: u16) -> usize {
        usize::from(port) % self.shards.len()
    }
    fn receive(&self, id: InterfaceId, p: &[u8]) {
        let Some((_, dst, offset, proto, fragment)) = endpoints(p) else {
            return;
        };
        let broadcast = self.control.is_input_broadcast(id, dst);
        if !broadcast && !dst.is_multicast() && !self.control.owns(dst) {
            return;
        }
        if fragment {
            let packet = self.fragments.lock().reassemble(p, id.get());
            if let Ok(Some(packet)) = packet {
                self.receive(id, &packet);
            }
            return;
        }
        let port = match proto {
            6 | 17 => {
                let Some(bytes) = p.get(offset + 2..offset + 4) else {
                    return;
                };
                u16::from_be_bytes([bytes[0], bytes[1]])
            }
            // An ICMP error belongs to the sender of the quoted datagram.
            1 | 58 => ax_net::quoted_udp_port(p).unwrap_or_default(),
            _ => 0,
        };
        let owner = self.owner(port);
        if owner != 0 && self.raw_listeners[usize::from(proto)].load(Ordering::Acquire) != 0 {
            self.enqueue(0, id, p, Delivery::RawOnly);
        }
        self.enqueue(
            owner,
            id,
            p,
            if broadcast {
                Delivery::Broadcast
            } else {
                Delivery::Normal
            },
        );
    }

    fn enqueue(&self, owner: usize, id: InterfaceId, p: &[u8], delivery: Delivery) {
        let mut engine = self.shards[owner].lock();
        if engine.ingress.len() < 512 {
            engine.ingress.push_back(Input {
                id,
                packet: p.to_vec(),
                delivery,
            });
            drop(engine);
            schedule(owner);
        }
    }
    fn drive(&self, index: usize) -> Option<u64> {
        let now = service::now();
        let mut e = self.shards[index].lock();
        e.stack.advance(now, 64);
        for _ in 0..64 {
            let Some(Input {
                id,
                packet,
                delivery,
            }) = e.ingress.pop_front()
            else {
                break;
            };
            let _ = match delivery {
                Delivery::Normal => e.stack.ingress_on(id.get(), &packet),
                Delivery::Broadcast => e.stack.ingress_broadcast(id.get(), &packet),
                Delivery::RawOnly => e.stack.ingress_raw(id.get(), &packet),
            };
        }
        let mut packets = Vec::new();
        while packets.len() < 64 {
            let Some(packet) = e.stack.pop_packet() else {
                break;
            };
            packets.push(packet);
        }
        let mut wakes = Vec::new();
        while let Some(id) = e.stack.pop_event() {
            if let Some(w) = e.interests.get(&id).and_then(Weak::upgrade) {
                wakes.push((w, crate::inet::events(e.stack.readiness(id))));
            }
        }
        let next = e.stack.next_deadline();
        let more = !e.ingress.is_empty() || packets.len() == 64;
        drop(e);
        if more {
            schedule(index);
        }
        if !packets.is_empty() {
            let mut svc = self.service.lock();
            for p in packets {
                let Some((src, dst, ..)) = endpoints(&p) else {
                    continue;
                };
                if self.control.owns(dst) {
                    svc.router.account_local(p.len());
                    self.receive(InterfaceId::LOOPBACK, &p);
                } else if let Some(route) = self
                    .control
                    .routes
                    .read()
                    .select_route_for_source(&dst, &src)
                {
                    svc.router.enqueue_on_device(route.dev, route.next_hop, p);
                }
            }
            svc.router.flush(now);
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
    /// Returns ARP/neighbor entries collected from all devices.
    pub fn arp_entries(&self) -> Vec<ArpEntry> {
        self.service.lock().arp_entries()
    }
    /// Returns per-interface RX/TX byte and packet counters for `/proc/net/dev`.
    pub fn net_dev_stats(&self) -> Vec<NetDevStats> {
        self.service.lock().net_dev_stats()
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
            drop(service);
            request_poll();
        }
    }
    /// Brings a TUN or TAP interface up or down (`SIOCSIFFLAGS`).
    pub fn set_interface_up(&self, interface_id: InterfaceId, up: bool) -> NetResult {
        self.control.set_up(interface_id, up)?;
        request_poll();
        Ok(())
    }
    /// Sets the MTU of a TUN or TAP interface (`SIOCSIFMTU`).
    pub fn set_interface_mtu(&self, interface_id: InterfaceId, mtu: usize) -> NetResult {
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
