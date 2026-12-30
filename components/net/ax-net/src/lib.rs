//! Unified network stack for TGOSKits systems.
//!
//! ax-net provides the socket-facing API used by kernels and syscall layers,
//! while delegating TCP/IP protocol mechanics to smoltcp. The crate exposes
//! TCP, UDP, raw IPv4/IPv6 sockets, Unix domain sockets, optional vsock, DNS,
//! DHCP helpers, readiness polling, and interface/control-plane queries.
//!
//! # Architecture
//!
//! The stack intentionally uses one smoltcp `Interface` and one global
//! `SocketSet`. Multiple physical or virtual devices are aggregated below that
//! protocol core by `router::Router`, which acts as a multi-device smoltcp
//! `Device`. This keeps socket ownership, port tables, listen queues, and
//! routing decisions centralized instead of duplicating socket state per NIC.
//!
//! # Execution Model
//!
//! A unique CPU-pinned protocol executor owns every smoltcp poll. Socket methods
//! publish generations with `request_poll()` and then rely on poll/waker
//! readiness; they never synchronously become a second protocol owner. Separate
//! CPU-pinned queue executors own hard-IRQ continuation, DMA reclaim/refill, and
//! bounded queue polling. Preallocated SPSC rings transfer move-only frame tokens
//! between those two ownership domains.
//!
//! # Main Modules
//!
//! - `service`: owns the smoltcp interface and control plane.
//! - `poll_runtime`: owns generation-based protocol scheduling.
//! - `observe`: owns the narrow observation ports the events are reported on.
//! - `queue_runtime`: owns IRQ affinity domains and queue executors.
//! - `router`: aggregates protocol ports, route lookup, and loopback.
//! - `socket`, `tcp`, `udp`, `raw`: POSIX-like IP socket surface.
//! - `listen_table`, `orphan`, `wrapper`: side tables around smoltcp sockets.
//! - `unix` and `vsock`: local transports outside the smoltcp IP path.

#![no_std]

#[macro_use]
extern crate log;
extern crate alloc;
#[cfg(all(test, not(target_os = "none")))]
extern crate ax_runtime as _;
#[cfg(test)]
extern crate std;

mod addr;
mod config;
mod consts;
mod device;
mod dhcp_server;
mod error;
mod general;
mod ip_tos;
mod listen_table;
mod observe;
/// Socket option types and the [`Configurable`](options::Configurable) trait.
pub mod options;
mod orphan;
mod poll_runtime;
mod queue_runtime;
#[cfg(feature = "irq-test")]
#[doc(hidden)]
pub use queue_runtime::irq_probe::QueueIrqProbe;
/// Raw socket implementation.
pub mod raw;
mod readiness;
mod router;
mod rx_meta;
mod service;
mod socket;
pub(crate) mod state;
/// TCP socket implementation.
pub mod tcp;
/// UDP socket implementation.
pub mod udp;
/// Unix domain socket implementation.
pub mod unix;
/// Physical NIC layer-2 uplink bridge for hypervisor guest NICs.
pub mod uplink;
/// Vsock socket implementation.
#[cfg(feature = "vsock")]
pub mod vsock;
mod wrapper;

use alloc::{
    borrow::ToOwned, boxed::Box, format, string::String, sync::Arc, task::Wake, vec, vec::Vec,
};
use core::{
    net::{IpAddr, Ipv4Addr},
    sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    time::Duration,
};

use ax_lazyinit::{LazyLock, OnceLock};
use ax_sync::Mutex;
use axpoll::IoEvents;
use axpoll_set::PollSet;
pub use error::{NetError, NetResult};
use rand_chacha::ChaCha20Rng;
use rand_core::{RngCore, SeedableRng};
pub use rd_net::{
    NetPollGroupId, NetRxMode, WifiLinkPolicy, WifiOperation, WifiStationInfo, WifiTransaction,
    Wpa2Pmk,
};
use smoltcp::{
    socket::dns::{self, GetQueryResultError, StartQueryError},
    wire::{DnsQueryType, EthernetAddress, IpAddress, Ipv4Address, Ipv4Cidr},
};

#[cfg(all(feature = "vsock", axtest))]
pub use self::device::VsockEventWorker;
#[cfg(feature = "vsock")]
pub use self::device::{VsockDevice, VsockDeviceInput, VsockDeviceList, VsockRuntimeError};
use self::{
    addr::mask_from_prefix,
    device::{EthernetDevice, LoopbackDevice},
    listen_table::ListenTable,
    poll_runtime::{ProtocolPollBudget, ProtocolPollRuntime},
    router::{RouteTable, Router, Rule, SharedRouteTable},
    service::{NetControl, NetInterface, Service},
    wrapper::SocketSetWrapper,
};
pub use self::{
    config::{
        DeviceBinding, InterfaceConfig, InterfaceFlags, InterfaceId, InterfaceInfo, InterfaceKind,
        InterfaceMatcher, Ipv4InterfaceConfig, NetworkConfig, RouteInfo, StaticIpConfig,
    },
    device::{
        ArpEntry, EthernetFramePort, EthernetFramePortList, NetDeviceError, NetDeviceResult,
        TunShared,
    },
    observe::{
        ProtoYieldObserver, ProtoYieldReason, ProtoYieldReport, install_proto_yield_observer,
        publish_proto_yield_gate,
    },
    queue_runtime::{
        NetQueueIdentity, NetQueueSnapshot, NetQueueStats, NetworkDeviceInput, NetworkQueueRuntime,
        NetworkRuntimeBuilder, NetworkRuntimeError, PinnedNetIrqAction, PinnedNetIrqError,
        PinnedNetIrqOutcome, PinnedNetIrqRegistrar, PinnedNetIrqRegistration,
        QueueBackpressureObserver, QueueBackpressureReason, QueueBackpressureReport,
        QueueBackpressureStage, QueuePollObserver, QueuePollOutcome, QueuePollReport,
        QueueRearmObserver, QueueRearmOutcome, QueueRearmReport, ResolvedNetIrqSource,
        RxPublishObserver, RxPublishReport, TxQueueDiscipline, TxSubmitObserver, TxSubmitReport,
        install_queue_backpressure_observer, install_queue_poll_observer,
        install_queue_rearm_observer, install_rx_publish_observer, install_tx_submit_observer,
        publish_queue_backpressure_gate, publish_queue_poll_gate, publish_queue_rearm_gate,
        publish_rx_publish_gate, publish_tx_submit_gate,
    },
    readiness::poll_socket_io,
    router::NetDevStats,
    socket::{
        CMsgData, ConnectStatus, IpCmsg, Ipv4SendPacketInfo, RecvFlags, RecvOptions,
        SendCredentials, SendFlags, SendOptions, Shutdown, Socket, SocketAddrEx, SocketCmsg,
        SocketOps, SocketWaitPolicy,
    },
};

