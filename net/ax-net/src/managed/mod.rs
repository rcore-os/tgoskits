//! Host-owned point-to-point Ethernet links with default-deny IP forwarding.
//!
//! The protocol service owns address bindings, policy and flow state. VirtIO
//! senders only copy into a bounded per-link queue and wake that owner.

use alloc::{
    boxed::Box,
    collections::{BTreeMap, VecDeque},
    string::String,
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicU64, Ordering};

use ax_sync::Mutex;
use smoltcp::{
    iface::SocketSet,
    storage::PacketBuffer,
    time::{Duration, Instant},
    wire::{
        EthernetAddress, EthernetFrame, EthernetProtocol, IpAddress, IpCidr, IpProtocol,
        Ipv4Packet, Ipv6Packet, TcpSeqNumber,
    },
};

use crate::{
    config::InterfaceId,
    consts::STANDARD_MTU,
    device::{Device, NetDeviceError},
    router::{RouteDecision, Router},
    service::NetControl,
};

mod packet;
#[cfg(test)]
mod tests;
use packet::{FlowKey, Transport, arp_reply, ethernet, neighbor_reply, routed_packet, transport};

const QUEUE_DEPTH: usize = 32;
const LINK_POLL_BUDGET: usize = 16;
const MAX_FLOWS: usize = 512;
const FORWARD_RETRY: Duration = Duration::from_millis(50);
const FORWARD_TIMEOUT: Duration = Duration::from_secs(2);

/// Traffic classes in an explicit guest authorization.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagedTarget {
    Host,
    Guest,
    External,
}

/// A permission for one destination transport endpoint.
pub struct ManagedRule {
    pub target: ManagedTarget,
    pub destination: core::net::IpAddr,
    pub tcp: bool,
    pub port: u16,
}

/// Guest and host endpoints of one address family on a private link.
#[derive(Clone, Copy)]
pub struct StaticLink {
    pub guest: core::net::IpAddr,
    pub gateway: core::net::IpAddr,
    pub prefix_len: u8,
}

/// Immutable settings materialized by the caller for one exact guest device.
pub struct ManagedConfig {
    pub mac: [u8; 6],
    pub links: Vec<StaticLink>,
    pub allow: Vec<ManagedRule>,
}

/// A refused operation on a managed link.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagedError {
    Closed,
    Backpressure,
    Denied,
    InvalidFrame,
}

/// Copies frames into a guest RX queue and schedules its owner asynchronously.
pub type GuestIngress = dyn Fn(&[u8]) -> Result<(), ManagedError> + Send + Sync;

#[derive(Default)]
struct Counters {
    closed: AtomicU64,
    full: AtomicU64,
    denied: AtomicU64,
    invalid: AtomicU64,
}

struct Queues {
    active: bool,
    from_guest: VecDeque<Box<[u8]>>,
    from_host: VecDeque<Box<[u8]>>,
}

/// Capability for one registered link. Its interface identity is never reused.
pub struct ManagedInterface {
    pub(crate) id: InterfaceId,
    name: String,
    mac: EthernetAddress,
    config: ManagedConfig,
    ingress: Box<GuestIngress>,
    queues: Mutex<Queues>,
    counters: Counters,
}

impl ManagedInterface {
    pub(crate) fn new(
        id: InterfaceId,
        name: String,
        config: ManagedConfig,
        ingress: Box<GuestIngress>,
    ) -> Self {
        let [a, b, c, d] = id.get().to_be_bytes();
        Self {
            id,
            name,
            config,
            ingress,
            mac: EthernetAddress([0x02, 0x42, a, b, c, d]),
            queues: Mutex::new(Queues {
                active: true,
                from_guest: VecDeque::with_capacity(QUEUE_DEPTH),
                from_host: VecDeque::with_capacity(QUEUE_DEPTH),
            }),
            counters: Counters::default(),
        }
    }

    /// Enqueues a complete Ethernet frame from this guest without touching sockets.
    pub fn submit(&self, frame: &[u8]) -> Result<(), ManagedError> {
        let result = self.enqueue(frame);
        if let Err(error) = result {
            self.count(error);
        } else {
            crate::request_poll();
        }
        result
    }

