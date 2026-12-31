//! Network namespace control plane and device polling.
use alloc::{boxed::Box, format, string::String, sync::Arc, vec::Vec};
use core::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    time::Duration,
};

use ax_net::{addr::mask_from_prefix, route::Ipv6AddressState};
use ax_sync::RawSpinRwLock;
use ax_time::{monotonic_time_nanos, wall_time_nanos};
use edge_dhcp::MessageType as DhcpMessageType;

use crate::{
    EthernetAddress, Ipv4Cidr, Ipv4SendPacketInfo, NetError, NetResult,
    config::{
        DeviceBinding, DnsServerEntry, DnsSource, InterfaceFlags, InterfaceId, InterfaceInfo,
        InterfaceKind, Ipv4InterfaceConfig,
    },
    consts::STANDARD_MTU,
    device::{ArpEntry, Device, TunShared, create_tap, create_tun, tap_mac},
    dhcp_server::{
        DHCP_CLIENT_PORT, DHCP_SERVER_PORT, DhcpServer, build_dhcp_packet, parse_dhcp_packet,
    },
    router::{NetDevStats, RouteDecision, Router, Rule, SharedRouteTable},
};

/// `IFNAMSIZ`, including the terminating NUL.
const IFNAMSIZ: usize = 16;
/// Indices `__dev_alloc_name` scans for a `%d` template (`8 * PAGE_SIZE`).
const MAX_NAME_INDEX: usize = 8 * 4096;
/// `ETH_MIN_MTU`, the smallest MTU `dev_validate_mtu` accepts for TUN and TAP.
const MIN_MTU: usize = 68;

pub(crate) fn now() -> u64 {
    monotonic_time_nanos() / 1_000_000
}

struct ControlState {
    interfaces: Vec<NetInterface>,
    dns: Vec<DnsServerEntry>,
}

pub struct NetControl {
    state: RawSpinRwLock<ControlState>,
    pub(crate) routes: SharedRouteTable,
    dhcp_bootstrap: DhcpBootstrap,
    /// Interface indices are not reused while the system runs.
    next_interface_id: AtomicU32,
}

struct DhcpBootstrap {
    configured: AtomicBool,
    waiters: ax_task::sync::WaitQueue,
}

impl DhcpBootstrap {
    const fn new() -> Self {
        Self {
            configured: AtomicBool::new(false),
            waiters: ax_task::sync::WaitQueue::new(),
        }
    }

    // A one-shot boot barrier. A disconnected NIC on another worker
    // cannot withdraw a lease already published by a working NIC.
    fn publish(&self) {
        if !self.configured.swap(true, Ordering::AcqRel) {
            self.waiters.notify_all();
        }
    }

    fn wait_timeout(&self, timeout: Duration) -> bool {
        self.waiters
            .wait_timeout_until(timeout, || self.configured.load(Ordering::Acquire))
    }
}

impl NetControl {
    pub(crate) fn new(
        interfaces: Vec<NetInterface>,
        routes: SharedRouteTable,
        dns: Vec<DnsServerEntry>,
    ) -> Self {
        let next_interface_id = interfaces
            .iter()
            .map(|interface| interface.id.get())
            .max()
            .unwrap_or(InterfaceId::LOOPBACK.get())
            + 1;
        Self {
            state: RawSpinRwLock::new_initialized(ControlState { interfaces, dns }),
            routes,
            dhcp_bootstrap: DhcpBootstrap::new(),
            next_interface_id: AtomicU32::new(next_interface_id),
        }
    }

    pub(crate) fn wait_for_dhcp_configuration(&self, timeout: Duration) -> bool {
        !self.dhcp_bootstrap.wait_timeout(timeout)
    }

    pub fn dns_servers(&self) -> Vec<IpAddr> {
        let mut entries = self.state.read().dns.clone();
        // Preserve administrator order within a source and route priority.
        entries.sort_by_key(|entry| {
            let source = match entry.source {
                DnsSource::Dhcp => 0,
                DnsSource::Static => 1,
                DnsSource::Fallback => 2,
            };
            (source, entry.metric, entry.interface_id.get())
        });
        let mut servers = Vec::new();
        for entry in entries {
            if !servers.contains(&entry.server) {
                servers.push(entry.server);
            }
        }
        servers
    }

    pub fn interfaces(&self) -> Vec<InterfaceInfo> {
        let state = self.state.read();
        state.interfaces.iter().map(NetInterface::to_info).collect()
    }

    pub fn interface_by_name(&self, name: &str) -> Option<InterfaceInfo> {
        let state = self.state.read();
        state
            .interfaces
            .iter()
            .find(|interface| interface.name == name)
            .map(NetInterface::to_info)
    }

    pub fn interface_by_id(&self, id: InterfaceId) -> Option<InterfaceInfo> {
        let state = self.state.read();
        state
            .interfaces
            .iter()
            .find(|interface| interface.id == id)
            .map(NetInterface::to_info)
    }

    pub fn ipv4_config(&self, name: &str) -> Option<Ipv4InterfaceConfig> {
        let state = self.state.read();
        state
            .interfaces
            .iter()
            .find(|interface| interface.name == name)
            .and_then(|interface| interface.ipv4.map(|address| (interface, address)))
            .map(|(interface, address)| Ipv4InterfaceConfig {
                address,
                gateway: interface.gateway,
            })
    }

