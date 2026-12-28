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

use ax_hal::time::{NANOS_PER_MICROS, monotonic_time_nanos, wall_time_nanos};
use ax_sync::RawSpinRwLock;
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
            state: RawSpinRwLock::new(ControlState { interfaces, dns }),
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
            .or_else(|| {
                // Local destinations ignore the device binding: when `dst_addr`
                // is one of the host's own addresses it matches its self-route
                // (rules whose `src` equals the destination address, e.g. the
                // /32 rule added for each interface address), so a socket bound
                // to 127.0.0.1 can still resolve 10.0.2.15 and vice versa.
                // Rule sources are always local interface addresses, so this
                // fallback can never match a remote destination.
                routes
                    .select_route_for_source(dst_addr, dst_addr)
                    .filter(|route| {
                        // The fallback obeys the same reachability rule as the
                        // primary path: a self-route on a DOWN interface is not
                        // usable.  Filtering here keeps the debug_asserts below
                        // true invariants instead of letting them crash when a
                        // lookup would otherwise route through a down interface.
                        state
                            .interfaces
                            .iter()
                            .find(|interface| interface.id == route.interface_id)
                            .is_some_and(|interface| {
                                interface.flags.contains(InterfaceFlags::UP)
                            })
                    })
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
        state.dns.retain(|entry| {
            entry.interface_id != update.interface_id || entry.source != update.dns_source
        });
        state.dns.extend(
            update
                .dns_servers
                .iter()
                .copied()
                .map(|server| DnsServerEntry {
                    server,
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

pub struct Service {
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
    dns_source: DnsSource,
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
}

const DHCP_PARAMETER_REQUEST_LIST: &[u8] = &[1, 3, 6, 42];
const DHCP_MAX_RETRY_SHIFT: usize = 4;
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
                let prefix_len = IpAddress::Ipv4(subnet_mask).prefix_len()?;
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

    fn poll_packet(&mut self, timestamp: Instant) -> Option<(usize, IpAddress, Vec<u8>)> {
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
        self.retry_at = timestamp + SmolDuration::from_secs(retry_delay_secs as u64);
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
            ),
        ))
    }

    fn reset(&mut self, timestamp: Instant) {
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
    pub fn new(mut router: Router, control: Arc<NetControl>) -> Self {
        let config = smoltcp::iface::Config::new(HardwareAddress::Ip);
        let iface = Interface::new(config, &mut router, now());

        Self {
            iface,
            router,
            control,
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
        Self::set_interface_ipv4(
            &mut self.iface,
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

        self.dhcp.retain(|state| state.dev != dev);
        self.commit_network_state(NetworkStateUpdate {
            interface_id,
            dev,
            metric: interface.metric,
            old_ipv4: interface.ipv4,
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

        self.dhcp.retain(|state| state.dev != dev);
        self.commit_network_state(NetworkStateUpdate {
            interface_id,
            dev,
            metric: interface.metric,
            old_ipv4: interface.ipv4,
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
        server_ip: Ipv4Address,
        prefix_len: u8,
        client_ip: Option<Ipv4Address>,
    ) {
        let Some(interface) = self.interface_for_dev(dev) else {
            warn!("dev {dev}: cannot reconfigure AP for unknown device");
            return;
        };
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
            dns_source: DnsSource::Static,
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

    /// Reconfigures one wireless device as STA and restarts DHCP on it.
    pub fn reconfigure_as_sta(&mut self, dev: usize, mac: EthernetAddress) {
        let Some(interface) = self.interface_for_dev(dev) else {
            warn!("dev {dev}: cannot reconfigure STA for unknown device");
            return;
        };
        if self.dhcp_server.as_ref().is_some_and(|s| s.dev == dev) {
            self.dhcp_server = None;
        }
        self.dhcp.retain(|state| state.dev != dev);
        self.commit_network_state(NetworkStateUpdate {
            interface_id: interface.id,
            dev,
            metric: interface.metric,
            old_ipv4: interface.ipv4,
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
        if self
            .dhcp_server
            .as_ref()
            .is_some_and(|server| server.dev == dev)
        {
            self.dhcp_server = None;
        }
        self.dhcp.retain(|state| state.dev != dev);
        self.commit_network_state(NetworkStateUpdate {
            interface_id: interface.id,
            dev,
            metric: interface.metric,
            old_ipv4: interface.ipv4,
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
        let socket_state_changed = self.poll_protocol(timestamp, sockets, udp_ingress);
        let dhcp_poll_next = self.poll_dhcp(timestamp);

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
            .filter(|state| state.phase != DhcpPhase::Bound)
            .map(|state| state.retry_at)
            .min()
    }

    fn poll_dhcp(&mut self, timestamp: Instant) -> bool {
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
                let old_ipv4 = {
                    let Some(state) = self
                        .dhcp
                        .iter_mut()
                        .find(|state| state.interface_id == interface_id)
                    else {
                        return;
                    };
                    let old_ipv4 = state.address;
                    state.address = Some(address);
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
                    dns_source: DnsSource::Dhcp,
                    dns_servers: Vec::new(),
                }
            }
        };
        self.commit_network_state(update);
    }

    fn commit_network_state(&mut self, update: NetworkStateUpdate) {
        Self::set_interface_ipv4(&mut self.iface, update.old_ipv4, update.ipv4);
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
        iface: &mut Interface,
        old_address: Option<Ipv4Cidr>,
        new_address: Option<Ipv4Cidr>,
    ) {
        iface.update_ip_addrs(|ip_addrs| {
            if let Some(old_address) = old_address {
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

fn build_dhcp_packet(
    mac: EthernetAddress,
    transaction_id: u32,
    message_type: DhcpMessageType,
    requested_ip: Option<Ipv4Address>,
    server_identifier: Option<Ipv4Address>,
) -> Vec<u8> {
    let dhcp_repr = DhcpRepr {
        message_type,
        transaction_id,
        secs: 0,
        client_hardware_address: mac,
        client_ip: Ipv4Address::UNSPECIFIED,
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
        src_addr: Ipv4Address::UNSPECIFIED,
        dst_addr: Ipv4Address::BROADCAST,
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

    #[test]
    fn dhcp_configured_is_true_once_any_interface_has_address() {
        let routes = Arc::new(ax_sync::RawSpinRwLock::new(RouteTable::new()));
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

    #[test]
    fn dhcp_retry_deadline_drives_protocol_executor_until_bound() {
        let routes = Arc::new(ax_sync::RawSpinRwLock::new(RouteTable::new()));
        let mut router = Router::new(routes.clone());
        let dev = router.add_device(InterfaceId::new(2), Box::new(LoopbackDevice::new()));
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

        service.dhcp[0].phase = DhcpPhase::Bound;
        assert_eq!(service.next_dhcp_poll_at(), None);
    }

    #[test]
    fn interface_address_table_handles_loopback_and_two_ethernet_addresses() {
        let routes = Arc::new(ax_sync::RawSpinRwLock::new(RouteTable::new()));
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
        Service::set_interface_ipv4(&mut service.iface, None, Some(eth0));
        Service::set_interface_ipv4(&mut service.iface, None, Some(eth1));

        assert!(service.iface.ip_addrs().contains(&IpCidr::Ipv4(lo)));
        assert!(service.iface.ip_addrs().contains(&IpCidr::Ipv4(eth0)));
        assert!(service.iface.ip_addrs().contains(&IpCidr::Ipv4(eth1)));
    }
}
