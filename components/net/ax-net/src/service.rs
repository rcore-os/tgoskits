//! Network service and control plane.
//!
//! # Lock Ordering Rules
//!
//! To prevent deadlocks, locks must be acquired from outermost to innermost.
//! Never acquire an outer lock while holding an inner lock.
//!
//! **Lock hierarchy (outermost → innermost):**
//!
//! 1. **SERVICE** (`Mutex<Service>`)
//!    - Outermost, protects entire protocol stack
//!    - Held during `Service::poll()` and waker registration
//!
//! 2. **SOCKET_SET.inner** (`Mutex<SocketSet>`)
//!    - smoltcp socket set (all TCP/UDP/raw/DNS sockets)
//!    - Acquired during poll, socket operations, and state queries
//!    - ⚠️ Never acquire SERVICE while holding this lock
//!
//! 3. **TCP_BOUND_PORTS** (`Mutex<HashMap<u16, Vec<...>>>`)
//!    - Tracks TCP bind() registrations
//!    - Hold duration: registration/unregistration only
//!
//! 4. **Per-port LISTEN_TABLE buckets** (`Arc<Mutex<Vec<ListenTableEntryInner>>>`)
//!    - Innermost, most granular (one mutex per TCP port)
//!
//! **Acquisition order rule:**
//! ```text
//! SERVICE → SOCKET_SET → TCP_BOUND_PORTS → LISTEN_TABLE
//! (outer)                                         (inner)
//! ```
//!
//! # Correct Patterns
//!
//! ```ignore
//! // ✓ Lightweight trigger: socket paths request the unique protocol executor.
//! fn socket_operation() {
//!     request_poll()
//! }
//!
//! // ✓ Outer → Inner: SOCKET_SET → LISTEN_TABLE (accept readiness)
//! fn TcpSocket::poll_listener() {
//!     let sockets = SOCKET_SET.inner.lock();
//!     LISTEN_TABLE.can_accept(endpoint, &sockets)
//! }
//! ```
//!
//! # Forbidden Patterns
//!
//! ```ignore
//! // ✗ Inner → Outer: SOCKET_SET → SERVICE (DEADLOCK!)
//! let sockets = SOCKET_SET.inner.lock();
//! get_service().do_something();  // WRONG: reverse order
//!
//! // ✗ Holding any lock while calling wake() (may re-enter via async I/O)
//! let sockets = SOCKET_SET.inner.lock();
//! waker.wake();  // WRONG: potential self-deadlock
//! ```

use alloc::{boxed::Box, format, string::String, sync::Arc, vec, vec::Vec};
use core::{
    net::Ipv4Addr,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    task::Waker,
    time::Duration,
};

use ax_sync::RawSpinRwLock;
use ax_time::{NANOS_PER_MICROS, monotonic_time_nanos, wall_time_nanos};
use smoltcp::{
    iface::{Interface, PollIngressSingleResult, PollResult, SocketSet},
    phy::ChecksumCapabilities,
    time::{Duration as SmolDuration, Instant},
    wire::{
        DHCP_CLIENT_PORT, DHCP_SERVER_PORT, DhcpMessageType, DhcpPacket, DhcpRepr, EthernetAddress,
        HardwareAddress, IpAddress, IpCidr, IpListenEndpoint, IpProtocol, Ipv4Address, Ipv4Cidr,
        Ipv4Packet, Ipv4Repr, UdpPacket, UdpRepr,
    },
};

use crate::{
    Ipv4SendPacketInfo, NetError, NetResult,
    addr::mask_from_prefix,
    config::{
        DeviceBinding, DnsServerEntry, DnsSource, InterfaceFlags, InterfaceId, InterfaceInfo,
        InterfaceKind, Ipv4InterfaceConfig, RouteInfo,
    },
    consts::STANDARD_MTU,
    device::{ArpEntry, Device, TunShared, create_tap, create_tun, tap_mac},
    dhcp_server::{DhcpServer, parse_dhcp_packet},
    router::{NetDevStats, RouteDecision, Router, Rule, SharedRouteTable},
    udp::receive::UdpIngress,
};

/// `IFNAMSIZ`, including the terminating NUL.
const IFNAMSIZ: usize = 16;
/// Indices `__dev_alloc_name` scans for a `%d` template (`8 * PAGE_SIZE`).
const MAX_NAME_INDEX: usize = 8 * 4096;
/// `ETH_MIN_MTU`, the smallest MTU `dev_validate_mtu` accepts for TUN and TAP.
const MIN_MTU: usize = 68;

fn now() -> Instant {
    Instant::from_micros_const((monotonic_time_nanos() / NANOS_PER_MICROS) as i64)
}

struct ControlState {
    interfaces: Vec<NetInterface>,
    dns: Vec<DnsServerEntry>,
}

impl ControlState {
    fn replace_lease_dns(&mut self, id: InterfaceId, metric: u32, servers: &[Ipv4Address]) {
        self.dns
            .retain(|entry| entry.interface_id != id || entry.source != DnsSource::Dhcp);
        self.dns
            .extend(servers.iter().map(|&server| DnsServerEntry {
                server,
                interface_id: id,
                metric,
                source: DnsSource::Dhcp,
            }));
    }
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