static LISTEN_TABLE: LazyLock<ListenTable> = LazyLock::new(ListenTable::new);
static SOCKET_SET: LazyLock<SocketSetWrapper> = LazyLock::new(SocketSetWrapper::new);

static SERVICE: OnceLock<Mutex<Service>> = OnceLock::new();
static NET_CONTROL: OnceLock<Arc<NetControl>> = OnceLock::new();
static QUEUE_RUNTIME: OnceLock<Mutex<Option<NetworkQueueRuntime>>> = OnceLock::new();
static WIFI_INTERFACES: OnceLock<Vec<WifiInterfaceControl>> = OnceLock::new();
static WIFI_ENTROPY: OnceLock<Mutex<WifiEntropy>> = OnceLock::new();
static PROTOCOL_POLL: ProtocolPollRuntime = ProtocolPollRuntime::new();
static SHUTDOWN_STARTED: AtomicBool = AtomicBool::new(false);
static PROTOCOL_EXECUTOR: Mutex<Option<ax_task::thread::ThreadHandle>> = Mutex::new(None);
static PROTOCOL_AFFINITY_STATUS: AtomicU8 = AtomicU8::new(0);
type DeferredPollEntry = (Arc<PollSet>, IoEvents);
static DEFERRED_POLL_WAKE_PENDING: AtomicBool = AtomicBool::new(false);
static DEFERRED_POLL_WAKES: LazyLock<Mutex<Vec<DeferredPollEntry>>> =
    LazyLock::new(|| Mutex::new_initialized(Vec::new()));
struct WifiInterfaceControl {
    id: InterfaceId,
    ifname: alloc::string::String,
    device_index: usize,
    handle: queue_runtime::WifiRuntimeHandle,
    transaction: Mutex<()>,
}

struct WifiEntropy {
    generator: ChaCha20Rng,
}

impl WifiEntropy {
    fn from_seed(seed: [u8; 32]) -> Self {
        Self {
            generator: ChaCha20Rng::from_seed(seed),
        }
    }

    fn next_connection_entropy(&mut self) -> [u8; 32] {
        let mut entropy = [0; 32];
        self.generator.fill_bytes(&mut entropy);
        entropy
    }
}

/// Initialize the station random stream from a trusted hardware seed and
/// reserve the first connection nonce. An existing stream is never reset.
pub fn seed_wifi_entropy(seed: [u8; 32]) -> [u8; 32] {
    WIFI_ENTROPY
        .call_once(|| Mutex::new_initialized(WifiEntropy::from_seed(seed)))
        .lock()
        .next_connection_entropy()
}

/// Draw independent bytes from the station CSPRNG for one authentication step.
/// Returns an error if neither the platform nor the boot loader supplied entropy.
pub fn next_wifi_connection_entropy() -> NetResult<[u8; 32]> {
    if WIFI_ENTROPY.get().is_none() {
        let seed = ax_plat::boot::boot_entropy().ok_or(NetError::EntropyUnavailable)?;
        return Ok(seed_wifi_entropy(seed));
    }
    Ok(WIFI_ENTROPY
        .get()
        .expect("Wi-Fi entropy was initialized above")
        .lock()
        .next_connection_entropy())
}

pub(crate) struct DeferPollWake {
    pub(crate) poll: Arc<PollSet>,
    pub(crate) ready: IoEvents,
}

impl Wake for DeferPollWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        // smoltcp invokes socket wakers from the protocol executor after
        // updating readiness. The socket set may still be locked there, so
        // defer the actual PollSet wake to the protocol executor outer loop.
        defer_poll_wake(self.poll.clone(), self.ready);
    }
}

#[derive(Clone)]
pub(crate) struct ReadinessVersion(Arc<AtomicU64>);

impl ReadinessVersion {
    pub(crate) fn new() -> Self {
        Self(Arc::new(AtomicU64::new(0)))
    }

    pub(crate) fn publish(&self) {
        // The protocol state change happens before this release operation;
        // polling observes both through `current` before reporting readiness.
        self.0.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn current(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
}

pub(crate) struct SocketDeferPollWake {
    poll: Arc<PollSet>,
    ready: IoEvents,
    readiness_version: ReadinessVersion,
}

impl SocketDeferPollWake {
    pub(crate) fn new(
        poll: Arc<PollSet>,
        ready: IoEvents,
        readiness_version: ReadinessVersion,
    ) -> Self {
        Self {
            poll,
            ready,
            readiness_version,
        }
    }
}

impl Wake for SocketDeferPollWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.readiness_version.publish();
        defer_poll_wake(self.poll.clone(), self.ready);
    }
}

pub(crate) const fn receive_starts_next_edge(consumed: usize, remaining: usize) -> bool {
    consumed != 0 && remaining == 0
}

const DHCP_BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(2);

fn get_service() -> ax_sync::MutexGuard<'static, Service> {
    SERVICE
        .get()
        .expect("Network service not initialized")
        .lock()
}

pub(crate) fn get_control() -> &'static NetControl {
    NET_CONTROL
        .get()
        .expect("Network service not initialized")
        .as_ref()
}

fn map_driver_net_error(error: rd_net::NetError) -> NetError {
    match error {
        rd_net::NetError::DeviceNotPresent => NetError::NoSuchDevice,
        rd_net::NetError::NotSupported | rd_net::NetError::IrqUnavailable => {
            NetError::OperationNotSupported
        }
        rd_net::NetError::Retry => NetError::ResourceBusy,
        rd_net::NetError::NoMemory => NetError::NoMemory,
        rd_net::NetError::LinkDown => NetError::NoSuchDeviceOrAddress,
        rd_net::NetError::InvalidParts => NetError::InvalidData,
        rd_net::NetError::Stopped | rd_net::NetError::DmaShutdownUnconfirmed => NetError::BadState,
        rd_net::NetError::Other(_) => NetError::BackendIo,
    }
}