    pub fn owns(&self, ip: IpAddr) -> bool {
        let state = self.state.read();
        state.interfaces.iter().any(|i| {
            if !i.flags.contains(InterfaceFlags::UP) {
                return false;
            }
            match ip {
                IpAddr::V4(a) => i.ipv4.is_some_and(|c| {
                    c.address() == a || (i.kind == InterfaceKind::Loopback && c.contains_addr(&a))
                }),
                IpAddr::V6(a) => self.routes.read().owns_ipv6_on(i.id, a),
            }
        })
    }
    pub(crate) fn is_input_broadcast(&self, id: InterfaceId, dst: IpAddr) -> bool {
        let IpAddr::V4(address) = dst else {
            return false;
        };
        if address.is_broadcast() {
            return true;
        }
        self.state
            .read()
            .interfaces
            .iter()
            .find(|i| i.id == id && i.flags.contains(InterfaceFlags::UP))
            .and_then(|i| i.ipv4)
            .is_some_and(|cidr| cidr.broadcast() == Some(address))
    }
    pub(crate) fn set_up(&self, id: InterfaceId, up: bool) -> NetResult {
        if id == InterfaceId::LOOPBACK {
            let mut state = self.state.write();
            let lo = state
                .interfaces
                .iter_mut()
                .find(|i| i.id == id)
                .ok_or(NetError::NoSuchDevice)?;
            let was_up = lo.flags.contains(InterfaceFlags::UP);
            lo.flags
                .set(InterfaceFlags::UP | InterfaceFlags::RUNNING, up);
            if up && !was_up {
                if lo.mtu >= MIN_MTU && lo.ipv4.is_none() {
                    lo.ipv4 = Some(Ipv4Cidr::new(Ipv4Addr::LOCALHOST, 8));
                }
                if lo.mtu >= 1280 {
                    let mut routes = self.routes.write();
                    if !routes.owns_ipv6_on(id, Ipv6Addr::LOCALHOST) {
                        routes.add_rule(Rule::ipv6_address(0, id, 0, Ipv6Addr::LOCALHOST, 128));
                    }
                }
            }
        } else {
            self.set_tun_up(id, up)?.set_up(up);
        }
        Ok(())
    }

    pub fn select_route_with_binding(
        &self,
        dst_addr: &IpAddr,
        binding: DeviceBinding,
    ) -> NetResult<RouteDecision> {
        let state = self.state.read();
        if dst_addr.is_loopback() {
            if dst_addr.is_ipv4()
                && !state
                    .interfaces
                    .iter()
                    .any(|i| i.id == InterfaceId::LOOPBACK && i.ipv4.is_some())
            {
                return Err(NetError::NetworkUnreachable);
            }
            if dst_addr.is_ipv6()
                && !self
                    .routes
                    .read()
                    .owns_ipv6_on(InterfaceId::LOOPBACK, Ipv6Addr::LOCALHOST)
            {
                return Err(NetError::AddrNotAvailable);
            }
        }
        let routes = self.routes.read();
        let route = routes
            .select_route_if(dst_addr, |interface_id| {
                if binding
                    .bound_if
                    .is_some_and(|bound_if| bound_if != interface_id)
                {
                    return false;
                }
                state
                    .interfaces
                    .iter()
                    .find(|interface| interface.id == interface_id)
                    .is_some_and(|interface| interface.flags.contains(InterfaceFlags::UP))
            })
            .ok_or(NetError::NoSuchDeviceOrAddress)?;
        if let Some(interface) = state
            .interfaces
            .iter()
            .find(|interface| interface.id == route.interface_id)
        {
            debug_assert!(interface.flags.contains(InterfaceFlags::UP));
        }
        Ok(route)
    }

    /// Validates one IPv4 datagram override without modifying socket defaults.
    /// Linux validates an explicit source before looking up the output ifindex;
    /// a source can belong to a different local interface than the chosen output.
    pub(crate) fn ipv4_datagram_source(
        &self,
        destination: Ipv4Addr,
        binding: DeviceBinding,
        packet_info: Ipv4SendPacketInfo,
        broadcast: bool,
    ) -> NetResult<(Ipv4Addr, InterfaceId)> {
        let state = self.state.read();
        if destination.is_loopback()
            && !state
                .interfaces
                .iter()
                .any(|i| i.id == InterfaceId::LOOPBACK && i.ipv4.is_some())
        {
            return Err(NetError::NetworkUnreachable);
        }
        let source = packet_info.source.filter(|source| !source.is_unspecified());
        if let Some(source) = source {
            if source.is_multicast() || source.is_broadcast() {
                return Err(NetError::InvalidInput);
            }
            let local = state.interfaces.iter().any(|interface| {
                interface.ipv4.is_some_and(|address| {
                    address.address() == source
                        || (interface.kind == InterfaceKind::Loopback
                            && address.contains_addr(&source))
                })
            });
            if !local {
                return Err(NetError::NetworkUnreachable);
            }
        }
        let output = packet_info.interface.or(binding.bound_if);
        let requested = output
            .map(|id| {
                state
                    .interfaces
                    .iter()
                    .find(|interface| interface.id == id)
                    .ok_or(NetError::NoSuchDevice)
            })
            .transpose()?;
        if requested.is_some_and(|interface| !interface.flags.contains(InterfaceFlags::UP)) {
            return Err(NetError::NetworkUnreachable);
        }
        let routes = self.routes.read();
        let route = routes.select_route_if(&destination.into(), |id| {
            output.is_none_or(|output| output == id)
                && state.interfaces.iter().any(|interface| {
                    interface.id == id && interface.flags.contains(InterfaceFlags::UP)
                })
        });
        let on_link = route
            .as_ref()
            .is_none_or(|route| route.next_hop == IpAddr::V4(destination));
        let (source, output) = if let Some(route) = route
            && let IpAddr::V4(preferred) = route.source
        {
            (source.unwrap_or(preferred), route.interface_id)
        } else if let Some(interface) = requested {
            // An explicit output permits Linux's on-link route fallback.
            let preferred = interface.ipv4.map(|address| address.address());
            (
                source.or(preferred).unwrap_or(Ipv4Addr::UNSPECIFIED),
                interface.id,
            )
        } else {
            return Err(NetError::NetworkUnreachable);
        };
        // Like Linux's default route_localnet=0, local-prefix sources must not
        // escape through a non-loopback output. This check follows oif lookup.
        if source.is_loopback()
            && !state.interfaces.iter().any(|interface| {
                interface.id == output && interface.kind == InterfaceKind::Loopback
            })
        {
            return Err(NetError::InvalidInput);
        }
        let egress = state
            .interfaces
            .iter()
            .find(|interface| interface.id == output);
        if !broadcast && Self::ipv4_is_broadcast(destination, on_link, egress) {
            return Err(NetError::PermissionDenied);
        }
        Ok((source, output))
    }

