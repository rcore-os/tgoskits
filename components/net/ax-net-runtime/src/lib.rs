//! TGOSKits network runtime. The IP engine has no scheduler or driver dependencies.
//! A namespace owns the interfaces and flow shards used by its open sockets.
#![no_std]

#[macro_use]
extern crate log;
extern crate alloc;
pub mod blocking;
mod command;
mod config;
mod consts;
mod device;
mod dhcp_server;
mod dns;
mod error;
mod general;
mod inet;
mod namespace;
mod observe;
/// Socket option types and the [`Configurable`](options::Configurable) trait.
pub mod options;
mod poll_runtime;
mod queue_runtime;
#[cfg(feature = "irq-test")]
#[doc(hidden)]
pub use queue_runtime::irq_probe::QueueIrqProbe;
mod readiness;
mod router;
mod service;
mod socket;
/// Unix domain socket implementation.
pub mod unix;
/// Physical NIC layer-2 uplink bridge for hypervisor guest NICs.
pub mod uplink;
/// Vsock socket implementation.
#[cfg(feature = "vsock")]
pub mod vsock;

use alloc::{borrow::ToOwned, boxed::Box, format, string::String, sync::Arc, vec, vec::Vec};
use core::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::atomic::{AtomicBool, AtomicU8, Ordering},
    time::Duration,
};

use ax_lazyinit::{LazyLock, OnceLock};
use ax_net::addr::mask_from_prefix;
pub use ax_net::{
    addr::{EthernetAddress, IpCidr, Ipv4Cidr},
    route::Ipv6AddressState,
};
pub use ax_net_buffer::Packet as SendPacket;
use ax_sync::Mutex;
use axpoll::IoEvents;
use axpoll_set::PollSet;
pub use dns::{dns_query, dns_query_for, dns_query_timeout};
pub use error::{NetError, NetResult};
pub use inet::{IpProtocol, IpVersion, RawSocket, TcpSocket, UdpSocket};
pub use namespace::{FrameSubscription, NetworkNamespace};
use rand_chacha::ChaCha20Rng;
use rand_core::{RngCore, SeedableRng};
pub use rd_net::{
    NetPollGroupId, NetRxMode, WifiLinkPolicy, WifiOperation, WifiTransaction, Wpa2Pmk,
};