/// Atomically reconfigures one wireless interface through its fixed-CPU queue
/// owner, then commits the matching protocol-side IP/DHCP role.
///
/// The calling task only submits a bounded command and waits for completion. It
/// never gains access to the wireless control endpoint or SDIO/MMIO state.
pub fn reconfigure_wifi(ifname: &str, mut transaction: WifiTransaction) -> NetResult {
    let interface = WIFI_INTERFACES
        .get()
        .and_then(|interfaces| {
            interfaces
                .iter()
                .find(|interface| interface.ifname == ifname)
        })
        .ok_or(NetError::NoSuchDevice)?;

    // Keep firmware completion and the matching DHCP role change ordered
    // even if separate sockets commit configurations concurrently.
    let guard = interface.transaction.lock();
    let result = apply_wifi_transaction(interface, &mut transaction);
    drop(guard);
    // A link event could have arrived while the protocol worker could not
    // acquire this interface. Recheck after releasing the transaction lock.
    if interface.handle.has_link_update() {
        request_poll();
    }
    result
}

fn apply_wifi_transaction(
    interface: &WifiInterfaceControl,
    transaction: &mut WifiTransaction,
) -> NetResult {
    let ifname = &interface.ifname;
    if transaction.needs_connect_entropy() {
        transaction.provide_connect_entropy(next_wifi_connection_entropy()?);
        log::info!("[wifi] {ifname}: secure connection entropy prepared");
    }

    log::info!("[wifi] {ifname}: submitting control transaction");
    if let Err(error) = interface.handle.submit(transaction.clone()) {
        log::error!("[wifi] {ifname}: control transaction failed: {error:?}");
        if matches!(
            error,
            rd_net::NetError::LinkDown | rd_net::NetError::DmaShutdownUnconfirmed
        ) {
            get_service().reconfigure_as_disconnected(interface.device_index);
            request_poll();
        }
        return Err(map_driver_net_error(error));
    }
    log::info!("[wifi] {ifname}: control transaction complete");

    let mut service = get_service();
    match transaction.operation() {
        WifiOperation::Connect { .. } => {
            service.reconfigure_as_sta(interface.device_index);
        }
        WifiOperation::Disconnect => {
            service.reconfigure_as_disconnected(interface.device_index);
        }
        WifiOperation::StartOpenAccessPoint { .. } => {
            let policy = transaction.link_policy().ok_or(NetError::InvalidInput)?;
            service.reconfigure_as_ap(
                interface.device_index,
                Ipv4Address::from(policy.ip),
                policy.prefix_len,
                policy.dhcp_server_client_ip.map(Ipv4Address::from),
            );
        }
    }
    interface.handle.publish_link();
    drop(service);
    request_poll();
    Ok(())
}

#[cfg(test)]
mod wifi_entropy_tests {
    use alloc::boxed::Box;

    use super::{NetError, WifiEntropy, default_interface_name, map_driver_net_error};

    #[test]
    fn one_seed_produces_unique_entropy_for_each_connection() {
        let mut source = WifiEntropy::from_seed([0x5a; 32]);
        let first = source.next_connection_entropy();
        let second = source.next_connection_entropy();
        assert_ne!(first, second);
        assert_ne!(first, [0; 32]);
        assert_ne!(second, [0; 32]);
    }

    #[test]
    fn wifi_capability_preserves_the_driver_registered_interface_name() {
        assert_eq!(default_interface_name(0, "wlan0", true), "wlan0");
        assert_eq!(default_interface_name(0, "virtio-net", false), "eth0");
    }

    #[test]
    fn driver_io_failures_do_not_become_bad_user_addresses() {
        let driver_error = rd_net::NetError::Other(Box::new(ax_io::IoError::Io));
        assert_eq!(map_driver_net_error(driver_error), NetError::BackendIo);
    }

    #[test]
    fn missing_driver_device_maps_to_no_such_device() {
        assert_eq!(
            map_driver_net_error(rd_net::NetError::DeviceNotPresent),
            NetError::NoSuchDevice
        );
    }
}