    /// Classifies broadcast destinations on the selected egress interface.
    pub fn is_broadcast_destination(&self, destination: &IpAddr, route: &RouteDecision) -> bool {
        let IpAddr::V4(address) = destination else {
            return false;
        };
        let state = self.state.read();
        let egress = state
            .interfaces
            .iter()
            .find(|interface| interface.id == route.interface_id);
        Self::ipv4_is_broadcast(*address, route.next_hop == *destination, egress)
    }

    fn ipv4_is_broadcast(address: Ipv4Addr, on_link: bool, egress: Option<&NetInterface>) -> bool {
        address.is_broadcast()
            || (on_link
                && egress
                    .and_then(|interface| interface.ipv4)
                    .is_some_and(|ipv4| ipv4.broadcast() == Some(address)))
    }

    fn commit_interface_update(
        &self,
        update: &NetworkStateUpdate,
        routes: Vec<crate::router::Rule>,
    ) {
        let mut state = self.state.write();
        if let Some(interface) = state
            .interfaces
            .iter_mut()
            .find(|interface| interface.id == update.interface_id)
        {
            interface.ipv4 = update.ipv4;
            interface.gateway = update.gateway;
        }
        state.dns.retain(|entry| {
            entry.interface_id != update.interface_id || entry.source != update.dns_source
        });
        state.dns.extend(
            update
                .dns_servers
                .iter()
                .copied()
                .map(|server| DnsServerEntry {
                    server: IpAddr::V4(server),
                    interface_id: update.interface_id,
                    metric: update.metric,
                    source: update.dns_source,
                }),
        );
        self.routes
            .write()
            .replace_ipv4_rules_for_interface(update.interface_id, routes);
    }

    fn add_interface(&self, interface: NetInterface) {
        self.state.write().interfaces.push(interface);
    }

    /// Removes an interface together with its routes and DNS servers.
    fn remove_interface(&self, interface_id: InterfaceId) {
        self.routes
            .write()
            .remove_ipv4_rules_for_interface(interface_id);
        let mut state = self.state.write();
        state
            .interfaces
            .retain(|interface| interface.id != interface_id);
        state.dns.retain(|entry| entry.interface_id != interface_id);
    }

    fn allocate_interface_id(&self) -> InterfaceId {
        InterfaceId::new(self.next_interface_id.fetch_add(1, Ordering::Relaxed))
    }

    fn contains_interface_name(&self, name: &str) -> bool {
        self.state
            .read()
            .interfaces
            .iter()
            .any(|interface| interface.name == name)
    }

    /// `dev_valid_name` and `dev_alloc_name` for a TUN or TAP interface.
    fn allocate_tun_name(&self, requested: &str, kind: InterfaceKind) -> NetResult<String> {
        let template = match (requested, kind) {
            ("", InterfaceKind::Tap) => "tap%d",
            ("", _) => "tun%d",
            (name, _) => name,
        };
        if !valid_interface_name(template) {
            return Err(NetError::InvalidInput);
        }
        let Some((prefix, suffix)) = template.split_once('%') else {
            return if self.contains_interface_name(template) {
                Err(NetError::AlreadyExists)
            } else {
                Ok(template.into())
            };
        };
        let suffix = suffix
            .strip_prefix('d')
            .filter(|rest| !rest.contains('%'))
            .ok_or(NetError::InvalidInput)?;
        (0..MAX_NAME_INDEX)
            .map(|index| format!("{prefix}{index}{suffix}"))
            .take_while(|name| name.len() < IFNAMSIZ)
            .find(|name| !self.contains_interface_name(name))
            .ok_or(NetError::StorageFull)
    }

    pub(crate) fn tun_by_id(&self, id: InterfaceId) -> Option<Arc<TunShared>> {
        self.state
            .read()
            .interfaces
            .iter()
            .find(|interface| interface.id == id)?
            .tun
            .clone()
    }

    pub(crate) fn tun_interface(&self, shared: &Arc<TunShared>) -> Option<InterfaceInfo> {
        self.state
            .read()
            .interfaces
            .iter()
            .find(|interface| {
                interface
                    .tun
                    .as_ref()
                    .is_some_and(|tun| Arc::ptr_eq(tun, shared))
            })
            .map(NetInterface::to_info)
    }

    /// Records `IFF_UP` for a TUN or TAP interface and returns its queue.
    pub(crate) fn set_tun_up(
        &self,
        interface_id: InterfaceId,
        up: bool,
    ) -> NetResult<Arc<TunShared>> {
        self.update_tun(interface_id, |interface| {
            interface
                .flags
                .set(InterfaceFlags::UP | InterfaceFlags::RUNNING, up);
        })
    }

    pub(crate) fn set_loopback_mtu(&self, mtu: usize) -> NetResult {
        let mut state = self.state.write();
        let lo = state
            .interfaces
            .iter_mut()
            .find(|i| i.id == InterfaceId::LOOPBACK)
            .ok_or(NetError::NoSuchDevice)?;
        lo.mtu = mtu;
        // NETDEV_CHANGEMTU removes addresses below the protocol minimum.
        // Raising MTU alone does not replay the loopback NETDEV_UP event.
        if mtu < MIN_MTU {
            lo.ipv4 = None;
        }
        if mtu < 1280 {
            self.routes.write().clear_ipv6(InterfaceId::LOOPBACK);
        }
        Ok(())
    }