#[cfg(all(feature = "vsock", axtest))]
pub use self::device::VsockEventWorker;
#[cfg(feature = "vsock")]
pub use self::device::{VsockDevice, VsockDeviceInput, VsockDeviceList, VsockRuntimeError};
pub use self::{
    config::{
        DeviceBinding, InterfaceConfig, InterfaceFlags, InterfaceId, InterfaceInfo, InterfaceKind,
        InterfaceMatcher, Ipv4InterfaceConfig, NetworkConfig, RouteInfo, StaticIpConfig,
    },
    device::{ArpEntry, TunEndpoint, TunShared},
    observe::{
        ProtoYieldObserver, ProtoYieldReason, ProtoYieldReport, install_proto_yield_observer,
        publish_proto_yield_gate,
    },
    queue_runtime::{
        NetChannelInfo, NetQueueIdentity, NetQueueSnapshot, NetQueueStats, NetworkDeviceInput,
        NetworkRuntimeError, PinnedNetIrqAction, PinnedNetIrqError, PinnedNetIrqOutcome,
        PinnedNetIrqRegistrar, PinnedNetIrqRegistration, QueueBackpressureObserver,
        QueueBackpressureReason, QueueBackpressureReport, QueueBackpressureStage,
        QueuePollObserver, QueuePollOutcome, QueuePollReport, QueueRearmObserver,
        QueueRearmOutcome, QueueRearmReport, ResolvedNetIrqSource, RxPublishObserver,
        RxPublishReport, TxQueueDiscipline, TxSubmitObserver, TxSubmitReport,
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
use self::{
    device::{EthernetDevice, EthernetPort, LoopbackDevice},
    poll_runtime::{ProtocolPollBudget, ProtocolPollRuntime},
    queue_runtime::NetworkQueueRuntime,
    router::{RouteTable, Router, Rule, SharedRouteTable},
    service::{NetControl, NetInterface, Service},
};

static ROOT: OnceLock<Arc<NetworkNamespace>> = OnceLock::new();
static QUEUE_DIRECTORY: OnceLock<queue_runtime::QueueDirectory> = OnceLock::new();

// Boot publishes the join handles and device leases together. Only the
// terminal handoff can take them. No service path borrows this state.
struct ShutdownResources {
    primary: ax_task::thread::ThreadHandle,
    workers: Vec<ax_task::thread::ThreadHandle>,
    queues: NetworkQueueRuntime,
}
static SHUTDOWN: OnceLock<atomic_take::AtomicTake<ShutdownResources>> = OnceLock::new();
static WIFI_INTERFACES: OnceLock<Vec<WifiInterfaceControl>> = OnceLock::new();
static WIFI_ENTROPY: OnceLock<Mutex<WifiEntropy>> = OnceLock::new();
static PROTOCOL_POLL: ProtocolPollRuntime = ProtocolPollRuntime::new();
static SHUTDOWN_STARTED: AtomicBool = AtomicBool::new(false);
static PROTOCOL_AFFINITY_STATUS: AtomicU8 = AtomicU8::new(0);
type DeferredPollEntry = (Arc<PollSet>, IoEvents);
static DEFERRED_POLL_WAKES: LazyLock<concurrent_queue::ConcurrentQueue<DeferredPollEntry>> =
    LazyLock::new(concurrent_queue::ConcurrentQueue::unbounded);

struct WifiInterfaceControl {
    ifname: alloc::string::String,
    interface_id: InterfaceId,
    device_index: usize,
    mac: EthernetAddress,
    handle: queue_runtime::WifiRuntimeHandle,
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

fn next_wifi_connection_entropy() -> NetResult<[u8; 32]> {
    if WIFI_ENTROPY.get().is_none() {
        let seed = ax_plat::boot::boot_entropy().ok_or(NetError::EntropyUnavailable)?;
        WIFI_ENTROPY.call_once(|| Mutex::new_initialized(WifiEntropy::from_seed(seed)));
    }
    Ok(WIFI_ENTROPY
        .get()
        .expect("Wi-Fi entropy was initialized above")
        .lock()
        .next_connection_entropy())
}

const DHCP_BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(2);

fn root() -> &'static NetworkNamespace {
    ROOT.get().expect("network runtime not initialized")
}
fn get_control() -> &'static NetControl {
    &root().control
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

    if transaction.needs_connect_entropy() {
        transaction.provide_connect_entropy(next_wifi_connection_entropy()?);
        log::info!("[wifi] {ifname}: secure connection entropy prepared");
    }

    log::info!("[wifi] {ifname}: submitting control transaction");
    if let Err(error) = interface.handle.submit(transaction.clone()) {
        log::error!("[wifi] {ifname}: control transaction failed: {error:?}");
        return Err(map_driver_net_error(error));
    }
    log::info!("[wifi] {ifname}: control transaction complete");

    root().configure(interface.interface_id, move |service| {
        match transaction.operation() {
            WifiOperation::Connect { .. } => {
                service.reconfigure_as_sta(interface.device_index, interface.mac);
            }
            WifiOperation::Disconnect => {
                service.reconfigure_as_disconnected(interface.device_index);
            }
            WifiOperation::StartOpenAccessPoint { .. } => {
                let policy = transaction.link_policy().ok_or(NetError::InvalidInput)?;
                service.reconfigure_as_ap(
                    interface.device_index,
                    Ipv4Addr::from(policy.ip),
                    policy.prefix_len,
                    policy.dhcp_server_client_ip.map(Ipv4Addr::from),
                );
            }
        }
        Ok(())
    })
}

/// Initializes the network subsystem by NIC devices.
///
/// # Panics
///
/// Panics if called more than once, or if the configuration contains invalid values.
pub fn init_network(
    devices: Vec<NetworkDeviceInput>,
    registrar: &dyn PinnedNetIrqRegistrar,
    active_cpus: ax_task::sched::CpuSet,
    config: NetworkConfig,
) -> Result<(), NetworkRuntimeError> {
    if ROOT.get().is_some() {
        panic!("init_network() called more than once");
    }

    info!("Initialize network subsystem...");

    validate_config(&config);
    let (mut queue_runtime, frame_ports) =
        NetworkQueueRuntime::start(devices, registrar, active_cpus)?;

    let routes: SharedRouteTable =
        Arc::new(ax_sync::RawSpinRwLock::new_initialized(RouteTable::new()));
    let mut router = Router::new(routes.clone());
    let mut interfaces = Vec::new();
    let mut dns = Vec::new();

    register_loopback(&mut router, &mut interfaces);

    if frame_ports.is_empty() {
        warn!("  No network device found!");
    }

    let mut used_configs = vec![false; config.interfaces.len()];
    let mut dhcp_ifaces = Vec::new();

    let mut wifi_dhcp_servers = Vec::new();
    let mut wifi_interfaces = Vec::new();
    let mut published_interfaces = Vec::with_capacity(frame_ports.len());

    for (order, dev) in frame_ports.into_iter().enumerate() {
        info!("  use NIC {}: {:?}", order, &dev.name);
        let wifi_capable = queue_runtime.wifi_handle(order).is_some();
        let default_name = default_interface_name(order, &dev.name, wifi_capable);
        let mac = EthernetAddress(dev.mac);
        let cfg_idx = find_interface_config(
            &config.interfaces,
            &mut used_configs,
            queue_runtime.discovery_order(order),
            mac,
            &dev.name,
        );
        let cfg = cfg_idx.map(|idx| &config.interfaces[idx]);
        let name = cfg.map_or(default_name, |cfg| cfg.name.clone());
        if interfaces.iter().any(|interface| interface.name == name) {
            panic!("interface name conflict: {}", name);
        }
        let id = InterfaceId::new((order as u32) + 2);
        published_interfaces.push(id);
        let metric = cfg.map_or(100, |cfg| cfg.metric);
        let wifi_policy = queue_runtime.initial_wifi_policy(order);
        let static_ip = cfg.and_then(|cfg| cfg.static_ip.as_ref());
        let ipv4 = static_ip
            .map(|cfg| Ipv4Cidr::new(cfg.ip, cfg.prefix_len))
            .or_else(|| {
                (cfg.is_none())
                    .then_some(wifi_policy)
                    .flatten()
                    .map(|policy| Ipv4Cidr::new(Ipv4Addr::from(policy.ip), policy.prefix_len))
            });
        let gateway =
            static_ip.and_then(|cfg| (!cfg.gateway.is_unspecified()).then_some(cfg.gateway));
        let dhcp_enabled = cfg.map_or(wifi_policy.is_none(), |cfg| cfg.dhcp);
        let eth_dev = router.add_device(
            id,
            Box::new(EthernetDevice::new(
                id,
                name.clone(),
                dev.mac,
                EthernetPort::Nic(dev),
                ipv4,
                routes.clone(),
            )),
        );

        router.set_ipv6_metric(eth_dev, metric);
        if let Some(handle) = queue_runtime.wifi_handle(order) {
            info!(
                "  Wi-Fi control for {name} is owned by CPU {}",
                handle.owner_cpu()
            );
            wifi_interfaces.push(WifiInterfaceControl {
                ifname: name.clone(),
                interface_id: id,
                device_index: eth_dev,
                mac,
                handle,
            });
        }

        info!("{name}:");
        info!("  id:   {}", id.get());
        info!("  mac:  {}", mac);
        if let Some(ipv4) = ipv4 {
            router.set_ipv4_config(eth_dev, id, metric, Some(ipv4), gateway.map(IpAddr::V4));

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
                eth_dev,
                Ipv4Addr::from(policy.ip),
                Ipv4Addr::from(client_ip),
                mask_from_prefix(policy.prefix_len),
            ));
        }
        if let Some(cfg) = cfg {
            dns.extend(
                cfg.dns_servers
                    .iter()
                    .copied()
                    .map(|server| config::DnsServerEntry {
                        server,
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
    for (id, dev, name, mac, metric) in dhcp_ifaces {
        service.enable_dhcp(id, dev, name, mac, metric);
    }
    for (dev, server_ip, client_ip, subnet_mask) in wifi_dhcp_servers {
        service.enable_dhcp_server(dev, server_ip, client_ip, subnet_mask);
    }
    let dhcp_enabled = service.dhcp_enabled();
    let protocol_owner_cpu = queue_runtime.protocol_owner_cpu();
    let workers = namespace::prepare_workers(protocol_owner_cpu);
    let directory = queue_runtime.publish(&published_interfaces, &mut service.router);
    ROOT.call_once(|| NetworkNamespace::from_parts(control, service));
    WIFI_INTERFACES.call_once(|| wifi_interfaces);
    QUEUE_DIRECTORY.call_once(|| directory);
    let primary = start_protocol_executor(protocol_owner_cpu);
    SHUTDOWN.call_once(|| {
        atomic_take::AtomicTake::new(ShutdownResources {
            primary,
            workers,
            queues: queue_runtime,
        })
    });
    if dhcp_enabled {
        wait_for_dhcp_bootstrap();
    }
    Ok(())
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
    let lo_dev = router.add_device(lo_id, Box::new(LoopbackDevice));

    router.add_rule(Rule::ipv6_address(
        lo_dev,
        lo_id,
        0,
        Ipv6Addr::LOCALHOST,
        128,
    ));
    let lo_ip = Ipv4Cidr::new(Ipv4Addr::new(127, 0, 0, 1), 8);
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
        mtu: consts::LOOPBACK_MTU,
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
                server,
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
    let owner_cpu = QUEUE_DIRECTORY
        .get()
        .ok_or(VsockRuntimeError::InvalidTopology)?
        .protocol_owner_cpu;
    if !active_cpus.contains(ax_task::sched::CpuId::new(owner_cpu as u32)) {
        return Err(VsockRuntimeError::InvalidTopology);
    }
    device::init_vsock_device(vsock_devs, registrar, owner_cpu, active_cpus.topology_len())
}

/// Request network polling.
///
/// This is the lightweight entry used by socket and device paths.
pub fn request_poll() {
    let _ = PROTOCOL_POLL.request();
}

/// Defers a readiness notification until all device and protocol locks are released.
pub fn defer_poll_wake(poll: Arc<PollSet>, ready: IoEvents) {
    // This unbounded queue is never closed. The generation handshake also
    // covers a producer racing the worker's final pop before it sleeps.
    let _ = DEFERRED_POLL_WAKES.push((poll, ready));
    request_poll();
}

fn drain_deferred_poll_wakes() {
    while let Ok((poll, ready)) = DEFERRED_POLL_WAKES.pop() {
        // SAFETY: readiness was published before the wake was deferred,
        // and no socket, protocol or device locks are held here.
        unsafe { poll.wake(ready) };
    }
}

/// Reports the physical queues bound to a root-namespace interface.
/// Virtual interfaces and unpublished devices have no physical channels.
pub fn net_channel_info(interface: InterfaceId) -> Option<NetChannelInfo> {
    if SHUTDOWN_STARTED.load(Ordering::Acquire) {
        return None;
    }
    QUEUE_DIRECTORY.get()?.channel_info(interface)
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
    if SHUTDOWN_STARTED.load(Ordering::Acquire) {
        return Vec::new();
    }
    QUEUE_DIRECTORY
        .get()
        .map_or_else(Vec::new, queue_runtime::QueueDirectory::snapshots)
}

/// Applies a receive filtering mode to the interface `id`.
///
/// The request is routed to the published device's own control endpoint, so
/// the capability and register window belong to that exact instance instead
/// of a name- or address-based guess. A driver without the requested mode
/// reports [`NetError::OperationNotSupported`], allowing a caller to try a
/// different interface.
pub fn set_interface_rx_mode(id: InterfaceId, mode: NetRxMode) -> NetResult {
    ROOT.get()
        .ok_or(NetError::NoSuchDevice)?
        .configure(id, move |service| service.router.set_rx_mode(id, mode))
}

/// `rtentry_to_fib_config` rejects a destination with host bits set.
fn route_destination(destination: Ipv4Addr, prefix_len: u8) -> NetResult<Ipv4Cidr> {
    if prefix_len > 32 {
        return Err(NetError::InvalidInput);
    }
    let cidr = Ipv4Cidr::new(destination, prefix_len);
    if cidr.network() != cidr {
        return Err(NetError::InvalidInput);
    }
    Ok(cidr)
}

fn start_protocol_executor(owner_cpu: usize) -> ax_task::thread::ThreadHandle {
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
            namespace::worker::run(0, &PROTOCOL_POLL);
        })
        .unwrap_or_else(|error| panic!("failed to spawn network protocol executor: {error}"));
    while PROTOCOL_AFFINITY_STATUS.load(Ordering::Acquire) == 0 {
        yield_network_thread();
    }
    assert_eq!(
        PROTOCOL_AFFINITY_STATUS.load(Ordering::Acquire),
        1,
        "failed to pin the primary network protocol executor to CPU {owner_cpu}"
    );
    worker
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
    #[cfg(feature = "vsock")]
    let vsock_result = device::shutdown_vsock();
    #[cfg(not(feature = "vsock"))]
    let vsock_result = Ok(());
    let Some(ShutdownResources {
        primary,
        workers,
        mut queues,
    }) = SHUTDOWN.get().and_then(atomic_take::AtomicTake::take)
    else {
        return vsock_result;
    };
    // Stop the flow producers, then let the primary finish deferred wakes.
    // A failed join leaves the device owner unknown and precludes DMA reset.
    namespace::stop_workers();
    let mut result = Ok(());
    for worker in workers {
        result = result.and(worker.join().map(|_| ()));
    }
    PROTOCOL_POLL.stop();
    result = result.and(primary.join().map(|_| ()));
    if let Err(error) = result {
        core::mem::forget(queues);
        return Err(NetworkRuntimeError::WorkerJoin(error));
    }
    queues.shutdown().and(vsock_result)
}

/// Returns the list of configured DNS servers.
///
/// Priority: DHCP-provided servers take precedence over statically configured servers.
/// If DHCP hasn't provided servers, falls back to the servers from `NetworkConfig`.
pub fn dns_servers() -> Vec<IpAddr> {
    get_control().dns_servers()
}

pub(crate) fn yield_network_thread() {
    ax_task::thread::current::yield_current_cpu()
        .unwrap_or_else(|error| panic!("network executor could not yield: {error}"));
}

fn wait_for_dhcp_bootstrap() {
    if get_control().wait_for_dhcp_configuration(DHCP_BOOTSTRAP_TIMEOUT) {
        return;
    }
    warn!("DHCP bootstrap timed out");
}