/// Initializes the network subsystem by NIC devices.
///
/// # Panics
///
/// Panics if called more than once, or if the configuration contains invalid values.
pub fn init_network(
    mut queue_runtime: NetworkQueueRuntime,
    mut frame_ports: EthernetFramePortList,
    config: NetworkConfig,
) {
    if SERVICE.get().is_some() {
        panic!("init_network() called more than once");
    }

    info!("Initialize network subsystem...");

    validate_config(&config);

    let routes: SharedRouteTable =
        Arc::new(ax_sync::RawSpinRwLock::new_initialized(RouteTable::new()));
    let mut router = Router::new(routes.clone());
    let mut interfaces = Vec::new();
    let mut dns = Vec::new();

    let lo_ip = register_loopback(&mut router, &mut interfaces);

    if frame_ports.is_empty() {
        warn!("  No network device found!");
    }

    let mut used_configs = vec![false; config.interfaces.len()];
    let mut dhcp_ifaces = Vec::new();
    let mut eth_ips = Vec::new();
    let mut wifi_dhcp_servers = Vec::new();
    let mut wifi_interfaces = Vec::new();
    let mut station_policies = Vec::new();
    let mut published_interfaces = Vec::with_capacity(frame_ports.len());

    for (order, dev) in frame_ports.drain(..).enumerate() {
        info!("  use NIC {}: {:?}", order, dev.device_name());
        let wifi_capable = queue_runtime.wifi_handle(order).is_some();
        let default_name = default_interface_name(order, dev.device_name(), wifi_capable);
        let mac = EthernetAddress(dev.mac_address());
        let cfg_idx = find_interface_config(
            &config.interfaces,
            &mut used_configs,
            queue_runtime.discovery_order(order),
            mac,
            dev.device_name(),
        );
        let cfg = cfg_idx.map(|idx| &config.interfaces[idx]);
        let name = cfg.map_or(default_name, |cfg| cfg.name.clone());
        if interfaces.iter().any(|interface| interface.name == name) {
            panic!("interface name conflict: {}", name);
        }
        let id = InterfaceId::new((order as u32) + 2);
        published_interfaces.push(id);
        let metric = cfg.map_or(100, |cfg| cfg.metric);
        let (wifi_policy, offline) = match queue_runtime.initial_wifi_policy(order) {
            Some(queue_runtime::InitialWifiPolicy::AccessPoint(policy)) => (Some(policy), false),
            Some(queue_runtime::InitialWifiPolicy::Disconnected) => (None, true),
            None => (None, false),
        };
        let static_ip = cfg.and_then(|cfg| cfg.static_ip.as_ref());
        let ipv4 = static_ip
            .map(|cfg| Ipv4Cidr::new(Ipv4Address::from(cfg.ip.octets()), cfg.prefix_len))
            .or_else(|| {
                (cfg.is_none())
                    .then_some(wifi_policy)
                    .flatten()
                    .map(|policy| Ipv4Cidr::new(Ipv4Address::from(policy.ip), policy.prefix_len))
            });
        let gateway = static_ip.and_then(|cfg| {
            (!cfg.gateway.is_unspecified()).then(|| Ipv4Address::from(cfg.gateway.octets()))
        });
        let dhcp_enabled = !offline && cfg.map_or(wifi_policy.is_none(), |cfg| cfg.dhcp);
        let station = match ipv4 {
            Some(address) if static_ip.is_some() => service::StationIpv4::Static(address, gateway),
            _ if cfg.is_none_or(|cfg| cfg.dhcp) => service::StationIpv4::Dhcp(mac),
            _ => service::StationIpv4::Disabled,
        };
        let (ipv4, gateway) = if offline {
            (None, None)
        } else {
            (ipv4, gateway)
        };
        let eth_dev = router.add_device(
            id,
            Box::new(EthernetDevice::new(id, name.clone(), dev, ipv4)),
        );

        if let Some(handle) = queue_runtime.wifi_handle(order) {
            info!(
                "  Wi-Fi control for {name} is owned by CPU {}",
                handle.owner_cpu()
            );
            station_policies.push((eth_dev, station));
            wifi_interfaces.push(WifiInterfaceControl {
                id,
                ifname: name.clone(),
                // The router also owns loopback, which has no hardware queue.
                device_index: eth_dev,
                handle,
                transaction: Mutex::new_initialized(()),
            });
        }

        info!("{name}:");
        info!("  id:   {}", id.get());
        info!("  mac:  {}", mac);
        if let Some(ipv4) = ipv4 {
            router.set_ipv4_config(
                eth_dev,
                id,
                metric,
                Some(ipv4),
                gateway.map(IpAddress::Ipv4),
            );
            eth_ips.push(ipv4);
            info!("  mode: static");
            info!("  ip:   {}/{}", ipv4.address(), ipv4.prefix_len());
            if let Some(gateway) = gateway {
                info!("  gw:   {}", gateway);
            }
        } else if dhcp_enabled {
            dhcp_ifaces.push((id, eth_dev, name.clone(), mac, metric));
            info!("  mode: dhcp");
        } else {
            info!("  mode: none");
        }
        if cfg.is_none()
            && let Some(policy) = wifi_policy
            && let Some(client_ip) = policy.dhcp_server_client_ip
        {
            wifi_dhcp_servers.push((
                order,
                Ipv4Address::from(policy.ip),
                Ipv4Address::from(client_ip),
                mask_from_prefix(policy.prefix_len),
            ));
        }
        if let Some(cfg) = cfg {
            dns.extend(
                cfg.dns_servers
                    .iter()
                    .copied()
                    .map(|server| config::DnsServerEntry {
                        server: Ipv4Address::from(server.octets()),
                        interface_id: id,
                        metric,
                        source: config::DnsSource::Static,
                    }),
            );
        }
        interfaces.push(NetInterface {
            tun: None,
            id,
            name,
            kind: InterfaceKind::Ethernet,
            mac: Some(mac),
            ipv4,
            gateway,
            mtu: consts::STANDARD_MTU,
            metric,
            flags: InterfaceFlags::UP
                | InterfaceFlags::RUNNING
                | InterfaceFlags::BROADCAST
                | InterfaceFlags::MULTICAST,
        });
    }

    ensure_all_interface_configs_used(&config, &used_configs);

    add_default_dns_servers(&config, &mut dns);

    for name in router.device_names() {
        info!("Device: {}", name);
    }
    let control = Arc::new(NetControl::new(interfaces, routes, dns));
    let mut service = Service::new(router, control.clone());
    service.iface.update_ip_addrs(|ip_addrs| {
        ip_addrs.push(lo_ip.into()).unwrap();
        for ip in eth_ips {
            ip_addrs.push(ip.into()).unwrap();
        }
    });
    for (dev, policy) in station_policies {
        service.register_station(dev, policy);
    }
    for (id, dev, name, mac, metric) in dhcp_ifaces {
        service.enable_dhcp(id, dev, name, mac, metric);
    }
    for (dev, server_ip, client_ip, subnet_mask) in wifi_dhcp_servers {
        service.enable_dhcp_server(dev, server_ip, client_ip, subnet_mask);
    }
    let dhcp_enabled = service.dhcp_enabled();
    let protocol_owner_cpu = queue_runtime.protocol_owner_cpu();
    queue_runtime.bind_published_interfaces(published_interfaces);
    NET_CONTROL.call_once(|| control);
    SERVICE.call_once(|| Mutex::new_initialized(service));
    WIFI_INTERFACES.call_once(|| wifi_interfaces);
    QUEUE_RUNTIME.call_once(|| Mutex::new_initialized(Some(queue_runtime)));
    start_protocol_executor(protocol_owner_cpu);
    if dhcp_enabled {
        wait_for_dhcp_bootstrap();
    }
}

fn validate_config(config: &NetworkConfig) {
    for cfg in &config.interfaces {
        if cfg.name == "lo" {
            panic!("interface name 'lo' is reserved");
        }
        if cfg.dhcp && cfg.static_ip.is_some() {
            panic!(
                "interface {} has both DHCP and static IP configured",
                cfg.name
            );
        }
        if let Some(static_cfg) = &cfg.static_ip {
            if static_cfg.ip.is_unspecified() {
                panic!("Invalid static IP for {}: unspecified address", cfg.name);
            }
            if static_cfg.prefix_len > 32 {
                panic!("Invalid static IP for {}: prefix length > 32", cfg.name);
            }
        }
        for (i, dns) in cfg.dns_servers.iter().enumerate() {
            if dns.is_unspecified() {
                panic!(
                    "Invalid DNS server for {} at index {}: unspecified address",
                    cfg.name, i
                );
            }
        }
    }
    for (i, dns) in config.default_dns_servers.iter().enumerate() {
        if dns.is_unspecified() {
            panic!("Invalid DNS server at index {}: unspecified address", i);
        }
    }
}