    /// Records the MTU of a TUN or TAP interface and returns its queue. The
    /// shared protocol buffers hold at most a standard frame, so larger values
    /// are refused.
    pub(crate) fn set_tun_mtu(
        &self,
        interface_id: InterfaceId,
        mtu: usize,
    ) -> NetResult<Arc<TunShared>> {
        if !(MIN_MTU..=STANDARD_MTU).contains(&mtu) {
            return Err(NetError::InvalidInput);
        }
        let shared = self.update_tun(interface_id, |interface| {
            interface.mtu = mtu;
            if mtu < 1280 {
                self.routes.write().clear_ipv6(interface_id);
            }
        })?;
        if mtu < 1280 {
            // Wake the virtual link owner to retire even dormant DAD timers.
            crate::request_poll();
        }
        Ok(shared)
    }

    fn update_tun(
        &self,
        interface_id: InterfaceId,
        update: impl FnOnce(&mut NetInterface),
    ) -> NetResult<Arc<TunShared>> {
        let mut state = self.state.write();
        let interface = state
            .interfaces
            .iter_mut()
            .find(|interface| interface.id == interface_id)
            .ok_or(NetError::NoSuchDevice)?;
        let shared = interface
            .tun
            .clone()
            .ok_or(NetError::OperationNotSupported)?;
        update(interface);
        Ok(shared)
    }
}

/// `dev_valid_name`.
fn valid_interface_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() < IFNAMSIZ
        && name != "."
        && name != ".."
        && !name.bytes().any(|byte| {
            matches!(
                byte,
                b'/' | b':' | b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r'
            )
        })
}

pub struct Service {
    pub(crate) router: Router,
    control: Arc<NetControl>,
    dad: Vec<DadProbe>,
    dhcp: Vec<DhcpState>,
    dhcp_servers: Vec<DhcpServer>,
    dhcp_events: Vec<DhcpEvent>,
    dhcp_server_replies: Vec<(usize, Vec<u8>)>,
}

// Only the device owner drives timers. A missing deadline means the
// interface is down; NETDEV_UP wakes its owner to start the probe.
struct DadProbe {
    id: InterfaceId,
    ip: Ipv6Addr,
    deadline: Option<u64>,
    sent: bool,
}

#[derive(Clone)]
pub(crate) struct NetInterface {
    pub tun: Option<Arc<TunShared>>,
    pub id: InterfaceId,
    pub name: String,
    pub kind: InterfaceKind,
    pub mac: Option<EthernetAddress>,
    pub ipv4: Option<Ipv4Cidr>,
    pub gateway: Option<Ipv4Addr>,
    pub mtu: usize,
    pub metric: u32,
    pub flags: InterfaceFlags,
}

impl NetInterface {
    fn to_info(&self) -> InterfaceInfo {
        InterfaceInfo {
            id: self.id,
            name: self.name.clone(),
            kind: self.kind,
            mac: self.mac,
            ipv4: self.ipv4.map(|address| Ipv4InterfaceConfig {
                address,
                gateway: self.gateway,
            }),
            mtu: self.mtu,
            flags: self.flags,
            metric: self.metric,
        }
    }
}

struct NetworkStateUpdate {
    interface_id: InterfaceId,
    dev: usize,
    metric: u32,

    ipv4: Option<Ipv4Cidr>,
    gateway: Option<Ipv4Addr>,
    dns_source: DnsSource,
    dns_servers: Vec<Ipv4Addr>,
}

struct DhcpState {
    interface_id: InterfaceId,
    dev: usize,
    ifname: String,
    mac: EthernetAddress,
    metric: u32,
    transaction_id: u32,
    phase: DhcpPhase,
    retry_at: u64,
    retry: usize,
    offered_address: Option<Ipv4Addr>,
    server_identifier: Option<Ipv4Addr>,
    address: Option<Ipv4Cidr>,
    dns_servers: Vec<Ipv4Addr>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DhcpPhase {
    Discovering,
    Requesting,
    Bound,
}

const DHCP_MAX_RETRY_SHIFT: usize = 4;

impl DhcpState {
    fn new(
        interface_id: InterfaceId,
        dev: usize,
        ifname: String,
        mac: EthernetAddress,
        metric: u32,
    ) -> Self {
        Self {
            interface_id,
            dev,
            ifname,
            mac,
            metric,
            transaction_id: dhcp_transaction_id(mac),
            phase: DhcpPhase::Discovering,
            retry_at: 0,
            retry: 0,
            offered_address: None,
            server_identifier: None,
            address: None,
            dns_servers: Vec::new(),
        }
    }

    fn process_packet(
        &mut self,
        interface_id: InterfaceId,
        packet: &[u8],
        timestamp: u64,
    ) -> Option<DhcpEvent> {
        if interface_id != self.interface_id {
            return None;
        }

        let parsed = parse_dhcp_packet(packet)?;
        if parsed.udp.source_port != DHCP_SERVER_PORT
            || parsed.udp.destination_port != DHCP_CLIENT_PORT
        {
            return None;
        }

        if parsed.client_hardware_address != self.mac
            || parsed.transaction_id != self.transaction_id
        {
            return None;
        }

        match (self.phase, parsed.message_type) {
            (DhcpPhase::Discovering, DhcpMessageType::Offer) => {
                if !is_unicast_ipv4(parsed.your_ip) {
                    return None;
                }
                self.offered_address = Some(parsed.your_ip);
                self.server_identifier = parsed.server_identifier.or(Some(parsed.src_addr));
                self.phase = DhcpPhase::Requesting;
                self.retry = 0;
                self.retry_at = timestamp;
                info!(
                    "{}: DHCP offered address {} from {}",
                    self.ifname,
                    parsed.your_ip,
                    self.server_identifier.unwrap_or(parsed.src_addr)
                );
                None
            }
            (DhcpPhase::Requesting, DhcpMessageType::Ack)
            | (DhcpPhase::Bound, DhcpMessageType::Ack) => {
                let subnet_mask = parsed.subnet_mask?;
                let prefix_len = subnet_mask.to_bits().leading_ones() as u8;
                if mask_from_prefix(prefix_len) != subnet_mask {
                    return None;
                };
                if !is_unicast_ipv4(parsed.your_ip) {
                    return None;
                }
                self.phase = DhcpPhase::Bound;
                self.retry = 0;
                let address = Ipv4Cidr::new(parsed.your_ip, prefix_len);
                Some(DhcpEvent::Configured {
                    interface_id: self.interface_id,
                    dev: self.dev,
                    ifname: self.ifname.clone(),
                    metric: self.metric,
                    address,
                    router: parsed.router,
                    dns_servers: parsed.dns_servers,
                })
            }
            (_, DhcpMessageType::Nak) => {
                let was_configured = self.address.is_some();
                self.reset(timestamp);
                was_configured.then_some(DhcpEvent::Deconfigured {
                    interface_id: self.interface_id,
                    dev: self.dev,
                    ifname: self.ifname.clone(),
                    metric: self.metric,
                })
            }
            _ => None,
        }
    }

