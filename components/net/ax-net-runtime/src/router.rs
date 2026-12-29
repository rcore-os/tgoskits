//! Namespace-local routes and bounded device egress queues.
use alloc::{boxed::Box, collections::VecDeque, string::String, sync::Arc, vec::Vec};

use ax_sync::RawSpinRwLock;

use crate::{
    InterfaceId, IpAddress, IpCidr, Ipv4Address, Ipv4Cidr, RouteInfo,
    device::{ArpEntry, Device, NetDeviceError},
};

/// Per-interface counters in Ethernet frame bytes.
#[derive(Debug, Clone)]
pub struct NetDevStats {
    /// Stable interface identifier for these counters.
    pub interface_id: InterfaceId,
    /// Public interface name used by logs and `/proc/net/dev`.
    pub name: String,
    /// Cumulative received L2 frame bytes, excluding trailing FCS.
    pub rx_bytes: u64,
    /// Cumulative received IP packets, including loopback deliveries.
    pub rx_packets: u64,
    /// Cumulative receive operations that reported a device or frame error.
    pub rx_errors: u64,
    /// Cumulative received frames discarded before protocol delivery.
    pub rx_dropped: u64,
    /// Cumulative transmitted L2 frame bytes, excluding trailing FCS.
    pub tx_bytes: u64,
    /// Cumulative transmitted IP packets.
    pub tx_packets: u64,
    /// Cumulative transmissions that reported a device or protocol error.
    pub tx_errors: u64,
    /// Cumulative transmitted frames discarded due to resource limits.
    pub tx_dropped: u64,
}

#[derive(Debug)]
pub struct Rule {
    /// Destination prefix matched by this route.
    pub filter: IpCidr,
    /// Optional gateway. `None` means the destination is directly reachable.
    pub via: Option<IpAddress>,
    /// Index into `Router::devices`.
    pub dev: usize,
    /// Stable public interface id.
    pub interface_id: InterfaceId,
    /// Source address selected when this route is used.
    pub src: IpAddress,
    /// Route metric; lower values win for equal prefix lengths.
    pub metric: u32,
    /// Insertion order used as a stable tie-breaker.
    pub order: u64,
    automatic: bool,
}

impl Rule {
    /// Creates a route rule before insertion order is assigned.
    pub fn new(
        filter: IpCidr,
        via: Option<IpAddress>,
        dev: usize,
        interface_id: InterfaceId,
        src: IpAddress,
        metric: u32,
    ) -> Self {
        Self {
            filter,
            via,
            dev,
            interface_id,
            src,
            metric,
            order: 0,
            automatic: false,
        }
    }