fn register_loopback(router: &mut Router, interfaces: &mut Vec<NetInterface>) -> Ipv4Cidr {
    let lo_id = InterfaceId::LOOPBACK;
    let lo_dev = router.add_device(lo_id, Box::new(LoopbackDevice::new()));

    let lo_ip = Ipv4Cidr::new(Ipv4Address::new(127, 0, 0, 1), 8);
    router.add_rule(Rule::new(
        lo_ip.into(),
        None,
        lo_dev,
        lo_id,
        lo_ip.address().into(),
        0,
    ));
    interfaces.push(NetInterface {
        tun: None,
        id: lo_id,
        name: "lo".to_owned(),
        kind: InterfaceKind::Loopback,
        mac: None,
        ipv4: Some(lo_ip),
        gateway: None,
        mtu: consts::STANDARD_MTU,
        metric: 0,
        flags: InterfaceFlags::UP | InterfaceFlags::RUNNING | InterfaceFlags::LOOPBACK,
    });
    lo_ip
}

fn ensure_all_interface_configs_used(config: &NetworkConfig, used_configs: &[bool]) {
    for (i, used) in used_configs.iter().enumerate() {
        if !used {
            panic!(
                "interface config {} did not match any device",
                config.interfaces[i].name
            );
        }
    }
}

fn default_interface_name(order: usize, driver_name: &str, wifi_capable: bool) -> String {
    if wifi_capable {
        driver_name.into()
    } else {
        format!("eth{order}")
    }
}

fn add_default_dns_servers(config: &NetworkConfig, dns: &mut Vec<config::DnsServerEntry>) {
    dns.extend(
        config
            .default_dns_servers
            .iter()
            .copied()
            .map(|server| config::DnsServerEntry {
                server: Ipv4Address::from(server.octets()),
                interface_id: InterfaceId::LOOPBACK,
                metric: u32::MAX,
                source: config::DnsSource::Fallback,
            }),
    );
}

fn find_interface_config(
    configs: &[InterfaceConfig],
    used: &mut [bool],
    order: usize,
    mac: EthernetAddress,
    driver_name: &str,
) -> Option<usize> {
    let mut matched = None;
    for (idx, cfg) in configs.iter().enumerate() {
        if used[idx] {
            continue;
        }
        let is_match = match &cfg.match_by {
            InterfaceMatcher::ByOrder(expected) => *expected == order,
            InterfaceMatcher::ByMac(expected) => *expected == mac,
            InterfaceMatcher::ByDriverName(expected) => expected == driver_name,
        };
        if is_match {
            if matched.is_some() {
                panic!("multiple interface configs match device {}", driver_name);
            }
            matched = Some(idx);
        }
    }
    if let Some(idx) = matched {
        used[idx] = true;
    }
    matched
}

/// Init vsock subsystem by vsock devices.
#[cfg(feature = "vsock")]
pub fn init_vsock(
    vsock_devs: device::VsockDeviceList,
    registrar: &dyn PinnedNetIrqRegistrar,
    active_cpus: ax_task::sched::CpuSet,
) -> Result<(), VsockRuntimeError> {
    info!("Initialize vsock subsystem...");
    if vsock_devs.is_empty() {
        warn!("  No vsock device found!");
        return Ok(());
    }
    let owner_cpu = QUEUE_RUNTIME
        .get()
        .expect("vsock initialization requires the network queue runtime")
        .lock()
        .as_ref()
        .ok_or(VsockRuntimeError::InvalidTopology)?
        .protocol_owner_cpu();
    if !active_cpus.contains(ax_task::sched::CpuId::new(owner_cpu as u32)) {
        return Err(VsockRuntimeError::InvalidTopology);
    }
    device::init_vsock_device(vsock_devs, registrar, owner_cpu, active_cpus.topology_len())
}

fn poll_protocol_until_idle(budget: &mut ProtocolPollBudget) {
    loop {
        let more = get_service().poll(&mut SOCKET_SET.inner.lock(), &SOCKET_SET.udp_ingress);
        if let Some(reason) = budget.consume(ax_time::monotonic_time_nanos()) {
            // The protocol executor runs on the protocol owner CPU, and the
            // executor thread is pinned there, so the current CPU is its owner.
            observe::report_proto_yield(observe::ProtoYieldReport {
                owner_cpu: ax_percpu::this_cpu_id(),
                reason,
                work_pending: more,
            });
            // Device owners share this CPU with the protocol executor. Deliver
            // readiness and release CPU ownership with all network locks dropped.
            drain_deferred_poll_wakes();
            yield_network_thread();
            budget.reset(ax_time::monotonic_time_nanos());
        }
        if !more || PROTOCOL_POLL.stopped() {
            return;
        }
    }
}

/// Request network polling.
///
/// This is the lightweight entry used by socket and device paths.
pub fn request_poll() {
    let _ = PROTOCOL_POLL.request();
}

/// Waits for the unique protocol executor to dispatch all work published by
/// this caller.
///
/// [`request_poll`] only wakes the protocol executor; the actual dispatch happens
/// later. A socket that is closed in the same breath as its last send would
/// otherwise be torn down before the executor runs, discarding the datagram still
/// queued in its TX buffer. Draining egress here mirrors Linux, where a sent
/// datagram already sits in the peer's receive buffer and `close()` cannot
/// unsend it. Must not be called while holding `SOCKET_SET.inner`.
pub(crate) fn flush_egress() {
    let generation = PROTOCOL_POLL.request();
    #[cfg(test)]
    {
        // Host unit tests install protocol state without starting an ArceOS
        // scheduler.  Completing the generation exercises the wait contract
        // without letting the caller execute smoltcp as a second owner.
        PROTOCOL_POLL.complete(generation);
    }
    #[cfg(not(test))]
    PROTOCOL_POLL.wait_for_completion(generation);
}