    fn poll_packet(&mut self, timestamp: u64) -> Option<(usize, IpAddr, Vec<u8>)> {
        if self.phase == DhcpPhase::Bound || timestamp < self.retry_at {
            return None;
        }

        let (message_type, requested_ip, server_identifier) = match self.phase {
            DhcpPhase::Discovering => (DhcpMessageType::Discover, None, None),
            DhcpPhase::Requesting => (
                DhcpMessageType::Request,
                self.offered_address,
                self.server_identifier,
            ),
            DhcpPhase::Bound => return None,
        };

        let retry_delay_secs = 1usize << self.retry.min(DHCP_MAX_RETRY_SHIFT);
        self.retry = self.retry.saturating_add(1);
        self.retry_at = timestamp.saturating_add(retry_delay_secs as u64 * 1000);
        debug!("{}: DHCP sending {:?}", self.ifname, message_type);

        Some((
            self.dev,
            IpAddr::V4(Ipv4Addr::BROADCAST),
            build_dhcp_packet(
                self.mac,
                self.transaction_id,
                message_type,
                requested_ip,
                server_identifier,
            ),
        ))
    }

    fn reset(&mut self, timestamp: u64) {
        self.transaction_id = dhcp_transaction_id(self.mac);
        self.phase = DhcpPhase::Discovering;
        self.retry_at = timestamp;
        self.retry = 0;
        self.offered_address = None;
        self.server_identifier = None;
        self.address = None;
        self.dns_servers.clear();
    }
}
impl Service {
    pub fn new(router: Router, control: Arc<NetControl>) -> Self {
        Self {
            router,
            control,
            dad: Vec::new(),
            dhcp: Vec::new(),
            dhcp_servers: Vec::new(),
            dhcp_events: Vec::new(),
            dhcp_server_replies: Vec::new(),
        }
    }

    /// Transfer the boot-time router, DHCP clients and DHCP servers together.
    /// No link can be polled or configured through a different worker.
    pub(crate) fn partition(self, owners: &[usize], count: usize) -> Vec<Self> {
        debug_assert!(self.dhcp_events.is_empty() && self.dhcp_server_replies.is_empty());
        let mut services: Vec<_> = self
            .router
            .partition(owners, count)
            .into_iter()
            .map(|router| Self::new(router, self.control.clone()))
            .collect();
        for state in self.dhcp {
            services[owners[state.dev]].dhcp.push(state);
        }
        for server in self.dhcp_servers {
            services[owners[server.dev]].dhcp_servers.push(server);
        }
        services
    }

    /// Creates a TUN or TAP interface for `/dev/net/tun`, as `tun_set_iff`
    /// does. The interface starts down with no address.
    pub fn create_tun(&mut self, name: &str, kind: InterfaceKind) -> NetResult<Arc<TunShared>> {
        let name = self.control.allocate_tun_name(name, kind)?;
        let id = self.control.allocate_interface_id();
        let (device, shared, mac, flags): (Box<dyn Device>, _, _, _) = match kind {
            InterfaceKind::Tun => {
                let (device, shared) = create_tun(name.clone());
                let flags =
                    InterfaceFlags::POINTOPOINT | InterfaceFlags::NOARP | InterfaceFlags::MULTICAST;
                (Box::new(device), shared, None, flags)
            }
            InterfaceKind::Tap => {
                let mac = tap_mac(id);
                let (device, shared) =
                    create_tap(id, name.clone(), mac, self.control.routes.clone());
                let flags = InterfaceFlags::BROADCAST | InterfaceFlags::MULTICAST;
                (Box::new(device), shared, Some(EthernetAddress(mac)), flags)
            }
            InterfaceKind::Loopback | InterfaceKind::Ethernet => {
                return Err(NetError::InvalidInput);
            }
        };
        self.router.add_device(id, device);
        self.control.add_interface(NetInterface {
            tun: Some(shared.clone()),
            id,
            name,
            kind,
            mac,
            ipv4: None,
            gateway: None,
            mtu: STANDARD_MTU,
            metric: 100,
            flags,
        });
        Ok(shared)
    }

    /// The virtual link owner serializes name selection, registration and removal.
    pub(crate) fn rename_tun(&mut self, id: InterfaceId, requested: &str) -> NetResult {
        let interface = self
            .control
            .interface_by_id(id)
            .ok_or(NetError::NoSuchDevice)?;
        if !interface.kind.is_tun_tap() {
            return Err(NetError::OperationNotSupported);
        }
        if requested.is_empty() {
            return Err(NetError::InvalidInput);
        }
        if requested == interface.name {
            return Ok(());
        }
        let name = self.control.allocate_tun_name(requested, interface.kind)?;
        self.control
            .update_tun(id, |interface| interface.name.clone_from(&name))?;
        self.router.rename_device(id, name);
        Ok(())
    }

    /// Unregisters a TUN or TAP interface and everything that refers to its
    /// router slot.
    pub fn remove_tun_interface(&mut self, interface_id: InterfaceId) {
        self.dad.retain(|probe| probe.id != interface_id);
        self.control.remove_interface(interface_id);
        if let Some(dev) = self.router.remove_device(interface_id) {
            self.dhcp.retain(|state| state.dev != dev);
            self.dhcp_servers.retain(|server| server.dev != dev);
            self.dhcp_server_replies
                .retain(|(reply_dev, _)| *reply_dev != dev);
        }
    }