    fn publish(&self, configured: bool) {
        if self.configured.swap(configured, Ordering::AcqRel) != configured {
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

    pub fn dns_servers(&self) -> Vec<Ipv4Address> {
        let state = self.state.read();
        let mut entries = state.dns.clone();
        entries.sort_by_key(|entry| {
            (
                entry.metric,
                entry.interface_id.get(),
                entry.server.octets(),
            )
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

    pub fn default_routes(&self) -> Vec<RouteInfo> {
        self.routes.read().default_routes()
    }

    pub fn local_binding_for(&self, endpoint: &IpListenEndpoint) -> NetResult<DeviceBinding> {
        match endpoint.addr {
            Some(addr) => {
                let state = self.state.read();
                let bound_if = state.interfaces.iter().find_map(|interface| {
                    interface
                        .ipv4
                        .is_some_and(|ipv4| {
                            IpAddress::Ipv4(ipv4.address()) == addr
                                || (interface.kind == InterfaceKind::Loopback
                                    && interface.flags.contains(InterfaceFlags::UP)
                                    && IpCidr::Ipv4(ipv4).contains_addr(&addr))
                        })
                        .then_some(interface.id)
                });
                bound_if
                    .map(|interface_id| DeviceBinding {
                        bound_if: Some(interface_id),
                    })
                    .ok_or(NetError::NoSuchDeviceOrAddress)
            }
            None => Ok(DeviceBinding::default()),
        }
    }

    pub fn select_route(&self, dst_addr: &IpAddress) -> NetResult<RouteDecision> {
        self.select_route_with_binding(dst_addr, DeviceBinding::default())
    }

    pub fn select_route_with_binding(
        &self,
        dst_addr: &IpAddress,
        binding: DeviceBinding,
    ) -> NetResult<RouteDecision> {
        let state = self.state.read();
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
            debug_assert_eq!(interface.metric, route.metric);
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
            .is_none_or(|route| route.next_hop == IpAddress::Ipv4(destination));
        let (source, output) = if let Some(route) = route
            && let IpAddress::Ipv4(preferred) = route.source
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
    pub fn is_broadcast_destination(&self, destination: &IpAddress, route: &RouteDecision) -> bool {
        let IpAddress::Ipv4(address) = destination else {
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
        state.replace_lease_dns(update.interface_id, update.metric, &update.dns_servers);
        self.routes
            .write()
            .replace_ipv4_rules_for_interface(update.interface_id, routes);
    }

    pub(crate) fn add_monitor(&self, name: &str, parent: InterfaceId) -> NetResult<InterfaceId> {
        let mut state = self.state.write();
        if state.interfaces.iter().any(|iface| iface.name == name) {
            return Err(NetError::AlreadyExists);
        }
        let mac = state
            .interfaces
            .iter()
            .find(|iface| iface.id == parent)
            .and_then(|iface| iface.mac)
            .ok_or(NetError::NoSuchDevice)?;
        let id = self.allocate_interface_id();
        state.interfaces.push(NetInterface {
            id,
            name: name.into(),
            kind: InterfaceKind::Monitor,
            mac: Some(mac),
            tun: None,
            ipv4: None,
            gateway: None,
            mtu: 4096,
            metric: 0,
            flags: InterfaceFlags::NOARP,
        });
        Ok(id)
    }

    pub(crate) fn set_monitor_up(&self, id: InterfaceId, up: bool) -> NetResult {
        let mut state = self.state.write();
        let iface = state
            .interfaces
            .iter_mut()
            .find(|iface| iface.id == id && iface.kind == InterfaceKind::Monitor)
            .ok_or(NetError::NoSuchDevice)?;
        iface
            .flags
            .set(InterfaceFlags::UP | InterfaceFlags::RUNNING, up);
        Ok(())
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
        self.update_tun(interface_id, |interface| interface.mtu = mtu)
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

/// Persistent station intent, independent of the current lease and SoftAP role.
#[derive(Clone, Copy)]
pub(crate) enum StationIpv4 {
    Dhcp(EthernetAddress),
    Static(Ipv4Cidr, Option<Ipv4Address>),
    Disabled,
}

pub struct Service {
    station_ipv4: Vec<(usize, StationIpv4)>,
    pub iface: Interface,
    router: Router,
    control: Arc<NetControl>,
    dhcp: Vec<DhcpState>,
    dhcp_server: Option<DhcpServer>,
    dhcp_events: Vec<DhcpEvent>,
    dhcp_server_replies: Vec<(usize, Vec<u8>)>,
}

#[derive(Clone)]
pub(crate) struct NetInterface {
    pub tun: Option<Arc<TunShared>>,
    pub id: InterfaceId,
    pub name: String,
    pub kind: InterfaceKind,
    pub mac: Option<EthernetAddress>,
    pub ipv4: Option<Ipv4Cidr>,
    pub gateway: Option<Ipv4Address>,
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
    old_ipv4: Option<Ipv4Cidr>,
    ipv4: Option<Ipv4Cidr>,
    gateway: Option<Ipv4Address>,
    // Only lease DNS changes with the active IPv4 configuration.
    dns_servers: Vec<Ipv4Address>,
}

struct DhcpState {
    interface_id: InterfaceId,
    dev: usize,
    ifname: String,
    mac: EthernetAddress,
    metric: u32,
    transaction_id: u32,
    phase: DhcpPhase,
    request_started: Option<Instant>,
    lease: Option<LeaseDeadlines>,
    gateway: Option<Ipv4Address>,
    retry_at: Instant,
    retry: usize,
    offered_address: Option<Ipv4Address>,
    server_identifier: Option<Ipv4Address>,
    address: Option<Ipv4Cidr>,
    dns_servers: Vec<Ipv4Address>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DhcpPhase {
    Discovering,
    Requesting,
    Bound,
    Renewing,
    Rebinding,
}

#[derive(Clone, Copy)]
struct LeaseDeadlines {
    renew: Instant,
    rebind: Instant,
    expires: Instant,
}

impl LeaseDeadlines {
    fn new(start: Instant, seconds: u32, t1: Option<u32>, t2: Option<u32>) -> Self {
        // RFC 2131 section 4.4.5. Preserve fractions for very short leases.
        let duration = SmolDuration::from_secs(u64::from(seconds));
        let delay = |value: u32| SmolDuration::from_secs(u64::from(value));
        let mut renew = t1.map(delay).unwrap_or(duration / 2);
        let mut rebind = t2.map(delay).unwrap_or(duration / 8 * 7);
        if renew == SmolDuration::from_secs(0) || renew >= rebind || rebind >= duration {
            renew = duration / 2;
            rebind = duration / 8 * 7;
        }
        Self {
            renew: start + renew,
            rebind: start + rebind,
            expires: start + duration,
        }
    }
}

const DHCP_PARAMETER_REQUEST_LIST: &[u8] = &[1, 3, 6, 42, 51, 58, 59];
const DHCP_MAX_RETRY_SHIFT: usize = 4;
// Initial request plus three retries. Renewals follow the lease deadlines.
const DHCP_OFFER_REQUEST_LIMIT: usize = 4;
const DHCP_MAX_IPV4_HEADER_LEN: usize = 60;
const DHCP_UDP_HEADER_LEN: usize = 8;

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
            request_started: None,
            lease: None,
            gateway: None,
            retry_at: Instant::from_micros_const(0),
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
        timestamp: Instant,
    ) -> Option<DhcpEvent> {
        if interface_id != self.interface_id {
            return None;
        }

        let parsed = parse_dhcp_packet(packet)?;
        if parsed.udp.src_port != DHCP_SERVER_PORT || parsed.udp.dst_port != DHCP_CLIENT_PORT {
            return None;
        }

        if parsed.client_hardware_address != self.mac
            || parsed.transaction_id != self.transaction_id
        {
            return None;
        }

        let server = parsed.server_identifier.unwrap_or(parsed.src_addr);
        if !is_unicast_ipv4(server)
            || self.lease.is_some_and(|lease| timestamp >= lease.expires)
            || (matches!(self.phase, DhcpPhase::Requesting | DhcpPhase::Renewing)
                && Some(server) != self.server_identifier)
        {
            return None;
        }

        if self.phase == DhcpPhase::Discovering {
            if parsed.message_type != DhcpMessageType::Offer {
                return None;
            }
            // Do not spend the request window on an address the ACK path
            // would reject. A missing mask can still arrive in the ACK.
            let usable = match parsed.subnet_mask {
                Some(mask) => {
                    let prefix = IpAddress::Ipv4(mask).prefix_len()?;
                    is_lease_host(Ipv4Cidr::new(parsed.your_ip, prefix), parsed.your_ip)
                }
                None => is_unicast_ipv4(parsed.your_ip) && !parsed.your_ip.is_loopback(),
            };
            if usable {
                self.offered_address = Some(parsed.your_ip);
                self.server_identifier = Some(server);
                self.phase = DhcpPhase::Requesting;
                self.retry = 0;
                self.retry_at = timestamp;
                info!(
                    "{}: DHCP offered address {} from {server}",
                    self.ifname, parsed.your_ip
                );
            }
            return None;
        }

        let start = self.request_started?;
        if parsed.message_type == DhcpMessageType::Nak {
            return self.restart(timestamp);
        }
        if parsed.message_type != DhcpMessageType::Ack
            || Some(parsed.your_ip) != self.offered_address
        {
            return None;
        }
        let prefix_len = match parsed.subnet_mask {
            Some(mask) => IpAddress::Ipv4(mask).prefix_len()?,
            None => self.address?.prefix_len(),
        };
        // A changed mask can invalidate the address even when yiaddr is
        // unchanged. Keep the outstanding request and its original deadlines.
        let address = Ipv4Cidr::new(parsed.your_ip, prefix_len);
        if !is_lease_host(address, parsed.your_ip) {
            return None;
        }
        let seconds = parsed.lease_duration?;
        let lease = (seconds != u32::MAX).then(|| {
            LeaseDeadlines::new(
                start,
                seconds,
                parsed.renew_duration,
                parsed.rebind_duration,
            )
        });
        if let Some(deadlines) = lease {
            if timestamp >= deadlines.expires {
                return None;
            }
            self.retry_at = deadlines.renew;
        }
        self.lease = lease;
        self.server_identifier = Some(server);
        self.phase = DhcpPhase::Bound;
        self.request_started = None;
        self.retry = 0;
        // A renewal can repeat an old router or omit it after a mask change.
        // Validate either next hop against the new lease before publishing it.
        let router = parsed
            .router
            .or(self.gateway)
            .filter(|gateway| *gateway != address.address() && is_lease_host(address, *gateway));
        Some(DhcpEvent::Configured {
            interface_id: self.interface_id,
            dev: self.dev,
            ifname: self.ifname.clone(),
            metric: self.metric,
            address,
            router,
            dns_servers: if parsed.dns_servers.is_empty() {
                self.dns_servers.clone()
            } else {
                parsed.dns_servers
            },
        })
    }

    fn poll_renewal(
        &mut self,
        timestamp: Instant,
        lease: LeaseDeadlines,
    ) -> Option<(usize, IpAddress, Vec<u8>)> {
        let address = self.address?;
        let server = self.server_identifier?;
        let (phase, destination, deadline) = if timestamp >= lease.rebind {
            (DhcpPhase::Rebinding, Ipv4Address::BROADCAST, lease.expires)
        } else {
            (DhcpPhase::Renewing, server, lease.rebind)
        };
        if self.phase != phase {
            info!("{}: DHCP {phase:?}", self.ifname);
            self.phase = phase;
            self.transaction_id = self.transaction_id.wrapping_add(1);
            self.request_started = None;
            self.retry = 0;
        }
        let delay = ((deadline - timestamp) / 2).max(SmolDuration::from_secs(60));
        self.retry_at = deadline.min(timestamp + delay);
        let hop = if destination.is_broadcast() || address.contains_addr(&destination) {
            destination
        } else {
            self.gateway?
        };
        self.request_started.get_or_insert(timestamp);
        let packet = build_dhcp_packet(
            self.mac,
            self.transaction_id,
            DhcpMessageType::Request,
            None,
            None,
            address.address(),
            destination,
        );
        Some((self.dev, IpAddress::Ipv4(hop), packet))
    }

    fn poll_packet(&mut self, timestamp: Instant) -> Option<(usize, IpAddress, Vec<u8>)> {
        if timestamp < self.retry_at {
            return None;
        }
        if let Some(lease) = self.lease {
            return self.poll_renewal(timestamp, lease);
        }
        if self.phase == DhcpPhase::Requesting && self.retry >= DHCP_OFFER_REQUEST_LIMIT {
            // The selected server may have disappeared after its offer.
            // Start a new transaction so a delayed ACK cannot bind that offer.
            self.begin_discovery(timestamp);
        }
        let (message_type, requested_ip, server_identifier) = match self.phase {
            DhcpPhase::Discovering => (DhcpMessageType::Discover, None, None),
            DhcpPhase::Requesting => {
                self.request_started.get_or_insert(timestamp);
                (
                    DhcpMessageType::Request,
                    self.offered_address,
                    self.server_identifier,
                )
            }
            _ => return None,
        };

        self.retry_at = self.next_retry(timestamp);
        debug!("{}: DHCP sending {:?}", self.ifname, message_type);

        Some((
            self.dev,
            IpAddress::Ipv4(Ipv4Address::BROADCAST),
            build_dhcp_packet(
                self.mac,
                self.transaction_id,
                message_type,
                requested_ip,
                server_identifier,
                Ipv4Address::UNSPECIFIED,
                Ipv4Address::BROADCAST,
            ),
        ))
    }

    fn next_retry(&mut self, timestamp: Instant) -> Instant {
        let delay = 1u64 << self.retry.min(DHCP_MAX_RETRY_SHIFT);
        self.retry = self.retry.saturating_add(1);
        timestamp + SmolDuration::from_secs(delay)
    }

    fn poll_transmit(&mut self, router: &mut Router, timestamp: Instant) -> bool {
        let Some((dev, hop, packet)) = self.poll_packet(timestamp) else {
            return false;
        };
        let sent = router.send_on_device(dev, hop, &packet, timestamp);
        // Only an accepted request can start a lease, including the first
        // request after an offer. Keep any earlier request awaiting its ACK.
        if !sent && self.request_started == Some(timestamp) {
            self.request_started = None;
        }
        if self.lease.is_some() {
            if sent {
                self.retry = 0;
            } else {
                self.retry_at = self.retry_at.min(self.next_retry(timestamp));
            }
        }
        sent
    }

    fn begin_discovery(&mut self, timestamp: Instant) {
        self.transaction_id = self.transaction_id.wrapping_add(1);
        self.request_started = None;
        self.lease = None;
        self.phase = DhcpPhase::Discovering;
        self.retry_at = timestamp;
        self.retry = 0;
        self.offered_address = None;
        self.server_identifier = None;
    }

    fn restart(&mut self, timestamp: Instant) -> Option<DhcpEvent> {
        self.begin_discovery(timestamp);
        // Keep the previous address until the service removes it from smoltcp.
        self.address.map(|_| DhcpEvent::Deconfigured {
            interface_id: self.interface_id,
            dev: self.dev,
            ifname: self.ifname.clone(),
            metric: self.metric,
        })
    }
}
impl Service {
    pub fn new(mut router: Router, control: Arc<NetControl>) -> Self {
        let config = smoltcp::iface::Config::new(HardwareAddress::Ip);
        let iface = Interface::new(config, &mut router, now());

        Self {
            iface,
            router,
            control,
            station_ipv4: Vec::new(),
            dhcp: Vec::new(),
            dhcp_server: None,
            dhcp_events: Vec::new(),
            dhcp_server_replies: Vec::new(),
        }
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
                let (device, shared) = create_tap(id, name.clone(), mac);
                let flags = InterfaceFlags::BROADCAST | InterfaceFlags::MULTICAST;
                (Box::new(device), shared, Some(EthernetAddress(mac)), flags)
            }
            InterfaceKind::Loopback | InterfaceKind::Ethernet | InterfaceKind::Monitor => {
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

    /// Serialize name selection with registration and removal under the service lock.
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
        let Some(interface) = self.control.interface_by_id(interface_id) else {
            return;
        };
        self.set_interface_ipv4(
            interface_id,
            interface.ipv4.map(|config| config.address),
            None,
        );
        self.control.remove_interface(interface_id);
        if let Some(dev) = self.router.remove_device(interface_id) {
            self.dhcp.retain(|state| state.dev != dev);
            if self
                .dhcp_server
                .as_ref()
                .is_some_and(|server| server.dev == dev)
            {
                self.dhcp_server = None;
            }
            self.dhcp_server_replies
                .retain(|(reply_dev, _)| *reply_dev != dev);
        }
    }

    /// Adds an IPv4 route through an interface that has an address (`SIOCADDRT`).
    pub fn add_route(
        &mut self,
        interface_id: InterfaceId,
        destination: Ipv4Cidr,
        gateway: Option<Ipv4Address>,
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
            gateway.map(IpAddress::Ipv4),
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
        gateway: Option<Ipv4Address>,
    ) -> NetResult {
        if self.router.remove_rule(
            destination.into(),
            gateway.map(IpAddress::Ipv4),
            interface_id,
        ) {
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
        server_ip: Ipv4Address,
        client_ip: Ipv4Address,
        subnet_mask: Ipv4Address,
    ) {
        let Some(interface_id) = self.router.interface_id_for_dev(dev) else {
            warn!("[dhcp-srv] invalid device index {dev}");
            return;
        };
        self.dhcp_server = Some(DhcpServer::new(
            dev,
            interface_id,
            server_ip,
            client_ip,
            subnet_mask,
        ));
        info!("dev {dev}: DHCP server enabled (lease {client_ip})");
    }

    pub(crate) fn register_station(&mut self, dev: usize, policy: StationIpv4) {
        self.station_ipv4.push((dev, policy));
    }

    fn update_station_policy(&mut self, dev: usize, policy: StationIpv4) {
        if let Some((_, current)) = self
            .station_ipv4
            .iter_mut()
            .find(|(index, _)| *index == dev)
        {
            *current = policy;
        }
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
        address: Ipv4Address,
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

        self.update_station_policy(
            dev,
            StationIpv4::Static(Ipv4Cidr::new(address, prefix_len), None),
        );
        self.dhcp.retain(|state| state.dev != dev);
        self.commit_network_state(NetworkStateUpdate {
            interface_id,
            dev,
            metric: interface.metric,
            old_ipv4: interface.ipv4,
            ipv4: Some(Ipv4Cidr::new(address, prefix_len)),
            gateway: None,
            dns_servers: Vec::new(),
        });
        Ok(())
    }

    /// Removes a configured IPv4 address from an interface at runtime.
    pub fn remove_static_ipv4(
        &mut self,
        interface_id: InterfaceId,
        address: Ipv4Address,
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

        self.update_station_policy(dev, StationIpv4::Disabled);
        self.dhcp.retain(|state| state.dev != dev);
        self.commit_network_state(NetworkStateUpdate {
            interface_id,
            dev,
            metric: interface.metric,
            old_ipv4: interface.ipv4,
            ipv4: None,
            gateway: None,
            dns_servers: Vec::new(),
        });
        Ok(())
    }

    /// Reconfigures one wireless device as SoftAP: static IPv4 plus optional DHCP server.
    pub fn reconfigure_as_ap(
        &mut self,
        dev: usize,
        server_ip: Ipv4Address,
        prefix_len: u8,
        client_ip: Option<Ipv4Address>,
    ) {
        let Some(interface) = self.interface_for_dev(dev) else {
            warn!("dev {dev}: cannot reconfigure AP for unknown device");
            return;
        };
        self.router.cancel_pending_fanout(dev);
        let old_ipv4 = self
            .dhcp
            .iter()
            .find(|state| state.dev == dev)
            .and_then(|state| state.address)
            .or(interface.ipv4);
        self.dhcp.retain(|state| state.dev != dev);

        let cidr = Ipv4Cidr::new(server_ip, prefix_len);
        self.commit_network_state(NetworkStateUpdate {
            interface_id: interface.id,
            dev,
            metric: interface.metric,
            old_ipv4,
            ipv4: Some(cidr),
            gateway: None,
            dns_servers: Vec::new(),
        });

        match client_ip {
            Some(client_ip) => {
                let subnet_mask = mask_from_prefix(prefix_len);
                self.dhcp_server = Some(DhcpServer::new(
                    dev,
                    interface.id,
                    server_ip,
                    client_ip,
                    subnet_mask,
                ));
                info!("dev {dev}: reconfigured as AP {cidr}, DHCP server lease {client_ip}");
            }
            None => {
                self.dhcp_server = None;
                info!("dev {dev}: reconfigured as AP {cidr} (no DHCP server)");
            }
        }
    }

    /// Restore the station policy without reusing a previous DHCP lease.
    pub fn reconfigure_as_sta(&mut self, dev: usize) {
        let Some(&(_, policy)) = self.station_ipv4.iter().find(|(index, _)| *index == dev) else {
            warn!("dev {dev}: no station configuration");
            return;
        };
        self.set_station_address(dev, policy);
    }

    /// Clear active routing state while retaining the next station policy.
    pub fn reconfigure_as_disconnected(&mut self, dev: usize) {
        self.set_station_address(dev, StationIpv4::Disabled);
    }

    fn set_station_address(&mut self, dev: usize, policy: StationIpv4) {
        let Some(interface) = self.interface_for_dev(dev) else {
            warn!("dev {dev}: unknown wireless device");
            return;
        };
        self.router.cancel_pending_fanout(dev);
        if self
            .dhcp_server
            .as_ref()
            .is_some_and(|server| server.dev == dev)
        {
            self.dhcp_server = None;
        }
        self.dhcp.retain(|state| state.dev != dev);
        let (ipv4, gateway) = match policy {
            StationIpv4::Static(address, gateway) => (Some(address), gateway),
            StationIpv4::Dhcp(_) | StationIpv4::Disabled => (None, None),
        };
        self.commit_network_state(NetworkStateUpdate {
            interface_id: interface.id,
            dev,
            metric: interface.metric,
            old_ipv4: interface.ipv4,
            ipv4,
            gateway,
            dns_servers: Vec::new(),
        });
        if let StationIpv4::Dhcp(mac) = policy {
            self.enable_dhcp(interface.id, dev, interface.name, mac, interface.metric);
        }
    }

    /// Returns true once DHCP has produced at least one usable interface.
    ///
    /// Startup should not block on every DHCP-enabled NIC: one isolated or
    /// disconnected NIC must not delay unrelated interfaces that are already
    /// routable.
    pub fn dhcp_configured(&self) -> bool {
        self.dhcp.iter().any(|state| state.address.is_some())
    }

    pub fn poll(&mut self, sockets: &mut SocketSet, udp_ingress: &UdpIngress) -> bool {
        let timestamp = now();
        let mut dhcp_events = core::mem::take(&mut self.dhcp_events);
        let mut dhcp_server_replies = core::mem::take(&mut self.dhcp_server_replies);
        dhcp_events.clear();
        dhcp_server_replies.clear();
        let router_rx_pending;

        {
            let dhcp = &mut self.dhcp;
            let dhcp_server = &mut self.dhcp_server;
            router_rx_pending = self
                .router
                .poll(timestamp, sockets, |interface_id, packet| {
                    for state in dhcp.iter_mut() {
                        if let Some(event) = state.process_packet(interface_id, packet, timestamp) {
                            dhcp_events.push(event);
                        }
                    }
                    if let Some(server) = dhcp_server.as_mut()
                        && let Some(reply) = server.process_packet(interface_id, packet)
                    {
                        dhcp_server_replies.push((server.dev, reply));
                    }
                });
        }
        for event in dhcp_events.drain(..) {
            self.handle_dhcp_event(event);
        }
        let mut dhcp_server_sent = false;
        for (dev, reply) in &dhcp_server_replies {
            dhcp_server_sent |= self.router.send_on_device(
                *dev,
                IpAddress::Ipv4(Ipv4Address::BROADCAST),
                reply,
                timestamp,
            );
        }
        dhcp_server_replies.clear();
        self.dhcp_events = dhcp_events;
        self.dhcp_server_replies = dhcp_server_replies;
        let dhcp_poll_next = self.poll_dhcp(timestamp);
        let socket_state_changed = self.poll_protocol(timestamp, sockets, udp_ingress);

        // Reap orphaned TCP sockets using the SocketSet already held by poll_until_idle().
        crate::orphan::reap_orphans(timestamp, sockets);

        self.router.dispatch(timestamp, sockets)
            || dhcp_poll_next
            || dhcp_server_sent
            || socket_state_changed
            || router_rx_pending
    }

    fn poll_protocol(
        &mut self,
        timestamp: Instant,
        sockets: &mut SocketSet,
        udp_ingress: &UdpIngress,
    ) -> bool {
        self.iface.poll_maintenance(timestamp);
        let mut changed = false;
        loop {
            match self.poll_ingress(timestamp, sockets, udp_ingress) {
                PollIngressSingleResult::None => break,
                PollIngressSingleResult::PacketProcessed => {}
                PollIngressSingleResult::SocketStateChanged => changed = true,
            }
        }
        while self.iface.poll_egress(timestamp, &mut self.router, sockets)
            == PollResult::SocketStateChanged
        {
            changed = true;
        }
        changed
    }

    fn poll_ingress(
        &mut self,
        timestamp: Instant,
        sockets: &mut SocketSet,
        udp_ingress: &UdpIngress,
    ) -> PollIngressSingleResult {
        // Only a packet already routed to loopback may use a local-prefix alias.
        // The protocol owner consumes exactly this next packet synchronously;
        // restore strict matching before returning or processing any egress.
        self.iface.set_any_ip(self.router.next_rx_is_loopback());
        self.router.begin_ingress();
        udp_ingress.begin();
        let result = self
            .iface
            .poll_ingress_single(timestamp, &mut self.router, sockets);
        self.iface.set_any_ip(false);
        udp_ingress.finish(sockets, self.router.take_ingress_context());
        result
    }

    pub fn next_poll_at(&mut self, sockets: &SocketSet) -> Option<Instant> {
        match (self.iface.poll_at(now(), sockets), self.next_dhcp_poll_at()) {
            (Some(interface), Some(dhcp)) => Some(core::cmp::min(interface, dhcp)),
            (Some(interface), None) => Some(interface),
            (None, Some(dhcp)) => Some(dhcp),
            (None, None) => None,
        }
    }

    fn next_dhcp_poll_at(&self) -> Option<Instant> {
        self.dhcp
            .iter()
            .filter(|state| state.phase != DhcpPhase::Bound || state.lease.is_some())
            .map(|state| state.retry_at)
            .min()
    }

    fn poll_dhcp(&mut self, timestamp: Instant) -> bool {
        let mut poll_next = false;
        for index in 0..self.dhcp.len() {
            let state = &mut self.dhcp[index];
            if state.lease.is_some_and(|lease| timestamp >= lease.expires)
                && let Some(event) = state.restart(timestamp)
            {
                self.handle_dhcp_event(event);
            }
            poll_next |= self.dhcp[index].poll_transmit(&mut self.router, timestamp);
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
                    None => info!("{ifname}: no usable DHCP router"),
                }
                for dns in &dns_servers {
                    info!("{ifname}: DHCP DNS {dns}");
                }
                let old_ipv4 = {
                    let Some(state) = self
                        .dhcp
                        .iter_mut()
                        .find(|state| state.interface_id == interface_id)
                    else {
                        return;
                    };
                    let old_ipv4 = state.address;
                    // Lease deadlines already advanced when processing the ACK.
                    // Reinstalling identical routes would reset ARP and drop queued traffic.
                    if old_ipv4 == Some(address) && state.gateway == router {
                        if state.dns_servers != dns_servers {
                            self.control.state.write().replace_lease_dns(
                                interface_id,
                                metric,
                                &dns_servers,
                            );
                            state.dns_servers = dns_servers;
                        }
                        return;
                    }
                    state.address = Some(address);
                    state.gateway = router;
                    state.dns_servers = dns_servers.clone();
                    old_ipv4
                };
                NetworkStateUpdate {
                    interface_id,
                    dev,
                    metric,
                    old_ipv4,
                    ipv4: Some(address),
                    gateway: router,
                    dns_servers,
                }
            }
            DhcpEvent::Deconfigured {
                interface_id,
                dev,
                ifname,
                metric,
            } => {
                let old_ipv4 = {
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
                    let old_ipv4 = state.address;
                    state.address = None;
                    state.gateway = None;
                    state.dns_servers.clear();
                    old_ipv4
                };
                NetworkStateUpdate {
                    interface_id,
                    dev,
                    metric,
                    old_ipv4,
                    ipv4: None,
                    gateway: None,
                    dns_servers: Vec::new(),
                }
            }
        };
        self.commit_network_state(update);
    }

    fn commit_network_state(&mut self, update: NetworkStateUpdate) {
        self.set_interface_ipv4(update.interface_id, update.old_ipv4, update.ipv4);
        let routes = self.router.ipv4_rules(
            update.dev,
            update.interface_id,
            update.metric,
            update.ipv4,
            update.gateway.map(IpAddress::Ipv4),
        );
        self.control.commit_interface_update(&update, routes);
        self.publish_dhcp_state();
    }

    fn publish_dhcp_state(&self) {
        self.control.dhcp_bootstrap.publish(self.dhcp_configured());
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

    fn set_interface_ipv4(
        &mut self,
        interface_id: InterfaceId,
        old_address: Option<Ipv4Cidr>,
        new_address: Option<Ipv4Cidr>,
    ) {
        // smoltcp sees a single address list for all router ports. Only
        // remove a CIDR when the last port using it releases the address.
        let removed = old_address.filter(|old| {
            !self
                .control
                .state
                .read()
                .interfaces
                .iter()
                .any(|other| other.id != interface_id && other.ipv4 == Some(*old))
        });
        self.iface.update_ip_addrs(|ip_addrs| {
            if let Some(old_address) = removed {
                ip_addrs.retain(|addr| *addr != IpCidr::Ipv4(old_address));
            }
            if let Some(new_address) = new_address {
                let new_address = IpCidr::Ipv4(new_address);
                if !ip_addrs.contains(&new_address) {
                    ip_addrs.push(new_address).unwrap();
                }
            }
        });
    }

    pub fn arp_entries(&self) -> Vec<ArpEntry> {
        self.router.arp_entries(now())
    }

    pub fn net_dev_stats(&self) -> Vec<NetDevStats> {
        self.router.net_dev_stats()
    }

    pub fn register_waker(&mut self, binding: DeviceBinding, waker: &Waker) {
        self.router.register_waker(binding, waker);
    }
}

enum DhcpEvent {
    Configured {
        interface_id: InterfaceId,
        dev: usize,
        ifname: String,
        metric: u32,
        address: Ipv4Cidr,
        router: Option<Ipv4Address>,
        dns_servers: Vec<Ipv4Address>,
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

fn is_unicast_ipv4(addr: Ipv4Address) -> bool {
    addr != Ipv4Address::UNSPECIFIED && addr != Ipv4Address::BROADCAST && !addr.is_multicast()
}

fn is_lease_host(subnet: Ipv4Cidr, addr: Ipv4Address) -> bool {
    is_unicast_ipv4(addr)
        && !addr.is_loopback()
        && subnet.contains_addr(&addr)
        && (subnet.prefix_len() >= 31 || addr != subnet.network().address())
        && Some(addr) != subnet.broadcast()
}

fn build_dhcp_packet(
    mac: EthernetAddress,
    transaction_id: u32,
    message_type: DhcpMessageType,
    requested_ip: Option<Ipv4Address>,
    server_identifier: Option<Ipv4Address>,
    src_addr: Ipv4Address,
    dst_addr: Ipv4Address,
) -> Vec<u8> {
    let dhcp_repr = DhcpRepr {
        message_type,
        transaction_id,
        secs: 0,
        client_hardware_address: mac,
        client_ip: src_addr,
        your_ip: Ipv4Address::UNSPECIFIED,
        server_ip: Ipv4Address::UNSPECIFIED,
        router: None,
        subnet_mask: None,
        relay_agent_ip: Ipv4Address::UNSPECIFIED,
        broadcast: false,
        requested_ip,
        client_identifier: Some(mac),
        server_identifier,
        parameter_request_list: Some(DHCP_PARAMETER_REQUEST_LIST),
        dns_servers: None,
        max_size: Some((STANDARD_MTU - DHCP_MAX_IPV4_HEADER_LEN - DHCP_UDP_HEADER_LEN) as u16),
        lease_duration: None,
        renew_duration: None,
        rebind_duration: None,
        additional_options: &[],
    };
    let udp_repr = UdpRepr {
        src_port: DHCP_CLIENT_PORT,
        dst_port: DHCP_SERVER_PORT,
    };
    let ipv4_repr = Ipv4Repr {
        src_addr,
        dst_addr,
        next_header: IpProtocol::Udp,
        payload_len: udp_repr.header_len() + dhcp_repr.buffer_len(),
        hop_limit: 64,
    };

    let mut buffer = vec![0; ipv4_repr.buffer_len() + ipv4_repr.payload_len];
    let checksum_caps = ChecksumCapabilities::default();
    let mut ipv4_packet = Ipv4Packet::new_unchecked(&mut buffer);
    ipv4_repr.emit(&mut ipv4_packet, &checksum_caps);
    let mut udp_packet = UdpPacket::new_unchecked(ipv4_packet.payload_mut());
    udp_repr.emit(
        &mut udp_packet,
        &IpAddress::Ipv4(ipv4_repr.src_addr),
        &IpAddress::Ipv4(ipv4_repr.dst_addr),
        dhcp_repr.buffer_len(),
        |payload| {
            dhcp_repr
                .emit(&mut DhcpPacket::new_unchecked(payload))
                .expect("failed to emit DHCP packet")
        },
        &checksum_caps,
    );

    buffer
}

#[cfg(test)]
mod tests {
    use alloc::{boxed::Box, sync::Arc, vec::Vec};

    use smoltcp::wire::EthernetAddress;

    use super::*;
    use crate::{device::LoopbackDevice, router::RouteTable};

    fn station_service(dns: Vec<DnsServerEntry>) -> (Service, usize, InterfaceId) {
        let routes = Arc::new(ax_sync::RawSpinRwLock::new_initialized(RouteTable::new()));
        let mut router = Router::new(routes.clone());
        let id = InterfaceId::new(2);
        let dev = router.add_device(id, Box::new(crate::router::RetryDevice));
        let control = Arc::new(NetControl::new(Vec::new(), routes, dns));
        let service = Service::new(router, control);
        service.control.add_interface(NetInterface {
            tun: None,
            id,
            name: "wlan0".into(),
            kind: InterfaceKind::Ethernet,
            mac: None,
            ipv4: None,
            gateway: None,
            mtu: STANDARD_MTU,
            metric: 100,
            flags: InterfaceFlags::UP,
        });
        (service, dev, id)
    }

    #[test]
    fn station_disconnect_retires_blocked_broadcast_once() {
        use smoltcp::phy::{Device as _, TxToken as _};

        let (mut service, dev, _) = station_service(Vec::new());
        let mac = EthernetAddress([2, 0, 0, 0, 0, 1]);
        service.register_station(dev, StationIpv4::Dhcp(mac));
        service.reconfigure_as_sta(dev);
        let (_, _, packet) = service.dhcp[0].poll_packet(Instant::ZERO).unwrap();
        let mut sockets = SocketSet::new(vec![]);
        service
            .router
            .transmit(Instant::ZERO)
            .unwrap()
            .consume(packet.len(), |dst| dst.copy_from_slice(&packet));
        assert!(!service.router.dispatch(Instant::ZERO, &mut sockets));
        assert_eq!(service.net_dev_stats()[0].tx_dropped, 0);
        service.reconfigure_as_disconnected(dev);
        assert_eq!(service.net_dev_stats()[0].tx_dropped, 1);
        service.reconfigure_as_sta(dev);
        service.reconfigure_as_disconnected(dev);
        assert_eq!(service.net_dev_stats()[0].tx_dropped, 1);
    }

    #[test]
    fn station_role_changes_preserve_shared_addresses_and_static_dns() {
        let fixed = Ipv4Address::new(10, 0, 0, 1);
        let leased = Ipv4Address::new(10, 1, 2, 1);
        let (mut service, dev, id) = station_service(vec![DnsServerEntry {
            server: fixed,
            interface_id: InterfaceId::new(2),
            metric: 100,
            source: DnsSource::Static,
        }]);
        service.register_station(dev, StationIpv4::Dhcp(EthernetAddress([2, 0, 0, 0, 0, 1])));
        service.reconfigure_as_sta(dev);
        // Independent networks can assign the same local CIDR. Removing
        // the lease must leave it usable until the last owner releases it.
        let wired = InterfaceId::new(3);
        let address = Ipv4Address::new(10, 1, 2, 3);
        service
            .router
            .add_device(wired, Box::new(LoopbackDevice::new()));
        service.control.add_interface(NetInterface {
            id: wired,
            name: "eth0".into(),
            ..service.interface_for_dev(dev).unwrap()
        });
        service.configure_static_ipv4(wired, address, 24).unwrap();
        for as_ap in [false, true] {
            let lease = |dns| DhcpEvent::Configured {
                interface_id: id,
                dev,
                ifname: "wlan0".into(),
                metric: 100,
                address: Ipv4Cidr::new(address, 24),
                router: Some(leased),
                dns_servers: vec![dns],
            };
            service.handle_dhcp_event(lease(Ipv4Address::new(10, 1, 2, 2)));
            let manual = Ipv4Cidr::new(Ipv4Address::new(198, 51, 100, 0), 24);
            service.add_route(id, manual, Some(leased)).unwrap();
            service.handle_dhcp_event(lease(leased));
            service.del_route(id, manual, Some(leased)).unwrap();
            assert_eq!(service.control.dns_servers(), [fixed, leased]);
            if as_ap {
                service.reconfigure_as_ap(dev, Ipv4Address::new(192, 168, 1, 1), 24, None);
            } else {
                service.reconfigure_as_disconnected(dev);
            }
            assert_eq!(service.control.dns_servers(), [fixed]);
            assert!(!service.dhcp_enabled());
            assert!(service.iface.has_ip_addr(address));
            service.reconfigure_as_sta(dev);
            let pending = service.interface_for_dev(dev).unwrap();
            assert_eq!((pending.ipv4, pending.gateway), (None, None));
            assert!(service.dhcp_enabled());
            assert_eq!(service.control.dns_servers(), [fixed]);
        }
        service.remove_static_ipv4(wired, address, 24).unwrap();
        assert!(!service.iface.has_ip_addr(address));
    }

    #[test]
    fn station_reconnect_restores_static_and_disabled_policies_without_a_lease() {
        let (mut service, dev, id) = station_service(Vec::new());
        let cidr = Ipv4Cidr::new(Ipv4Address::new(10, 1, 2, 3), 24);
        let gateway = Some(Ipv4Address::new(10, 1, 2, 1));
        service.register_station(dev, StationIpv4::Static(cidr, gateway));
        for _ in 0..2 {
            service.reconfigure_as_sta(dev);
            let live = service.interface_for_dev(dev).unwrap();
            assert_eq!((live.ipv4, live.gateway), (Some(cidr), gateway));
            assert!(!service.dhcp_enabled());
            service.reconfigure_as_disconnected(dev);
            let offline = service.interface_for_dev(dev).unwrap();
            assert_eq!((offline.ipv4, offline.gateway), (None, None));
        }
        service.reconfigure_as_sta(dev);
        service.remove_static_ipv4(id, cidr.address(), 24).unwrap();
        service.reconfigure_as_sta(dev);
        assert!(!service.dhcp_enabled());
        assert_eq!(service.interface_for_dev(dev).unwrap().ipv4, None);
    }

    #[test]
    fn dhcp_configured_is_true_once_any_interface_has_address() {
        let routes = Arc::new(ax_sync::RawSpinRwLock::new_initialized(RouteTable::new()));
        let mut router = Router::new(routes.clone());
        let dev0 = router.add_device(InterfaceId::new(2), Box::new(LoopbackDevice::new()));
        let dev1 = router.add_device(InterfaceId::new(3), Box::new(LoopbackDevice::new()));
        let control = Arc::new(NetControl::new(Vec::new(), routes, Vec::new()));
        let mut service = Service::new(router, control);

        service.enable_dhcp(
            InterfaceId::new(2),
            dev0,
            "eth0".into(),
            EthernetAddress([0x02, 0, 0, 0, 0, 1]),
            100,
        );
        service.enable_dhcp(
            InterfaceId::new(3),
            dev1,
            "eth1".into(),
            EthernetAddress([0x02, 0, 0, 0, 0, 2]),
            100,
        );
        assert!(!service.dhcp_configured());

        service.dhcp[1].address = Some(Ipv4Cidr::new(Ipv4Address::new(192, 0, 2, 10), 24));
        assert!(service.dhcp_configured());
    }

    fn set_router_option(ack: &mut [u8], router: Option<Ipv4Address>) {
        let mut ipv4 = Ipv4Packet::new_checked(ack).unwrap();
        let src = ipv4.src_addr().into();
        let dst = ipv4.dst_addr().into();
        let mut udp = UdpPacket::new_checked(ipv4.payload_mut()).unwrap();
        let original = udp.payload_mut().to_vec();
        let packet = DhcpPacket::new_checked(&original).unwrap();
        let mut reply = DhcpRepr::parse(&packet).unwrap();
        reply.router = router;
        udp.payload_mut().fill(0);
        reply
            .emit(&mut DhcpPacket::new_unchecked(udp.payload_mut()))
            .unwrap();
        udp.fill_checksum(&src, &dst);
    }

    #[test]
    fn dhcp_deadlines_drive_discovery_renewal_rebinding_and_expiry() {
        let routes = Arc::new(ax_sync::RawSpinRwLock::new_initialized(RouteTable::new()));
        let mut router = Router::new(routes.clone());
        let dev = router.add_device(InterfaceId::new(2), Box::new(crate::router::RetryDevice));
        let control = Arc::new(NetControl::new(Vec::new(), routes, Vec::new()));
        let mut service = Service::new(router, control);

        service.enable_dhcp(
            InterfaceId::new(2),
            dev,
            "eth0".into(),
            EthernetAddress([0x02, 0, 0, 0, 0, 1]),
            100,
        );
        let retry_at = service.dhcp[0].retry_at;
        assert_eq!(service.next_dhcp_poll_at(), Some(retry_at));

        let id = InterfaceId::new(2);
        service.control.add_interface(NetInterface {
            tun: None,
            id,
            name: "eth0".into(),
            kind: InterfaceKind::Ethernet,
            mac: None,
            ipv4: None,
            gateway: None,
            mtu: STANDARD_MTU,
            metric: 100,
            flags: InterfaceFlags::UP,
        });
        let server_ip = Ipv4Address::new(192, 0, 2, 1);
        let ip = Ipv4Address::new(192, 0, 2, 10);
        let mut server =
            DhcpServer::new(dev, id, server_ip, ip, Ipv4Address::new(255, 255, 255, 0));
        let at = |seconds| retry_at + SmolDuration::from_secs(seconds);
        let mut exchange = |state: &mut DhcpState, t| {
            let (_, _, packet) = state.poll_packet(t).unwrap();
            let reply = server.process_packet(id, &packet).unwrap();
            state.process_packet(id, &reply, t)
        };
        assert!(exchange(&mut service.dhcp[0], at(0)).is_none());
        let ack = exchange(&mut service.dhcp[0], at(0)).unwrap();
        service.handle_dhcp_event(ack);
        assert!(service.dhcp_configured());
        assert_eq!(service.control.default_routes().len(), 1);
        assert!(service.iface.has_ip_addr(ip));
        assert_eq!(service.next_dhcp_poll_at(), Some(at(43200)));
        assert!(service.dhcp[0].poll_packet(at(43199)).is_none());
        let manual = Ipv4Cidr::new(Ipv4Address::new(198, 51, 100, 0), 24);
        service.add_route(id, manual, Some(server_ip)).unwrap();

        let (_, hop, request) = service.dhcp[0].poll_packet(at(43200)).unwrap();
        assert_eq!(hop, IpAddress::Ipv4(server_ip));
        let parsed = parse_dhcp_packet(&request).unwrap();
        assert_eq!(parsed.src_addr, ip);
        assert_eq!(parsed.message_type, DhcpMessageType::Request);
        assert_eq!(parsed.server_identifier, None);
        let reply = server.process_packet(id, &request).unwrap();
        // A refused retransmission must not invalidate the first request.
        assert_eq!(service.next_dhcp_poll_at(), Some(at(59400)));
        assert!(!service.poll_dhcp(at(59400)));
        assert_eq!(service.next_dhcp_poll_at(), Some(at(59401)));
        let renewed = service.dhcp[0]
            .process_packet(id, &reply, at(59401))
            .unwrap();
        service.handle_dhcp_event(renewed);
        service
            .del_route(id, manual, Some(server_ip))
            .expect("an unchanged renewal must preserve manual routes");
        assert_eq!(service.next_dhcp_poll_at(), Some(at(86400)));
        let (_, hop, _) = service.dhcp[0].poll_packet(at(86400)).unwrap();
        assert_eq!(hop, IpAddress::Ipv4(server_ip));
        // The second local backoff would extend past T2.
        assert!(!service.poll_dhcp(at(118798)));
        assert!(!service.poll_dhcp(at(118799)));
        assert_eq!(service.next_dhcp_poll_at(), Some(at(118800)));
        let (_, hop, packet) = service.dhcp[0].poll_packet(at(118800)).unwrap();
        assert_eq!(hop, IpAddress::Ipv4(Ipv4Address::BROADCAST));
        assert_eq!(parse_dhcp_packet(&packet).unwrap().src_addr, ip);
        assert!(
            service.dhcp[0]
                .process_packet(id, &reply, at(118801))
                .is_none()
        );
        service.poll_dhcp(at(129600));
        assert!(!service.dhcp_configured());
        assert!(!service.iface.has_ip_addr(ip));
        assert!(service.control.default_routes().is_empty());
        assert_eq!(service.interface_for_dev(dev).unwrap().ipv4, None);
        assert_eq!(service.dhcp[0].phase, DhcpPhase::Discovering);
        assert_eq!(service.next_dhcp_poll_at(), Some(at(129601)));

        // The old server offers an address but stops answering requests.
        let after_expiry = |seconds: u64| at(129601 + seconds);
        let client = &mut service.dhcp[0];
        let (_, _, discover) = client.poll_packet(after_expiry(0)).unwrap();
        let offer = server.process_packet(id, &discover).unwrap();
        assert!(client.process_packet(id, &offer, after_expiry(0)).is_none());
        let (_, _, first) = client.poll_packet(after_expiry(0)).unwrap();
        let delayed_ack = server.process_packet(id, &first).unwrap();
        for seconds in [1, 3, 7] {
            let (_, _, packet) = client.poll_packet(after_expiry(seconds)).unwrap();
            let request = parse_dhcp_packet(&packet).unwrap();
            assert_eq!(request.message_type, DhcpMessageType::Request);
            assert_eq!(request.server_identifier, Some(server_ip));
        }
        assert!(client.poll_packet(after_expiry(14)).is_none());
        let t = after_expiry(15);
        let (_, _, packet) = client.poll_packet(t).unwrap();
        let discover = parse_dhcp_packet(&packet).unwrap();
        assert_eq!(discover.message_type, DhcpMessageType::Discover);
        assert_eq!(discover.server_identifier, None);
        assert_ne!(
            discover.transaction_id,
            parse_dhcp_packet(&delayed_ack).unwrap().transaction_id
        );

        let replacement_ip = Ipv4Address::new(192, 0, 2, 20);
        let gateway = Ipv4Address::new(192, 0, 2, 2);
        let mut replacement = DhcpServer::new(dev, id, gateway, replacement_ip, server.subnet_mask);
        // An unusable first offer must not monopolize the request window.
        // The same .20 is a network address under /30 but a host under /24.
        let mut invalid = DhcpServer::new(dev, id, server_ip, replacement_ip, mask_from_prefix(30));
        let offer = invalid.process_packet(id, &packet).unwrap();
        let retry = client.retry_at;
        assert!(client.process_packet(id, &offer, t).is_none());
        assert_eq!(client.phase, DhcpPhase::Discovering);
        assert_eq!(client.retry_at, retry);
        let offer = replacement.process_packet(id, &packet).unwrap();
        assert!(client.process_packet(id, &offer, t).is_none());
        // The local queue refuses the first request for this new address.
        assert!(!client.poll_transmit(&mut service.router, t));
        assert!(client.poll_packet(t).is_none());
        let accepted = after_expiry(16);
        let (_, _, packet) = client.poll_packet(accepted).unwrap();
        assert_eq!(
            parse_dhcp_packet(&packet).unwrap().server_identifier,
            Some(gateway)
        );
        assert!(client.process_packet(id, &delayed_ack, accepted).is_none());
        let reply = replacement.process_packet(id, &packet).unwrap();
        // A later refusal must preserve the accepted request and its clock.
        assert!(!client.poll_transmit(&mut service.router, after_expiry(18)));
        assert!(client.poll_packet(after_expiry(19)).is_none());
        let configured = client.process_packet(id, &reply, after_expiry(19)).unwrap();
        service.handle_dhcp_event(configured);
        assert!(service.iface.has_ip_addr(replacement_ip));
        assert!(!service.iface.has_ip_addr(ip));
        assert_eq!(
            service.interface_for_dev(dev).unwrap().gateway,
            Some(gateway)
        );
        assert_eq!(service.next_dhcp_poll_at(), Some(after_expiry(16 + 43200)));

        // Two local TX refusals must not start the lease clock or consume
        // the hours-long wait for a reply from the replacement server.
        let renewal = |delta: u64| after_expiry(16 + 43200 + delta);
        for (attempt, next) in [(0, 1), (1, 3)] {
            assert!(!service.poll_dhcp(renewal(attempt)));
            assert_eq!(service.next_dhcp_poll_at(), Some(renewal(next)));
            assert!(service.iface.has_ip_addr(replacement_ip));
        }
        let client = &mut service.dhcp[0];
        let (_, hop, request) = client.poll_packet(renewal(3)).unwrap();
        assert_eq!(hop, IpAddress::Ipv4(gateway));
        let ack = replacement.process_packet(id, &request).unwrap();
        let renewed = client.process_packet(id, &ack, renewal(4)).unwrap();
        service.handle_dhcp_event(renewed);
        assert_eq!(service.next_dhcp_poll_at(), Some(renewal(3 + 43200)));

        // Renew without a router option. The old gateway (.2) remains on
        // link for .20/27, but the following .20/28 lease excludes it.
        for (prefix, expected) in [(27, Some(gateway)), (28, None)] {
            let t = service.next_dhcp_poll_at().unwrap();
            let client = &mut service.dhcp[0];
            let (_, hop, request) = client.poll_packet(t).unwrap();
            assert_eq!(hop, IpAddress::Ipv4(gateway));
            replacement.subnet_mask = mask_from_prefix(prefix);
            let mut ack = replacement.process_packet(id, &request).unwrap();
            set_router_option(&mut ack, None);
            let renewed = client.process_packet(id, &ack, t).unwrap();
            service.handle_dhcp_event(renewed);
            let interface = service.interface_for_dev(dev).unwrap();
            assert_eq!(interface.ipv4, Some(Ipv4Cidr::new(replacement_ip, prefix)));
            assert_eq!(interface.gateway, expected);
            assert_eq!(
                service.control.default_routes().len(),
                usize::from(expected.is_some())
            );
        }

        // With the server now off link and no gateway, wait for broadcast
        // rebinding instead of trying to reach it through the stale route.
        let client = &mut service.dhcp[0];
        let lease = client.lease.unwrap();
        assert!(client.poll_packet(lease.renew).is_none());
        let (_, hop, request) = client.poll_packet(lease.rebind).unwrap();
        assert_eq!(hop, IpAddress::Ipv4(Ipv4Address::BROADCAST));
        let new_gateway = Ipv4Address::new(192, 0, 2, 17);
        let mut local = DhcpServer::new(dev, id, new_gateway, replacement_ip, mask_from_prefix(28));
        let ack = local.process_packet(id, &request).unwrap();
        let rebound = client.process_packet(id, &ack, lease.rebind).unwrap();
        service.handle_dhcp_event(rebound);
        let routes = service.control.default_routes();
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].via, Some(IpAddress::Ipv4(new_gateway)));

        // A narrower prefix can turn the leased .20 into a network
        // address. A later valid ACK for the same request must still work.
        let client = &mut service.dhcp[0];
        let lease = client.lease.unwrap();
        let (_, _, request) = client.poll_packet(lease.renew).unwrap();
        let retry = client.retry_at;
        local.subnet_mask = mask_from_prefix(30);
        let ack = local.process_packet(id, &request).unwrap();
        assert!(client.process_packet(id, &ack, lease.renew).is_none());
        assert_eq!(client.phase, DhcpPhase::Renewing);
        assert_eq!(client.retry_at, retry);
        assert_eq!(client.lease.unwrap().expires, lease.expires);
        local.subnet_mask = mask_from_prefix(28);
        let ack = local.process_packet(id, &request).unwrap();
        let renewed = client.process_packet(id, &ack, lease.renew).unwrap();
        service.handle_dhcp_event(renewed);

        // A relay can deliver a renewal with an unusable router option.
        // The lease stays live and the next valid ACK restores one route.
        for router in [
            gateway,
            replacement_ip,
            Ipv4Address::new(192, 0, 2, 16),
            Ipv4Address::new(192, 0, 2, 31),
            new_gateway,
        ] {
            let t = service.next_dhcp_poll_at().unwrap();
            let client = &mut service.dhcp[0];
            let (_, hop, request) = client.poll_packet(t).unwrap();
            assert_eq!(hop, IpAddress::Ipv4(new_gateway));
            let mut ack = local.process_packet(id, &request).unwrap();
            set_router_option(&mut ack, Some(router));
            let renewed = client.process_packet(id, &ack, t).unwrap();
            service.handle_dhcp_event(renewed);
            let expected = (router == new_gateway).then_some(new_gateway);
            assert!(service.iface.has_ip_addr(replacement_ip));
            assert_eq!(service.interface_for_dev(dev).unwrap().gateway, expected);
            assert_eq!(
                service.control.default_routes().len(),
                usize::from(expected.is_some())
            );
        }
    }

    #[test]
    fn interface_address_table_handles_loopback_and_two_ethernet_addresses() {
        let routes = Arc::new(ax_sync::RawSpinRwLock::new_initialized(RouteTable::new()));
        let router = Router::new(routes.clone());
        let control = Arc::new(NetControl::new(Vec::new(), routes, Vec::new()));
        let mut service = Service::new(router, control);

        let lo = Ipv4Cidr::new(Ipv4Address::new(127, 0, 0, 1), 8);
        let eth0 = Ipv4Cidr::new(Ipv4Address::new(10, 0, 2, 15), 24);
        let eth1 = Ipv4Cidr::new(Ipv4Address::new(10, 0, 3, 15), 24);
        for (id, kind, address) in [
            (InterfaceId::LOOPBACK, InterfaceKind::Loopback, lo),
            (InterfaceId::new(2), InterfaceKind::Ethernet, eth0),
            (InterfaceId::new(3), InterfaceKind::Ethernet, eth1),
        ] {
            service.control.add_interface(NetInterface {
                tun: None,
                id,
                name: format!("if{}", id.get()),
                kind,
                mac: None,
                ipv4: Some(address),
                gateway: None,
                mtu: STANDARD_MTU,
                metric: 0,
                flags: InterfaceFlags::UP,
            });
        }
        let endpoint = |address| IpListenEndpoint {
            addr: Some(IpAddress::Ipv4(address)),
            port: 12345,
        };
        let alias = endpoint(Ipv4Address::new(127, 0, 0, 53));
        assert_eq!(
            service.control.local_binding_for(&alias).unwrap().bound_if,
            Some(InterfaceId::LOOPBACK)
        );
        assert_eq!(
            service
                .control
                .local_binding_for(&endpoint(eth0.address()))
                .unwrap()
                .bound_if,
            Some(InterfaceId::new(2))
        );
        assert!(
            service
                .control
                .local_binding_for(&endpoint(Ipv4Address::new(10, 0, 2, 99)))
                .is_err()
        );
        assert!(
            service
                .control
                .local_binding_for(&endpoint(Ipv4Address::new(128, 0, 0, 53)))
                .is_err()
        );
        {
            let mut state = service.control.state.write();
            state.interfaces[0].ipv4 = Some(Ipv4Cidr::new(lo.address(), 32));
        }
        assert!(service.control.local_binding_for(&alias).is_err());
        {
            let mut state = service.control.state.write();
            state.interfaces[0].ipv4 = Some(lo);
            state.interfaces[0].flags.remove(InterfaceFlags::UP);
        }
        assert!(service.control.local_binding_for(&alias).is_err());
        // Preserve exact-address binding independently of prefix eligibility.
        assert!(
            service
                .control
                .local_binding_for(&endpoint(lo.address()))
                .is_ok()
        );

        service.iface.update_ip_addrs(|ip_addrs| {
            ip_addrs.push(lo.into()).unwrap();
        });
        service.set_interface_ipv4(InterfaceId::new(2), None, Some(eth0));
        service.set_interface_ipv4(InterfaceId::new(3), None, Some(eth1));

        assert!(service.iface.ip_addrs().contains(&IpCidr::Ipv4(lo)));
        assert!(service.iface.ip_addrs().contains(&IpCidr::Ipv4(eth0)));
        assert!(service.iface.ip_addrs().contains(&IpCidr::Ipv4(eth1)));
    }
}