/// Schedule readiness notifications outside the protocol and driver locks.
pub fn defer_poll_wake(poll: Arc<PollSet>, ready: IoEvents) {
    DEFERRED_POLL_WAKES.lock().push((poll, ready));
    if !DEFERRED_POLL_WAKE_PENDING.swap(true, Ordering::AcqRel) {
        PROTOCOL_POLL.schedule();
    }
}

fn drain_deferred_poll_wakes() {
    loop {
        let wakes = {
            let mut wakes = DEFERRED_POLL_WAKES.lock();
            if wakes.is_empty() {
                DEFERRED_POLL_WAKE_PENDING.store(false, Ordering::Release);
                return;
            }
            core::mem::take(&mut *wakes)
        };
        for (poll, ready) in wakes {
            // Readiness was published before the wake was deferred, and no
            // service/socket/device locks are held while draining.
            unsafe { poll.wake(ready) };
        }
    }
}

/// Returns ARP/neighbor entries collected from all devices.
pub fn arp_entries() -> Vec<ArpEntry> {
    get_service().arp_entries()
}

/// Returns per-interface RX/TX byte and packet counters for `/proc/net/dev`.
pub fn net_dev_stats() -> Vec<NetDevStats> {
    get_service().net_dev_stats()
}

/// Returns one snapshot per surviving poll group.
///
/// Each snapshot carries the group's immutable identity, the interface its
/// device is published as, and the group's counters; the counters are read
/// field by field, so they are independent samples rather than one instant.
/// Identify a group by its identity rather than by position in the list.
///
/// The list is empty while the network runtime is not published (no network
/// configuration, or initialization that has not finished), so an empty list
/// means "nothing to report", not "no queues exist".
pub fn net_queue_snapshots() -> Vec<NetQueueSnapshot> {
    QUEUE_RUNTIME.get().map_or_else(Vec::new, |runtime| {
        runtime
            .lock()
            .as_ref()
            .map_or_else(Vec::new, NetworkQueueRuntime::queue_snapshots)
    })
}

/// Returns a snapshot of all configured network interfaces.
pub fn interfaces() -> Vec<InterfaceInfo> {
    get_control().interfaces()
}

/// Looks up an interface snapshot by name.
pub fn interface_by_name(name: &str) -> Option<InterfaceInfo> {
    get_control().interface_by_name(name)
}

/// Looks up an interface snapshot by stable interface id.
pub fn interface_by_id(id: InterfaceId) -> Option<InterfaceInfo> {
    get_control().interface_by_id(id)
}

/// Applies a receive filtering mode to the interface `id`.
///
/// The request is routed to the published device's own control endpoint, so
/// the capability and register window belong to that exact instance instead
/// of a name- or address-based guess. A driver without the requested mode
/// reports [`NetError::OperationNotSupported`], allowing a caller to try a
/// different interface.
pub fn set_interface_rx_mode(id: InterfaceId, mode: NetRxMode) -> NetResult {
    let runtime = QUEUE_RUNTIME.get().ok_or(NetError::NoSuchDevice)?;
    runtime
        .lock()
        .as_mut()
        .ok_or(NetError::NoSuchDevice)?
        .set_interface_rx_mode(id, mode)
        .map_err(map_driver_net_error)
}

/// Whether this published interface accepts wireless control transactions.
pub fn has_wifi_control(id: InterfaceId) -> bool {
    WIFI_INTERFACES
        .get()
        .is_some_and(|interfaces| interfaces.iter().any(|interface| interface.id == id))
}

/// Read the station power saving policy independently of association state.
pub fn wifi_power_save(id: InterfaceId) -> NetResult<bool> {
    query_wifi(id, |control| control.wifi_power_save())
}

/// Returns the current station association, or `None` while disconnected.
/// Devices without station reporting return `OperationNotSupported`.
pub fn wifi_station(id: InterfaceId) -> NetResult<Option<WifiStationInfo>> {
    query_wifi(id, |control| control.wifi_station())
}

fn query_wifi<T>(
    id: InterfaceId,
    query: impl FnOnce(&dyn rd_net::NetControlEndpoint) -> Result<T, rd_net::NetError>,
) -> NetResult<T> {
    let runtime = QUEUE_RUNTIME.get().ok_or(NetError::NoSuchDevice)?;
    runtime
        .lock()
        .as_mut()
        .ok_or(NetError::NoSuchDevice)?
        .interface_control(id)
        .and_then(|control| query(control))
        .map_err(map_driver_net_error)
}

/// Returns the IPv4 configuration for an interface by name.
pub fn ipv4_config(name: &str) -> Option<Ipv4InterfaceConfig> {
    get_control().ipv4_config(name)
}

/// Assigns a static IPv4 address to an interface at runtime.
pub fn set_interface_ipv4(interface_id: InterfaceId, ip: Ipv4Addr, prefix_len: u8) -> NetResult {
    {
        let mut service = get_service();
        service.configure_static_ipv4(interface_id, Ipv4Address::from(ip.octets()), prefix_len)?;
    }
    request_poll();
    Ok(())
}

/// Removes a configured IPv4 address from an interface at runtime.
pub fn remove_interface_ipv4(interface_id: InterfaceId, ip: Ipv4Addr, prefix_len: u8) -> NetResult {
    {
        let mut service = get_service();
        service.remove_static_ipv4(interface_id, Ipv4Address::from(ip.octets()), prefix_len)?;
    }
    request_poll();
    Ok(())
}

/// Creates a TUN or TAP interface driven by a `/dev/net/tun` file.
pub fn create_tun(name: &str, kind: InterfaceKind) -> NetResult<Arc<TunShared>> {
    get_service().create_tun(name, kind)
}

/// Finds the queue of a registered TUN or TAP interface by its stable index.
pub fn tun_shared_by_id(id: InterfaceId) -> Option<Arc<TunShared>> {
    get_control().tun_by_id(id)
}

/// Returns the current registration of a held TUN or TAP queue.
pub fn tun_interface(shared: &Arc<TunShared>) -> Option<InterfaceInfo> {
    get_control().tun_interface(shared)
}

/// Renames a TUN or TAP interface without changing its index or queues.
pub fn rename_tun(id: InterfaceId, name: &str) -> NetResult {
    get_service().rename_tun(id, name)
}