    /// Serializes address publication with MTU changes and interface removal.
    pub(crate) fn update_ipv6<R>(
        &self,
        id: InterfaceId,
        apply: impl FnOnce(usize, InterfaceFlags, &mut ax_net::route::RouteTable) -> NetResult<R>,
    ) -> NetResult<R> {
        let dev = self
            .router
            .device_index_for_interface_id(id)
            .ok_or(NetError::NoSuchDevice)?;
        let state = self.control.state.read();
        let interface = state
            .interfaces
            .iter()
            .find(|i| i.id == id)
            .ok_or(NetError::NoSuchDevice)?;
        if interface.mtu < 1280 {
            return Err(NetError::AddressFamilyUnsupported);
        }
        apply(dev, interface.flags, &mut self.control.routes.write())
    }

    pub(crate) fn assign_ipv6(
        &mut self,
        id: InterfaceId,
        ip: Ipv6Addr,
        prefix: u8,
        no_dad: bool,
    ) -> NetResult {
        let state = self.update_ipv6(id, |dev, flags, routes| {
            if routes
                .ipv6_assignments()
                .any(|(owner, addr, ..)| owner == id && addr == ip)
            {
                return Err(NetError::AlreadyExists);
            }
            let state = if no_dad {
                Ipv6AddressState::NoDad
            } else if flags.contains(InterfaceFlags::MULTICAST)
                && !flags.intersects(InterfaceFlags::NOARP | InterfaceFlags::LOOPBACK)
            {
                Ipv6AddressState::Tentative
            } else {
                Ipv6AddressState::Ready
            };
            if !routes.add_rule(Rule::manual_ipv6(dev, id, ip, prefix, state)) {
                return Err(NetError::NoMemory);
            }
            Ok(state)
        })?;
        // MTU reduction can withdraw an old assignment between worker cycles.
        self.cancel_dad(id, ip);
        if state == Ipv6AddressState::Tentative {
            self.dad.push(DadProbe {
                id,
                ip,
                deadline: None,
                sent: false,
            });
        }
        Ok(())
    }

    pub(crate) fn cancel_dad(&mut self, id: InterfaceId, ip: Ipv6Addr) {
        self.dad.retain(|probe| (probe.id, probe.ip) != (id, ip));
    }

    fn poll_dad(&mut self, now: u64) {
        self.dad.retain_mut(|probe| {
            let id = probe.id;
            let ip = probe.ip;
            let mac =
                {
                    let state = self.control.state.read();
                    let Some(link) = state.interfaces.iter().find(|link| link.id == id) else {
                        return false;
                    };
                    if !self.control.routes.read().ipv6_assignments().any(
                        |(owner, addr, _, status)| {
                            owner == id && addr == ip && status == Ipv6AddressState::Tentative
                        },
                    ) {
                        return false;
                    }
                    if !link.flags.contains(InterfaceFlags::UP) {
                        probe.deadline = None;
                        probe.sent = false;
                        return true;
                    }
                    link.mac
                };
            if probe.deadline.is_some_and(|deadline| deadline > now) {
                return true;
            }
            if probe.sent {
                self.control.routes.write().finish_dad(id, ip, false);
                return false;
            }
            if let Some(mac) = mac {
                let frame = ax_net::neighbor::Cache::dad_probe(mac.0, ip);
                probe.sent = self.router.send_frame(id, &frame).is_ok();
            }
            // Backpressure retries the probe; silence only counts after TX.
            probe.deadline = Some(now.saturating_add(ax_net::Slaac::DAD_WAIT_MS));
            true
        });
    }

    /// Adds an IPv4 route through an interface that has an address (`SIOCADDRT`).
    pub fn add_route(
        &mut self,
        interface_id: InterfaceId,
        destination: Ipv4Cidr,
        gateway: Option<Ipv4Addr>,
    ) -> NetResult {
        let dev = self
            .router
            .device_index_for_interface_id(interface_id)
            .ok_or(NetError::NoSuchDevice)?;
        let interface = self.interface_for_dev(dev).ok_or(NetError::NoSuchDevice)?;
        let source = interface
            .ipv4
            .ok_or(NetError::NoSuchDeviceOrAddress)?
            .address();
        self.router.add_rule(Rule::new(
            destination.into(),
            gateway.map(IpAddr::V4),
            dev,
            interface_id,
            source.into(),
            interface.metric,
        ));
        Ok(())
    }

    /// Removes an IPv4 route from an interface (`SIOCDELRT`).
    pub fn del_route(
        &mut self,
        interface_id: InterfaceId,
        destination: Ipv4Cidr,
        gateway: Option<Ipv4Addr>,
    ) -> NetResult {
        if self
            .router
            .remove_rule(destination.into(), gateway.map(IpAddr::V4), interface_id)
        {
            Ok(())
        } else {
            Err(NetError::NotFound)
        }
    }

    pub fn enable_dhcp(
        &mut self,
        interface_id: InterfaceId,
        dev: usize,
        ifname: String,
        mac: EthernetAddress,
        metric: u32,
    ) {
        self.dhcp.push(DhcpState::new(
            interface_id,
            dev,
            ifname.clone(),
            mac,
            metric,
        ));
        self.publish_dhcp_state();
        info!("{ifname}: DHCP enabled");
    }

    pub fn dhcp_enabled(&self) -> bool {
        !self.dhcp.is_empty()
    }

    pub fn enable_dhcp_server(
        &mut self,
        dev: usize,
        server_ip: Ipv4Addr,
        client_ip: Ipv4Addr,
        subnet_mask: Ipv4Addr,
    ) {
        let Some(interface_id) = self.router.interface_id_for_dev(dev) else {
            warn!("[dhcp-srv] invalid device index {dev}");
            return;
        };
        self.dhcp_servers.retain(|server| server.dev != dev);
        self.dhcp_servers.push(DhcpServer::new(
            dev,
            interface_id,
            server_ip,
            client_ip,
            subnet_mask,
        ));
        info!("dev {dev}: DHCP server enabled (lease {client_ip})");
    }