    fn enqueue(&self, frame: &[u8]) -> Result<(), ManagedError> {
        let ethernet = EthernetFrame::new_checked(frame).map_err(|_| ManagedError::InvalidFrame)?;
        if ethernet.payload().len() > STANDARD_MTU {
            return Err(ManagedError::InvalidFrame);
        }
        if ethernet.src_addr().0 != self.config.mac {
            return Err(ManagedError::Denied);
        }
        let mut queues = self.queues.try_lock().ok_or(ManagedError::Backpressure)?;
        if !queues.active {
            return Err(ManagedError::Closed);
        }
        if queues.from_guest.len() >= QUEUE_DEPTH {
            return Err(ManagedError::Backpressure);
        }
        queues.from_guest.push_back(frame.into());
        Ok(())
    }

    fn count(&self, error: ManagedError) {
        let counter = match error {
            ManagedError::Closed => &self.counters.closed,
            ManagedError::Backpressure => &self.counters.full,
            ManagedError::Denied => &self.counters.denied,
            ManagedError::InvalidFrame => &self.counters.invalid,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    fn deliver(&self, bytes: &[u8]) -> Result<(), ManagedError> {
        if !self.queues.lock().active {
            return Err(ManagedError::Closed);
        }
        (self.ingress)(bytes)
    }

    fn deliver_ip(&self, bytes: &[u8], destination: IpAddress) -> Result<(), ManagedError> {
        let protocol = match destination {
            IpAddress::Ipv4(_) => EthernetProtocol::Ipv4,
            IpAddress::Ipv6(_) => EthernetProtocol::Ipv6,
        };
        self.deliver(&ethernet(
            self.mac,
            EthernetAddress(self.config.mac),
            protocol,
            bytes,
        ))
    }

    pub(crate) fn revoke(&self) {
        let mut queues = self.queues.lock();
        queues.active = false;
        queues.from_guest.clear();
        queues.from_host.clear();
    }

    pub(crate) fn report(&self) {
        info!(
            "{}: managed link closed (closed={}, full={}, denied={}, invalid={})",
            self.name,
            self.counters.closed.load(Ordering::Relaxed),
            self.counters.full.load(Ordering::Relaxed),
            self.counters.denied.load(Ordering::Relaxed),
            self.counters.invalid.load(Ordering::Relaxed)
        );
    }

    fn link(&self, source: IpAddress) -> Option<StaticLink> {
        self.config
            .links
            .iter()
            .copied()
            .find(|link| IpAddress::from(link.guest) == source)
    }
}

pub(crate) struct ManagedDevice(pub Arc<ManagedInterface>);

impl Device for ManagedDevice {
    fn name(&self) -> &str {
        &self.0.name
    }

    fn recv(
        &mut self,
        _: InterfaceId,
        _: &mut PacketBuffer<InterfaceId>,
        _: Instant,
        _: &mut dyn FnMut(&[u8]),
    ) -> usize {
        0
    }

    fn send(&mut self, _: IpAddress, packet: &[u8], _: Instant) -> usize {
        let mut queues = self.0.queues.lock();
        if !queues.active {
            self.0.count(ManagedError::Closed);
            return 0;
        }
        if queues.from_host.len() >= QUEUE_DEPTH {
            self.0.count(ManagedError::Backpressure);
            return 0;
        }
        queues.from_host.push_back(packet.into());
        crate::request_poll();
        packet.len()
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Peer {
    Host(InterfaceId),
    Guest(InterfaceId),
    External(InterfaceId),
}

#[derive(Clone, Copy)]
struct Flow {
    from: InterfaceId,
    to: Peer,
    expires: Instant,
    syn: Option<TcpSeqNumber>,
}

impl Flow {
    fn accepts_reply(self, packet: &Transport<'_>) -> bool {
        self.syn.is_none_or(|syn| packet.syn_ack == Some(syn + 1))
    }

    fn involves(self, id: InterfaceId) -> bool {
        self.from == id || self.to == Peer::Guest(id) || self.to == Peer::Host(id)
    }
}

struct PendingForward {
    route: RouteDecision,
    key: FlowKey,
    bytes: Vec<u8>,
    flow: Flow,
    retry: Instant,
    deadline: Instant,
}

/// All mutable routing and flow state lives under the host protocol owner.
#[derive(Default)]
pub(crate) struct Gateway {
    links: BTreeMap<InterfaceId, Arc<ManagedInterface>>,
    flows: BTreeMap<FlowKey, Flow>,
    pending: VecDeque<PendingForward>,
}

impl Gateway {
    pub(crate) fn validate(&self, config: &ManagedConfig, local: &[IpCidr]) -> bool {
        let claims = |address| {
            local.iter().any(|cidr| cidr.address() == address) || self.claims_address(address)
        };
        !config.links.is_empty()
            && config.links.len() <= 2
            && config.links.iter().all(|link| {
                let guest = IpAddress::from(link.guest);
                let gateway = IpAddress::from(link.gateway);
                let max_prefix = if link.guest.is_ipv4() { 32 } else { 128 };
                link.guest.is_ipv4() == link.gateway.is_ipv4()
                    && link.guest != link.gateway
                    && guest.is_unicast()
                    && gateway.is_unicast()
                    && (1..max_prefix).contains(&link.prefix_len)
                    && IpCidr::new(gateway, link.prefix_len).contains_addr(&guest)
                    && !claims(guest)
                    && !claims(gateway)
            })
            && (config.links.len() == 1
                || config.links[0].guest.is_ipv4() != config.links[1].guest.is_ipv4())
    }

    pub(crate) fn claims_address(&self, address: IpAddress) -> bool {
        self.is_gateway(address) || self.links.values().any(|port| port.link(address).is_some())
    }

    pub(crate) fn add(&mut self, port: Arc<ManagedInterface>) {
        self.links.insert(port.id, port);
    }

    pub(crate) fn remove(&mut self, id: InterfaceId) -> Option<Arc<ManagedInterface>> {
        let port = self.links.remove(&id)?;
        port.revoke();
        self.flows.retain(|_, flow| !flow.involves(id));
        self.pending.retain(|pending| !pending.flow.involves(id));
        Some(port)
    }

    pub(crate) fn next_poll_at(&self) -> Option<Instant> {
        self.pending.iter().map(|pending| pending.retry).min()
    }

    pub(crate) fn poll(
        &mut self,
        router: &mut Router,
        control: &NetControl,
        timestamp: Instant,
        sockets: &mut SocketSet<'_>,
    ) -> bool {
        self.flows.retain(|_, flow| flow.expires > timestamp);
        let mut more = false;
        for port in self.links.values().cloned().collect::<Vec<_>>() {
            for _ in 0..LINK_POLL_BUDGET {
                let frame = port.queues.lock().from_guest.pop_front();
                let Some(frame) = frame else { break };
                if let Err(error) =
                    self.handle_guest(&port, &frame, router, control, timestamp, sockets)
                {
                    port.count(error);
                }
            }
            for _ in 0..LINK_POLL_BUDGET {
                let packet = port.queues.lock().from_host.pop_front();
                let Some(packet) = packet else { break };
                if let Err(error) = self.reply(Peer::Host(port.id), &packet, timestamp) {
                    port.count(error);
                }
            }
            let queues = port.queues.lock();
            more |= !queues.from_guest.is_empty() || !queues.from_host.is_empty();
        }
        self.retry_pending(router, control, timestamp);
        more
    }

    fn handle_guest(
        &mut self,
        port: &ManagedInterface,
        frame: &[u8],
        router: &mut Router,
        control: &NetControl,
        timestamp: Instant,
        sockets: &mut SocketSet<'_>,
    ) -> Result<(), ManagedError> {
        if !port.queues.lock().active {
            return Err(ManagedError::Closed);
        }
        let frame = EthernetFrame::new_checked(frame).map_err(|_| ManagedError::InvalidFrame)?;
        let dst_mac = frame.dst_addr();
        if frame.ethertype() == EthernetProtocol::Arp
            && (dst_mac == port.mac || dst_mac.is_broadcast())
        {
            let link = port
                .config
                .links
                .iter()
                .find(|link| link.guest.is_ipv4())
                .ok_or(ManagedError::Denied)?;
            if let (core::net::IpAddr::V4(guest), core::net::IpAddr::V4(gateway)) =
                (link.guest, link.gateway)
            {
                return port.deliver(&arp_reply(
                    frame.payload(),
                    frame.src_addr(),
                    port.mac,
                    guest,
                    gateway,
                )?);
            }
        }
        if frame.ethertype() == EthernetProtocol::Ipv6 {
            let ip =
                Ipv6Packet::new_checked(frame.payload()).map_err(|_| ManagedError::InvalidFrame)?;
            if ip.next_header() == IpProtocol::Icmpv6
                && (dst_mac == port.mac || dst_mac.0[..2] == [0x33, 0x33])
            {
                let link = port
                    .config
                    .links
                    .iter()
                    .find(|link| link.guest.is_ipv6())
                    .ok_or(ManagedError::Denied)?;
                if let (core::net::IpAddr::V6(guest), core::net::IpAddr::V6(gateway)) =
                    (link.guest, link.gateway)
                {
                    return port.deliver(&neighbor_reply(
                        &ip,
                        frame.src_addr(),
                        port.mac,
                        guest,
                        gateway,
                    )?);
                }
            }
        }
        if dst_mac != port.mac
            || !matches!(
                frame.ethertype(),
                EthernetProtocol::Ipv4 | EthernetProtocol::Ipv6
            )
        {
            return Err(ManagedError::Denied);
        }
        let packet = transport(frame.payload())?;
        let key = packet.key;
        if matches!(key.source, IpAddress::Ipv4(_)) != (frame.ethertype() == EthernetProtocol::Ipv4)
        {
            return Err(ManagedError::InvalidFrame);
        }
        let link = port.link(key.source).ok_or(ManagedError::Denied)?;
        if self
            .flows
            .get(&key.reverse())
            .is_some_and(|flow| flow.to == Peer::Guest(port.id) && flow.accepts_reply(&packet))
        {
            return self.reply(Peer::Guest(port.id), packet.bytes, timestamp);
        }
        let target_port = self
            .links
            .values()
            .find(|candidate| candidate.link(key.destination).is_some())
            .cloned();
        let target = if key.destination == link.gateway.into() {
            ManagedTarget::Host
        } else if target_port.is_some() {
            ManagedTarget::Guest
        } else {
            ManagedTarget::External
        };
        if !port.config.allow.iter().any(|rule| {
            rule.target == target
                && key.destination == rule.destination.into()
                && rule.port == key.destination_port
                && rule.tcp == (key.protocol == IpProtocol::Tcp)
        }) {
            return Err(ManagedError::Denied);
        }
        let route = if target == ManagedTarget::External {
            if self.is_gateway(key.destination) || control.is_local_address(key.destination) {
                return Err(ManagedError::Denied);
            }
            Some(
                control
                    .select_managed_egress(key.destination)
                    .ok_or(ManagedError::Closed)?,
            )
        } else {
            None
        };
        let to = match (target_port.as_ref(), route.as_ref()) {
            (Some(peer), _) => Peer::Guest(peer.id),
            (_, Some(route)) => Peer::External(route.interface_id),
            _ => Peer::Host(port.id),
        };
        let prior = self
            .flows
            .get(&key)
            .filter(|flow| flow.from == port.id && flow.to == to);
        if prior.is_none() && key.protocol == IpProtocol::Tcp && packet.syn.is_none() {
            return Err(ManagedError::Denied);
        }
        if prior.is_none() && self.flows.len() >= MAX_FLOWS {
            return Err(ManagedError::Backpressure);
        }
        let flow = Flow {
            from: port.id,
            to,
            expires: timestamp + flow_lifetime(key),
            syn: packet.syn.or(prior.and_then(|flow| flow.syn)),
        };
        match (target_port, route) {
            (Some(peer), _) => peer.deliver_ip(&routed_packet(packet.bytes)?, key.destination)?,
            (_, Some(route)) => {
                let bytes = routed_packet(packet.bytes)?;
                match router.forward_managed(route.dev, route.next_hop, &bytes, timestamp) {
                    Ok(()) => {}
                    Err(NetDeviceError::Again) if self.pending.len() < QUEUE_DEPTH => {
                        self.pending.push_back(PendingForward {
                            route,
                            key,
                            bytes,
                            flow,
                            retry: timestamp + FORWARD_RETRY,
                            deadline: timestamp + FORWARD_TIMEOUT,
                        });
                        return Ok(());
                    }
                    Err(NetDeviceError::Again) => return Err(ManagedError::Backpressure),
                    Err(_) => return Err(ManagedError::Closed),
                }
            }
            _ => router
                .inject_managed(port.id, packet.bytes, sockets)
                .map_err(|_| ManagedError::Backpressure)?,
        }
        self.flows.insert(key, flow);
        Ok(())
    }

    fn retry_pending(&mut self, router: &mut Router, control: &NetControl, timestamp: Instant) {
        self.pending.retain_mut(|pending| {
            let Some(port) = self.links.get(&pending.flow.from) else {
                return false;
            };
            if pending.deadline <= timestamp || !port.queues.lock().active {
                port.count(ManagedError::Closed);
                return false;
            }
            if pending.retry > timestamp {
                return true;
            }
            if !control
                .select_managed_egress(pending.key.destination)
                .is_some_and(|route| {
                    route.interface_id == pending.route.interface_id
                        && route.next_hop == pending.route.next_hop
                })
                || (!self.flows.contains_key(&pending.key) && self.flows.len() >= MAX_FLOWS)
            {
                port.count(ManagedError::Denied);
                return false;
            }
            match router.forward_managed(
                pending.route.dev,
                pending.route.next_hop,
                &pending.bytes,
                timestamp,
            ) {
                Ok(()) => {
                    self.flows.insert(pending.key, pending.flow);
                    false
                }
                Err(NetDeviceError::Again) => {
                    pending.retry = timestamp + FORWARD_RETRY;
                    true
                }
                Err(_) => {
                    port.count(ManagedError::Closed);
                    false
                }
            }
        });
    }

    fn reply(
        &mut self,
        source: Peer,
        bytes: &[u8],
        timestamp: Instant,
    ) -> Result<(), ManagedError> {
        let packet = transport(bytes)?;
        let key = packet.key.reverse();
        let flow = self
            .flows
            .get_mut(&key)
            .filter(|flow| {
                flow.to == source && flow.expires > timestamp && flow.accepts_reply(&packet)
            })
            .ok_or(ManagedError::Denied)?;
        let target = self.links.get(&flow.from).ok_or(ManagedError::Closed)?;
        match source {
            Peer::Host(_) => target.deliver_ip(packet.bytes, key.source)?,
            Peer::Guest(_) | Peer::External(_) => {
                target.deliver_ip(&routed_packet(packet.bytes)?, key.source)?
            }
        }
        flow.syn = None;
        flow.expires = timestamp + flow_lifetime(key);
        Ok(())
    }

    fn is_gateway(&self, address: IpAddress) -> bool {
        self.links.values().any(|link| {
            link.config
                .links
                .iter()
                .any(|endpoint| address == endpoint.gateway.into())
        })
    }

    /// Returns whether a non-guest ingress packet belongs to the managed path.
    /// Both denied and accepted managed destinations are consumed before sockets.
    pub(crate) fn intercept(&mut self, id: InterfaceId, bytes: &[u8], timestamp: Instant) -> bool {
        if self.links.is_empty() {
            return false;
        }
        let destination: IpAddress = match bytes.first().map(|version| version >> 4) {
            Some(4) => match Ipv4Packet::new_checked(bytes) {
                Ok(ip) => ip.dst_addr().into(),
                Err(_) => return false,
            },
            Some(6) => match Ipv6Packet::new_checked(bytes) {
                Ok(ip) => ip.dst_addr().into(),
                Err(_) => return false,
            },
            _ => return false,
        };
        if let Some(port) = self
            .links
            .values()
            .find(|link| link.link(destination).is_some())
            .cloned()
        {
            if let Err(error) = self.reply(Peer::External(id), bytes, timestamp) {
                port.count(error);
            }
            return true;
        }
        self.is_gateway(destination)
    }
}

fn flow_lifetime(key: FlowKey) -> Duration {
    match key.protocol {
        IpProtocol::Tcp => Duration::from_secs(300),
        _ => Duration::from_secs(30),
    }
}