/// Removes only the interface still owning this non-persistent queue.
pub fn destroy_tun(shared: &Arc<TunShared>) {
    let mut service = get_service();
    if let Some(interface) = tun_interface(shared) {
        service.remove_tun_interface(interface.id);
        drop(service);
        request_poll();
    }
}

/// Publish a receive-only Wi-Fi link without registering an IP router device.
pub fn register_wifi_monitor(parent: InterfaceId, name: &str) -> NetResult<InterfaceId> {
    if !has_wifi_control(parent) {
        return Err(NetError::NoSuchDevice);
    }
    let _service = get_service();
    get_control().add_monitor(name, parent)
}

/// Update the administrative state of a registered receive-only link.
pub fn set_monitor_up(id: InterfaceId, up: bool) -> NetResult {
    get_control().set_monitor_up(id, up)
}

/// Brings a TUN or TAP interface up or down (`SIOCSIFFLAGS`).
pub fn set_interface_up(interface_id: InterfaceId, up: bool) -> NetResult {
    get_control().set_tun_up(interface_id, up)?.set_up(up);
    request_poll();
    Ok(())
}

/// Sets the MTU of a TUN or TAP interface (`SIOCSIFMTU`).
pub fn set_interface_mtu(interface_id: InterfaceId, mtu: usize) -> NetResult {
    get_control().set_tun_mtu(interface_id, mtu)?.set_mtu(mtu);
    Ok(())
}

/// Adds an IPv4 route through an interface (`SIOCADDRT`).
pub fn add_route(
    interface_id: InterfaceId,
    destination: Ipv4Addr,
    prefix_len: u8,
    gateway: Option<Ipv4Addr>,
) -> NetResult {
    let destination = route_destination(destination, prefix_len)?;
    let gateway = gateway.map(|gateway| Ipv4Address::from(gateway.octets()));
    get_service().add_route(interface_id, destination, gateway)?;
    request_poll();
    Ok(())
}

/// Removes an IPv4 route from an interface (`SIOCDELRT`).
pub fn del_route(
    interface_id: InterfaceId,
    destination: Ipv4Addr,
    prefix_len: u8,
    gateway: Option<Ipv4Addr>,
) -> NetResult {
    let destination = route_destination(destination, prefix_len)?;
    let gateway = gateway.map(|gateway| Ipv4Address::from(gateway.octets()));
    get_service().del_route(interface_id, destination, gateway)?;
    request_poll();
    Ok(())
}

/// `rtentry_to_fib_config` rejects a destination with host bits set.
fn route_destination(destination: Ipv4Addr, prefix_len: u8) -> NetResult<Ipv4Cidr> {
    if prefix_len > 32 {
        return Err(NetError::InvalidInput);
    }
    let cidr = Ipv4Cidr::new(Ipv4Address::from(destination.octets()), prefix_len);
    if cidr.network() != cidr {
        return Err(NetError::InvalidInput);
    }
    Ok(cidr)
}

/// Returns public snapshots of configured IPv4 default routes.
pub fn default_routes() -> Vec<RouteInfo> {
    get_control().default_routes()
}

fn next_poll_delay() -> Option<Duration> {
    let next = {
        let mut service = get_service();
        let sockets = SOCKET_SET.inner.lock();
        service.next_poll_at(&sockets)
    };
    let next = next?;
    let now_micros = ax_time::monotonic_time_nanos() / 1_000;
    let next_micros = next.total_micros().max(0) as u64;
    if next_micros <= now_micros {
        Some(Duration::ZERO)
    } else {
        Some(Duration::from_micros(next_micros - now_micros))
    }
}

fn start_protocol_executor(owner_cpu: usize) {
    PROTOCOL_AFFINITY_STATUS.store(0, Ordering::Release);
    let mut affinity = ax_task::sched::CpuSet::empty(ax_percpu::cpu_num());
    assert!(
        affinity.insert(ax_task::sched::CpuId::new(owner_cpu as u32)),
        "network protocol owner CPU {owner_cpu} is outside the runtime topology"
    );
    let worker = ax_task::thread::ThreadBuilder::new("net-protocol".to_owned())
        .affinity(affinity)
        .spawn(move || {
            if ax_percpu::this_cpu_id() != owner_cpu {
                PROTOCOL_AFFINITY_STATUS.store(2, Ordering::Release);
                return;
            }
            PROTOCOL_AFFINITY_STATUS.store(1, Ordering::Release);
            PROTOCOL_POLL.schedule();
            protocol_executor_main();
        })
        .unwrap_or_else(|error| panic!("failed to spawn network protocol executor: {error}"));
    *PROTOCOL_EXECUTOR.lock() = Some(worker);
    while PROTOCOL_AFFINITY_STATUS.load(Ordering::Acquire) == 0 {
        yield_network_thread();
    }
    assert_eq!(
        PROTOCOL_AFFINITY_STATUS.load(Ordering::Acquire),
        1,
        "failed to pin the unique network protocol executor to CPU {owner_cpu}"
    );
}

fn apply_wifi_link_updates() {
    let Some(interfaces) = WIFI_INTERFACES.get() else {
        return;
    };
    for interface in interfaces {
        if !interface.handle.has_link_update() {
            continue;
        }
        let Some(_guard) = interface.transaction.try_lock() else {
            continue;
        };
        match interface.handle.take_link_update() {
            Some(true) => {
                let mut service = get_service();
                service.reconfigure_as_sta(interface.device_index);
                interface.handle.publish_link();
            }
            Some(false) => get_service().reconfigure_as_disconnected(interface.device_index),
            None => {}
        }
    }
}

fn protocol_executor_main() {
    let mut budget = ProtocolPollBudget::new(ax_time::monotonic_time_nanos());
    loop {
        if let Some(delay) = next_poll_delay() {
            let _ = PROTOCOL_POLL.wait_timeout(delay);
        } else {
            PROTOCOL_POLL.wait();
        }
        drain_deferred_poll_wakes();
        let completed = PROTOCOL_POLL.requested_generation();
        apply_wifi_link_updates();
        poll_protocol_until_idle(&mut budget);
        PROTOCOL_POLL.complete(completed);
        drain_deferred_poll_wakes();
        if PROTOCOL_POLL.stopped() {
            return;
        }
        if PROTOCOL_POLL.finish_cycle(|| DEFERRED_POLL_WAKE_PENDING.load(Ordering::Acquire)) {
            continue;
        }
    }
}