    /// Assigns a static IPv4 address to an interface at runtime.
    ///
    /// The current control model owns a single IPv4 address per interface. Keep
    /// `ip addr add` conservative and report `EEXIST` once an address is
    /// already present instead of silently replacing it or pretending to support
    /// secondary addresses.
    pub fn configure_static_ipv4(
        &mut self,
        interface_id: InterfaceId,
        address: Ipv4Addr,
        prefix_len: u8,
    ) -> NetResult {
        if prefix_len > 32 {
            return Err(NetError::InvalidInput);
        }

        let dev = self
            .router
            .device_index_for_interface_id(interface_id)
            .ok_or(NetError::NoSuchDevice)?;
        let interface = self.interface_for_dev(dev).ok_or(NetError::NoSuchDevice)?;
        if interface.kind == InterfaceKind::Loopback {
            return Err(NetError::OperationNotSupported);
        }
        if interface.ipv4.is_some() {
            return Err(NetError::AlreadyExists);
        }

        self.dhcp.retain(|state| state.dev != dev);
        self.commit_network_state(NetworkStateUpdate {
            interface_id,
            dev,
            metric: interface.metric,
            ipv4: Some(Ipv4Cidr::new(address, prefix_len)),
            gateway: None,
            dns_source: DnsSource::Dhcp,
            dns_servers: Vec::new(),
        });
        Ok(())
    }

    /// Removes a configured IPv4 address from an interface at runtime.
    pub fn remove_static_ipv4(
        &mut self,
        interface_id: InterfaceId,
        address: Ipv4Addr,
        prefix_len: u8,
    ) -> NetResult {
        if prefix_len > 32 {
            return Err(NetError::InvalidInput);
        }

        let dev = self
            .router
            .device_index_for_interface_id(interface_id)
            .ok_or(NetError::NoSuchDevice)?;
        let interface = self.interface_for_dev(dev).ok_or(NetError::NoSuchDevice)?;
        // Runtime deletion is intentionally exact: with one IPv4 address per
        // interface, a mismatched address or prefix must not clear the current
        // configuration.
        if interface.ipv4 != Some(Ipv4Cidr::new(address, prefix_len)) {
            return Err(NetError::NotFound);
        }

        self.dhcp.retain(|state| state.dev != dev);
        self.commit_network_state(NetworkStateUpdate {
            interface_id,
            dev,
            metric: interface.metric,
            ipv4: None,
            gateway: None,
            dns_source: DnsSource::Dhcp,
            dns_servers: Vec::new(),
        });
        Ok(())
    }

    /// Reconfigures one wireless device as SoftAP: static IPv4 plus optional DHCP server.
    pub fn reconfigure_as_ap(
        &mut self,
        dev: usize,
        server_ip: Ipv4Addr,
        prefix_len: u8,
        client_ip: Option<Ipv4Addr>,
    ) {
        let Some(interface) = self.interface_for_dev(dev) else {
            warn!("dev {dev}: cannot reconfigure AP for unknown device");
            return;
        };
        self.dhcp.retain(|state| state.dev != dev);

        let cidr = Ipv4Cidr::new(server_ip, prefix_len);
        self.commit_network_state(NetworkStateUpdate {
            interface_id: interface.id,
            dev,
            metric: interface.metric,
            ipv4: Some(cidr),
            gateway: None,
            dns_source: DnsSource::Static,
            dns_servers: Vec::new(),
        });

        if let Some(client_ip) = client_ip {
            self.enable_dhcp_server(dev, server_ip, client_ip, mask_from_prefix(prefix_len));
        } else {
            self.dhcp_servers.retain(|server| server.dev != dev);
        }
        info!("dev {dev}: reconfigured as AP {cidr}");
    }

    /// Reconfigures one wireless device as STA and restarts DHCP on it.
    pub fn reconfigure_as_sta(&mut self, dev: usize, mac: EthernetAddress) {
        let Some(interface) = self.interface_for_dev(dev) else {
            warn!("dev {dev}: cannot reconfigure STA for unknown device");
            return;
        };
        self.dhcp_servers.retain(|server| server.dev != dev);
        self.dhcp.retain(|state| state.dev != dev);
        self.commit_network_state(NetworkStateUpdate {
            interface_id: interface.id,
            dev,
            metric: interface.metric,
            ipv4: None,
            gateway: None,
            dns_source: DnsSource::Static,
            dns_servers: Vec::new(),
        });

        self.enable_dhcp(interface.id, dev, interface.name, mac, interface.metric);
        info!("dev {dev}: reconfigured as STA, DHCP client enabled");
    }

    /// Removes the protocol configuration after a wireless disconnect.
    pub fn reconfigure_as_disconnected(&mut self, dev: usize) {
        let Some(interface) = self.interface_for_dev(dev) else {
            warn!("dev {dev}: cannot disconnect unknown wireless device");
            return;
        };
        self.dhcp_servers.retain(|server| server.dev != dev);
        self.dhcp.retain(|state| state.dev != dev);
        self.commit_network_state(NetworkStateUpdate {
            interface_id: interface.id,
            dev,
            metric: interface.metric,
            ipv4: None,
            gateway: None,
            dns_source: DnsSource::Static,
            dns_servers: Vec::new(),
        });
        info!("dev {dev}: wireless link disconnected");
    }

    /// Returns true once DHCP has produced at least one usable interface.
    ///
    /// Startup should not block on every DHCP-enabled NIC: one isolated or
    /// disconnected NIC must not delay unrelated interfaces that are already
    /// routable.
    pub fn dhcp_configured(&self) -> bool {
        self.dhcp.iter().any(|state| state.address.is_some())
    }