    fn to_info(&self) -> RouteInfo {
        RouteInfo {
            filter: self.filter,
            via: self.via,
            interface_id: self.interface_id,
            source: self.src,
            metric: self.metric,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RouteDecision {
    /// Selected router device index.
    pub dev: usize,
    /// Selected public interface id.
    pub interface_id: InterfaceId,
    /// Source address that should be used for this route.
    pub source: IpAddress,
    /// Next hop to pass to the device.
    pub next_hop: IpAddress,
    /// Metric of the selected route.
    pub metric: u32,
}

/// Route table sorted by longest prefix, then metric, then insertion order.
pub struct RouteTable {
    rules: Vec<Rule>,
    next_order: u64,
}
impl RouteTable {
    /// Creates an empty route table.
    pub fn new() -> Self {
        Self {
            rules: Vec::new(),
            next_order: 0,
        }
    }

    /// Adds one route and re-sorts according to lookup priority.
    pub fn add_rule(&mut self, mut rule: Rule) {
        rule.order = self.next_order;
        self.next_order = self.next_order.saturating_add(1);
        self.rules.push(rule);
        self.sort_rules();
    }

    pub(crate) fn owns_ipv6(&self, addr: core::net::Ipv6Addr) -> bool {
        self.rules.iter().any(|r| r.src == IpAddress::V6(addr))
    }

    fn replace_autoconf(
        &mut self,
        dev: usize,
        id: InterfaceId,
        metric: u32,
        config: &crate::device::Ipv6Config,
    ) {
        use core::net::Ipv6Addr;
        self.rules.retain(|r| r.dev != dev || !r.automatic);
        let mut add = |prefix: Ipv6Addr, bits, via, source: Ipv6Addr| {
            let mut rule = Rule::new(
                IpCidr::Ipv6(prefix, bits),
                via,
                dev,
                id,
                source.into(),
                metric,
            );
            rule.automatic = true;
            self.add_rule(rule);
        };
        if let Some(local) = config.link_local {
            add(local, 64, None, local);
            add(Ipv6Addr::new(0xff00, 0, 0, 0, 0, 0, 0, 0), 8, None, local);
            for &address in &config.addresses {
                add(address, 64, None, address);
                if let Some(gateway) = config.router {
                    add(Ipv6Addr::UNSPECIFIED, 0, Some(gateway.into()), address);
                }
            }
        }
    }

    fn sort_rules(&mut self) {
        self.rules.sort_by(|a, b| {
            b.filter
                .prefix_len()
                .cmp(&a.filter.prefix_len())
                .then_with(|| a.metric.cmp(&b.metric))
                .then_with(|| a.order.cmp(&b.order))
        });
    }

    /// Selects the best route to `dst` whose interface passes `is_usable`.
    pub fn select_route_if(
        &self,
        dst: &IpAddress,
        mut is_usable: impl FnMut(InterfaceId) -> bool,
    ) -> Option<RouteDecision> {
        self.select_rule(dst, |rule| is_usable(rule.interface_id))
    }

    /// Selects the best route to `dst` that preserves an already chosen source.
    /// A loopback route owns every source in its configured local prefix.
    pub fn select_route_for_source(
        &self,
        dst: &IpAddress,
        source: &IpAddress,
    ) -> Option<RouteDecision> {
        let mut route = self.select_rule(dst, |rule| {
            &rule.src == source
                || (rule.interface_id == InterfaceId::LOOPBACK && rule.filter.contains_addr(source))
        })?;
        route.source = *source;
        Some(route)
    }

    fn select_rule(
        &self,
        dst: &IpAddress,
        mut accepts: impl FnMut(&Rule) -> bool,
    ) -> Option<RouteDecision> {
        let rule = self
            .rules
            .iter()
            .find(|rule| rule.filter.contains_addr(dst) && accepts(rule))?;
        Some(RouteDecision {
            dev: rule.dev,
            interface_id: rule.interface_id,
            source: rule.src,
            next_hop: rule.via.unwrap_or(*dst),
            metric: rule.metric,
        })
    }

    /// Returns public snapshots of IPv4 default routes.
    pub fn default_routes(&self) -> Vec<RouteInfo> {
        self.rules
            .iter()
            .filter(|rule| match rule.filter {
                IpCidr::Ipv4(cidr) => {
                    cidr.address() == Ipv4Address::UNSPECIFIED && cidr.prefix_len() == 0
                }
                _ => false,
            })
            .map(Rule::to_info)
            .collect()
    }

    /// Removes the first route with this destination on one interface and,
    /// when given, this gateway (`SIOCDELRT`). Returns whether one was removed.
    pub fn remove_matching_rule(
        &mut self,
        filter: IpCidr,
        via: Option<IpAddress>,
        interface_id: InterfaceId,
    ) -> bool {
        let Some(index) = self.rules.iter().position(|rule| {
            rule.interface_id == interface_id
                && rule.filter == filter
                && via.is_none_or(|via| rule.via == Some(via))
        }) else {
            return false;
        };
        self.rules.remove(index);
        true
    }

    /// Removes IPv4 routes owned by one interface.
    pub fn remove_ipv4_rules_for_interface(&mut self, interface_id: InterfaceId) {
        self.rules.retain(|rule| {
            !matches!(
                rule.filter,
                IpCidr::Ipv4(_) if rule.interface_id == interface_id
            )
        });
    }

    /// Atomically replaces IPv4 routes owned by one interface.
    pub fn replace_ipv4_rules_for_interface(
        &mut self,
        interface_id: InterfaceId,
        mut new_rules: Vec<Rule>,
    ) {
        self.remove_ipv4_rules_for_interface(interface_id);
        for rule in &mut new_rules {
            rule.order = self.next_order;
            self.next_order = self.next_order.saturating_add(1);
        }
        self.rules.extend(new_rules);
        self.sort_rules();
    }
}

pub(crate) type SharedRouteTable = Arc<RawSpinRwLock<RouteTable>>;

struct DeviceHandle {
    inner: Box<dyn Device>,
    interface_id: InterfaceId,
    name: String,
    stats: NetDevStats,
    pending: VecDeque<(IpAddress, Vec<u8>)>,
    ipv6: crate::device::Ipv6Config,
    ipv6_metric: u32,
}
impl DeviceHandle {
    fn new(interface_id: InterfaceId, inner: Box<dyn Device>) -> Self {
        let name = String::from(inner.name());
        Self {
            stats: NetDevStats {
                interface_id,
                name: name.clone(),
                rx_bytes: 0,
                rx_packets: 0,
                rx_errors: 0,
                rx_dropped: 0,
                tx_bytes: 0,
                tx_packets: 0,
                tx_errors: 0,
                tx_dropped: 0,
            },
            name,
            interface_id,
            inner,
            pending: VecDeque::new(),
            ipv6: Default::default(),
            ipv6_metric: 100,
        }
    }
    fn flush(&mut self, now: u64) {
        while let Some((hop, _)) = self.pending.front() {
            let mut packets = [&[][..]; 16];
            let mut n = 0;
            for (next, packet) in self.pending.iter().take(packets.len()) {
                if next != hop {
                    break;
                }
                packets[n] = packet;
                n += 1;
            }
            let count = match self.inner.send_batch(*hop, &packets[..n], now) {
                Err(NetDeviceError::Again) => break,
                Err(NetDeviceError::Dropped) => {
                    self.stats.tx_dropped += 1;
                    1
                }
                Ok((count, bytes)) if (1..=n).contains(&count) => {
                    if bytes != 0 {
                        self.stats.tx_packets += count as u64;
                        self.stats.tx_bytes += bytes as u64;
                    }
                    count
                }
                _ => {
                    self.stats.tx_errors += 1;
                    1
                }
            };
            self.pending.drain(..count);
        }
    }
}

pub(crate) struct Router {
    devices: Vec<Option<DeviceHandle>>,
    table: SharedRouteTable,
    pub(crate) taps: crate::namespace::Taps,
}
impl Router {
    pub fn new(table: SharedRouteTable) -> Self {
        Self {
            devices: Vec::new(),
            table,
            taps: Default::default(),
        }
    }
    /// Adds a route to the shared route table.
    pub fn add_rule(&mut self, rule: Rule) {
        self.table.write().add_rule(rule);
    }

    /// Removes the route matching a destination and optional gateway on one
    /// interface. Returns whether a route was removed.
    pub fn remove_rule(
        &mut self,
        filter: IpCidr,
        via: Option<IpAddress>,
        interface_id: InterfaceId,
    ) -> bool {
        self.table
            .write()
            .remove_matching_rule(filter, via, interface_id)
    }

    /// Registers a concrete device and returns its router device index.
    pub fn add_device(&mut self, interface_id: InterfaceId, mut device: Box<dyn Device>) -> usize {
        device.set_taps(self.taps.clone());
        self.devices
            .push(Some(DeviceHandle::new(interface_id, device)));
        self.devices.len() - 1
    }

    pub(crate) fn rename_device(&mut self, id: InterfaceId, name: String) {
        if let Some(index) = self.device_index_for_interface_id(id)
            && let Some(device) = self.devices[index].as_mut()
        {
            device.stats.name.clone_from(&name);
            device.name = name;
        }
    }

    /// Unregisters the device behind `interface_id` and returns its index.
    pub fn remove_device(&mut self, interface_id: InterfaceId) -> Option<usize> {
        let dev = self.device_index_for_interface_id(interface_id)?;
        self.devices[dev] = None;
        self.table.write().rules.retain(|r| r.dev != dev);

        Some(dev)
    }

    /// Returns the public interface id for a router device index.
    pub fn interface_id_for_dev(&self, dev: usize) -> Option<InterfaceId> {
        self.devices
            .get(dev)
            .and_then(Option::as_ref)
            .map(|device| device.interface_id)
    }

    /// Finds the router device index for a public interface id.
    pub fn device_index_for_interface_id(&self, interface_id: InterfaceId) -> Option<usize> {
        self.devices.iter().position(|slot| {
            slot.as_ref()
                .is_some_and(|device| device.interface_id == interface_id)
        })
    }

    /// Returns names of all registered devices.
    pub fn device_names(&self) -> Vec<String> {
        self.devices
            .iter()
            .flatten()
            .map(|device| device.name.clone())
            .collect()
    }

    /// Applies an IPv4 address/gateway update to one device and its routes.
    pub fn set_ipv4_config(
        &mut self,
        dev: usize,
        interface_id: InterfaceId,
        metric: u32,
        address: Option<Ipv4Cidr>,
        gateway: Option<IpAddress>,
    ) {
        let new_rules = self.ipv4_rules(dev, interface_id, metric, address, gateway);
        self.table
            .write()
            .replace_ipv4_rules_for_interface(interface_id, new_rules);
    }

    /// Builds the connected and default IPv4 route rules for one interface.
    pub(crate) fn ipv4_rules(
        &mut self,
        dev: usize,
        interface_id: InterfaceId,
        metric: u32,
        address: Option<Ipv4Cidr>,
        gateway: Option<IpAddress>,
    ) -> Vec<Rule> {
        if let Some(device) = self.devices[dev].as_mut() {
            device.inner.set_ipv4_addr(address);
        }

        let mut rules = Vec::new();
        if let Some(address) = address {
            rules.push(Rule::new(
                address.into(),
                None,
                dev,
                interface_id,
                address.address().into(),
                metric,
            ));
            if let Some(gateway) = gateway {
                rules.push(Rule::new(
                    Ipv4Cidr::new(Ipv4Address::UNSPECIFIED, 0).into(),
                    Some(gateway),
                    dev,
                    interface_id,
                    address.address().into(),
                    metric,
                ));
            }
        }
        rules
    }

    pub fn send_frame(&mut self, id: InterfaceId, frame: &[u8]) -> crate::NetResult<usize> {
        let device = self
            .devices
            .iter_mut()
            .flatten()
            .find(|d| d.interface_id == id)
            .ok_or(crate::NetError::NoSuchDevice)?;
        device.inner.send_frame(frame).map_err(|e| match e {
            NetDeviceError::Again => crate::NetError::WouldBlock,
            NetDeviceError::InvalidParam => crate::NetError::InvalidInput,
            _ => crate::NetError::BackendIo,
        })
    }
    pub fn set_ipv6_metric(&mut self, dev: usize, metric: u32) {
        if let Some(Some(d)) = self.devices.get_mut(dev) {
            d.ipv6_metric = metric;
            self.table
                .write()
                .replace_autoconf(dev, d.interface_id, metric, &d.ipv6);
        }
    }
    pub fn poll(&mut self, now: u64, mut receive: impl FnMut(InterfaceId, &[u8])) -> bool {
        let mut more = false;
        for (dev, slot) in self.devices.iter_mut().enumerate() {
            let Some(device) = slot else { continue };
            if device.interface_id == InterfaceId::LOOPBACK {
                continue;
            }
            device.flush(now);
            for i in 0..64 {
                let n = device
                    .inner
                    .receive(now, &mut |p| receive(device.interface_id, p));
                if n == 0 {
                    break;
                }
                device.stats.rx_packets += 1;
                device.stats.rx_bytes += n as u64;
                more |= i == 63;
            }
            device.flush(now);
            if let Some(config) = device.inner.ipv6_config()
                && &device.ipv6 != config
            {
                self.table.write().replace_autoconf(
                    dev,
                    device.interface_id,
                    device.ipv6_metric,
                    config,
                );
                device.ipv6.link_local = config.link_local;
                device.ipv6.router = config.router;
                device.ipv6.addresses.clone_from(&config.addresses);
            }
            let (rx, tx) = device.inner.drops();
            device.stats.rx_dropped += rx;
            device.stats.tx_dropped += tx;
        }
        more
    }
    pub fn enqueue_on_device(&mut self, dev: usize, hop: IpAddress, packet: Vec<u8>) -> bool {
        let Some(d) = self.devices.get_mut(dev).and_then(Option::as_mut) else {
            return false;
        };
        if d.pending.len() >= 128 {
            d.stats.tx_dropped += 1;
            return false;
        }
        d.pending.push_back((hop, packet));
        true
    }
    pub fn flush(&mut self, now: u64) {
        for d in self.devices.iter_mut().flatten() {
            d.flush(now);
        }
    }
    pub fn send_on_device(&mut self, dev: usize, hop: IpAddress, packet: &[u8], now: u64) -> bool {
        if !self.enqueue_on_device(dev, hop, packet.to_vec()) {
            return false;
        }
        if let Some(d) = self.devices[dev].as_mut() {
            d.flush(now);
        }
        true
    }
    pub fn account_local(&mut self, len: usize) {
        if let Some(Some(d)) = self.devices.first_mut() {
            d.stats.tx_bytes += len as u64;
            d.stats.rx_bytes += len as u64;
            d.stats.tx_packets += 1;
            d.stats.rx_packets += 1;
        }
    }
    pub fn deadline(&self) -> Option<u64> {
        self.devices
            .iter()
            .flatten()
            .filter_map(|d| d.inner.deadline())
            .min()
    }
    pub fn arp_entries(&self, now: u64) -> Vec<ArpEntry> {
        self.devices
            .iter()
            .flatten()
            .flat_map(|d| d.inner.arp_entries(now))
            .collect()
    }
    pub fn net_dev_stats(&self) -> Vec<NetDevStats> {
        self.devices
            .iter()
            .flatten()
            .map(|d| d.stats.clone())
            .collect()
    }
}