/// Permanently stops the protocol and device executors for a kernel handoff.
///
/// The application must first close sockets and stop all network users. This
/// terminal operation cannot resume networking, including when it returns an
/// error. IRQ synchronization, worker join and DMA failures remain observable.
pub fn shutdown_network() -> Result<(), NetworkRuntimeError> {
    if SHUTDOWN_STARTED.swap(true, Ordering::AcqRel) {
        return Err(NetworkRuntimeError::ShutdownAlreadyStarted);
    }
    // The protocol owner performs one final poll for pending sends/closes.
    // Its stop state also bounds that drain under continuous external traffic.
    PROTOCOL_POLL.stop();
    let worker = PROTOCOL_EXECUTOR.lock().take();
    if let Some(worker) = worker {
        worker.join().map_err(NetworkRuntimeError::WorkerJoin)?;
    }
    let runtime = QUEUE_RUNTIME
        .get()
        .and_then(|runtime| runtime.lock().take());
    if let Some(mut runtime) = runtime {
        // Never join a worker while holding a mutex it could reach through
        // diagnostics or an installed queue observer.
        runtime.shutdown()?;
    }
    Ok(())
}

/// Returns the list of configured DNS servers.
///
/// Priority: DHCP-provided servers take precedence over statically configured servers.
/// If DHCP hasn't provided servers, falls back to the servers from `NetworkConfig`.
pub fn dns_servers() -> Vec<Ipv4Address> {
    get_control().dns_servers()
}

const DNS_DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// Resolves an A record using the default DNS timeout.
pub fn dns_query(name: &str) -> NetResult<Vec<IpAddr>> {
    dns_query_timeout(name, DNS_DEFAULT_TIMEOUT)
}

/// Resolves an A record using the configured DNS servers and timeout.
pub fn dns_query_timeout(name: &str, timeout: Duration) -> NetResult<Vec<IpAddr>> {
    let servers = dns_servers();
    if servers.is_empty() {
        return Err(NetError::NotFound);
    }

    let servers = servers
        .into_iter()
        .filter(|server| {
            get_control()
                .select_route(&IpAddress::Ipv4(*server))
                .is_ok()
        })
        .map(IpAddress::Ipv4)
        .collect::<Vec<_>>();
    if servers.is_empty() {
        return Err(NetError::NoSuchDeviceOrAddress);
    }
    let handle = SOCKET_SET.add(dns::Socket::new(&servers, vec![]));
    DnsSocketGuard(handle).query_timeout(name, DnsQueryType::A, timeout)
}

struct DnsSocketGuard(smoltcp::iface::SocketHandle);

impl DnsSocketGuard {
    fn query_timeout(
        &self,
        name: &str,
        query_type: DnsQueryType,
        timeout: Duration,
    ) -> NetResult<Vec<IpAddr>> {
        let query_handle = {
            let mut service = get_service();
            let mut sockets = SOCKET_SET.inner.lock();
            sockets.get_mut::<dns::Socket>(self.0).start_query(
                service.iface.context(),
                name,
                query_type,
            )
        }
        .map_err(|err| match err {
            StartQueryError::NoFreeSlot => NetError::ResourceBusy,
            StartQueryError::InvalidName => NetError::InvalidInput,
            StartQueryError::NameTooLong => NetError::InvalidInput,
        })?;

        let start_time = ax_time::monotonic_time_nanos();
        let timeout_ns = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
        let deadline = start_time.saturating_add(timeout_ns);

        loop {
            request_poll();
            match SOCKET_SET.with_socket_mut::<dns::Socket, _, _>(self.0, |socket| {
                socket
                    .get_query_result(query_handle)
                    .map_err(|err| match err {
                        GetQueryResultError::Pending => NetError::WouldBlock,
                        GetQueryResultError::Failed => NetError::ConnectionRefused,
                    })
            }) {
                Ok(addrs) => {
                    return Ok(addrs.into_iter().map(IpAddr::from).collect());
                }
                Err(NetError::WouldBlock) => {
                    if ax_time::monotonic_time_nanos() >= deadline {
                        return Err(NetError::TimedOut);
                    }
                    yield_network_thread();
                }
                Err(err) => return Err(err),
            }
        }
    }
}

pub(crate) fn yield_network_thread() {
    ax_task::thread::current::yield_current_cpu()
        .unwrap_or_else(|error| panic!("network executor could not yield: {error}"));
}

impl Drop for DnsSocketGuard {
    fn drop(&mut self) {
        SOCKET_SET.remove(self.0);
    }
}

fn wait_for_dhcp_bootstrap() {
    if get_control().wait_for_dhcp_configuration(DHCP_BOOTSTRAP_TIMEOUT) {
        return;
    }
    warn!("DHCP bootstrap timed out");
}

#[cfg(test)]
pub(crate) fn ensure_loopback_service_for_test() {
    SERVICE.call_once(|| {
        let routes = Arc::new(ax_sync::RawSpinRwLock::new_initialized(RouteTable::new()));
        let mut router = Router::new(routes.clone());
        let mut interfaces = Vec::new();
        let lo_ip = register_loopback(&mut router, &mut interfaces);
        let control = Arc::new(NetControl::new(interfaces, routes, Vec::new()));
        let mut service = Service::new(router, control.clone());
        service.iface.update_ip_addrs(|ip_addrs| {
            ip_addrs.push(lo_ip.into()).unwrap();
        });
        NET_CONTROL.call_once(|| control);
        Mutex::new_initialized(service)
    });
}

#[cfg(test)]
mod readiness_version_tests {
    use super::{ReadinessVersion, receive_starts_next_edge};

    #[test]
    fn readiness_wake_publishes_a_new_generation() {
        let version = ReadinessVersion::new();
        let before = version.current();

        version.publish();

        assert_eq!(version.current(), before.wrapping_add(1));
    }

    #[test]
    fn only_a_drained_receive_starts_the_next_readiness_edge() {
        assert!(!receive_starts_next_edge(0, 0));
        assert!(!receive_starts_next_edge(1, 1));
        assert!(receive_starts_next_edge(1, 0));
    }
}