    pub fn poll(&mut self, mut ingress: impl FnMut(InterfaceId, &[u8])) -> bool {
        let timestamp = now();
        let mut dhcp_events = core::mem::take(&mut self.dhcp_events);
        let mut dhcp_server_replies = core::mem::take(&mut self.dhcp_server_replies);
        dhcp_events.clear();
        dhcp_server_replies.clear();
        let router_rx_pending;

        {
            let dhcp = &mut self.dhcp;
            let dhcp_servers = &mut self.dhcp_servers;
            router_rx_pending = self.router.poll(timestamp, |interface_id, packet| {
                ingress(interface_id, packet);
                for state in dhcp.iter_mut() {
                    if let Some(event) = state.process_packet(interface_id, packet, timestamp) {
                        dhcp_events.push(event);
                    }
                }
                for server in dhcp_servers.iter_mut() {
                    if let Some(reply) = server.process_packet(interface_id, packet) {
                        dhcp_server_replies.push((server.dev, reply));
                    }
                }
            });
        }
        self.poll_dad(timestamp);
        for event in dhcp_events.drain(..) {
            self.handle_dhcp_event(event);
        }
        let mut dhcp_server_sent = false;
        for (dev, reply) in &dhcp_server_replies {
            dhcp_server_sent |=
                self.router
                    .send_on_device(*dev, IpAddr::V4(Ipv4Addr::BROADCAST), reply, timestamp);
        }
        dhcp_server_replies.clear();
        self.dhcp_events = dhcp_events;
        self.dhcp_server_replies = dhcp_server_replies;
        self.poll_dhcp(timestamp) || router_rx_pending || dhcp_server_sent
    }

    pub fn deadline(&self) -> Option<u64> {
        self.next_dhcp_poll_at()
            .into_iter()
            .chain(self.router.deadline())
            .chain(self.dad.iter().filter_map(|probe| probe.deadline))
            .min()
    }

    fn next_dhcp_poll_at(&self) -> Option<u64> {
        self.dhcp
            .iter()
            .filter(|state| state.phase != DhcpPhase::Bound)
            .map(|state| state.retry_at)
            .min()
    }

    fn poll_dhcp(&mut self, timestamp: u64) -> bool {
        let mut poll_next = false;
        for state in &mut self.dhcp {
            if let Some((dev, next_hop, packet)) = state.poll_packet(timestamp) {
                poll_next |= self
                    .router
                    .send_on_device(dev, next_hop, &packet, timestamp);
            }
        }
        poll_next
    }

    fn handle_dhcp_event(&mut self, event: DhcpEvent) {
        let update = match event {
            DhcpEvent::Configured {
                interface_id,
                dev,
                ifname,
                metric,
                address,
                router,
                dns_servers,
            } => {
                info!("{ifname}: DHCP acquired address {address}");
                match router {
                    Some(router) => info!("{ifname}: DHCP router {router}"),
                    None => info!("{ifname}: DHCP router not provided"),
                }
                for dns in &dns_servers {
                    info!("{ifname}: DHCP DNS {dns}");
                }
                {
                    let Some(state) = self
                        .dhcp
                        .iter_mut()
                        .find(|state| state.interface_id == interface_id)
                    else {
                        return;
                    };

                    state.address = Some(address);
                    state.dns_servers = dns_servers.clone();
                };
                NetworkStateUpdate {
                    interface_id,
                    dev,
                    metric,
                    ipv4: Some(address),
                    gateway: router,
                    dns_source: DnsSource::Dhcp,
                    dns_servers,
                }
            }
            DhcpEvent::Deconfigured {
                interface_id,
                dev,
                ifname,
                metric,
            } => {
                {
                    let Some(state) = self
                        .dhcp
                        .iter_mut()
                        .find(|state| state.interface_id == interface_id)
                    else {
                        return;
                    };
                    if state.address.is_some() {
                        info!("{ifname}: DHCP deconfigured");
                    }

                    state.address = None;
                    state.dns_servers.clear();
                };
                NetworkStateUpdate {
                    interface_id,
                    dev,
                    metric,
                    ipv4: None,
                    gateway: None,
                    dns_source: DnsSource::Dhcp,
                    dns_servers: Vec::new(),
                }
            }
        };
        self.commit_network_state(update);
    }

    fn commit_network_state(&mut self, update: NetworkStateUpdate) {
        let routes = self.router.ipv4_rules(
            update.dev,
            update.interface_id,
            update.metric,
            update.ipv4,
            update.gateway.map(IpAddr::V4),
        );
        self.control.commit_interface_update(&update, routes);
        self.publish_dhcp_state();
    }

    fn publish_dhcp_state(&self) {
        if self.dhcp_configured() {
            self.control.dhcp_bootstrap.publish();
        }
    }

    fn interface_for_dev(&self, dev: usize) -> Option<NetInterface> {
        let interface_id = self.router.interface_id_for_dev(dev)?;
        self.control
            .state
            .read()
            .interfaces
            .iter()
            .find(|interface| interface.id == interface_id)
            .cloned()
    }

    pub fn arp_entries(&self) -> Vec<ArpEntry> {
        self.router.arp_entries(now())
    }

    pub fn net_dev_stats(&self) -> Vec<NetDevStats> {
        self.router.net_dev_stats()
    }
}

enum DhcpEvent {
    Configured {
        interface_id: InterfaceId,
        dev: usize,
        ifname: String,
        metric: u32,
        address: Ipv4Cidr,
        router: Option<Ipv4Addr>,
        dns_servers: Vec<Ipv4Addr>,
    },
    Deconfigured {
        interface_id: InterfaceId,
        dev: usize,
        ifname: String,
        metric: u32,
    },
}

fn dhcp_transaction_id(mac: EthernetAddress) -> u32 {
    let mut value = (wall_time_nanos() as u32).rotate_left(7);
    for byte in mac.0 {
        value = value.rotate_left(5) ^ u32::from(byte);
    }
    value
}

fn is_unicast_ipv4(addr: Ipv4Addr) -> bool {
    addr != Ipv4Addr::UNSPECIFIED && addr != Ipv4Addr::BROADCAST && !addr.is_multicast()
}
