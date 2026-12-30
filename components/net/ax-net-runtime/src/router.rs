//! Namespace-local routes and bounded device egress queues.
use alloc::{boxed::Box, collections::VecDeque, string::String, sync::Arc, vec::Vec};
use core::net::IpAddr;

use ax_sync::RawSpinRwLock;

use crate::{
    InterfaceId, IpCidr, Ipv4Cidr,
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

pub use ax_net::route::{RouteDecision, RouteTable, Rule};

pub(crate) type SharedRouteTable = Arc<RawSpinRwLock<RouteTable>>;

struct DeviceHandle {
    inner: Box<dyn Device>,
    control: Option<crate::queue_runtime::LinkControl>,
    interface_id: InterfaceId,
    name: String,
    stats: NetDevStats,
    pending: VecDeque<(IpAddr, Vec<u8>)>,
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
            control: None,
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
    /// Move each link to exactly one protocol worker. Slot numbers are
    /// stable across workers because route decisions carry the slot index.
    pub(crate) fn partition(self, owners: &[usize], count: usize) -> Vec<Self> {
        debug_assert_eq!(self.devices.len(), owners.len());
        let mut routers: Vec<_> = (0..count)
            .map(|_| Self {
                devices: (0..owners.len()).map(|_| None).collect(),
                table: self.table.clone(),
                taps: self.taps.clone(),
            })
            .collect();
        for (dev, device) in self.devices.into_iter().enumerate() {
            routers[owners[dev]].devices[dev] = device;
        }
        routers
    }

    pub(crate) fn slot_count(&self) -> usize {
        self.devices.len()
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
        via: Option<IpAddr>,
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

    pub(crate) fn bind_control(
        &mut self,
        id: InterfaceId,
        control: crate::queue_runtime::LinkControl,
    ) {
        let device = self
            .devices
            .iter_mut()
            .flatten()
            .find(|device| device.interface_id == id)
            .expect("published device has a router slot");
        assert!(device.control.is_none());
        device.control = Some(control);
    }

    pub(crate) fn set_rx_mode(
        &mut self,
        id: InterfaceId,
        mode: crate::NetRxMode,
    ) -> crate::NetResult {
        self.devices
            .iter_mut()
            .flatten()
            .find(|device| device.interface_id == id)
            .and_then(|device| device.control.as_mut())
            .ok_or(crate::NetError::OperationNotSupported)?
            .set_rx_mode(mode)
            .map_err(crate::map_driver_net_error)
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
        self.table.write().remove_device(dev);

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
        gateway: Option<IpAddr>,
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
        gateway: Option<IpAddr>,
    ) -> Vec<Rule> {
        if let Some(device) = self.devices[dev].as_mut() {
            device.inner.set_ipv4_addr(address);
        }

        let gateway = gateway.and_then(|ip| match ip {
            IpAddr::V4(ip) => Some(ip),
            _ => None,
        });
        Rule::ipv4(dev, interface_id, metric, address, gateway)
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
            self.table.write().replace_autoconf(
                dev,
                d.interface_id,
                metric,
                d.ipv6.link_local,
                &d.ipv6.addresses,
                d.ipv6.router,
            );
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
                    config.link_local,
                    &config.addresses,
                    config.router,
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
    pub fn enqueue_on_device(&mut self, dev: usize, hop: IpAddr, packet: Vec<u8>) -> bool {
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
    pub fn send_on_device(&mut self, dev: usize, hop: IpAddr, packet: &[u8], now: u64) -> bool {
        if !self.enqueue_on_device(dev, hop, packet.to_vec()) {
            return false;
        }
        if let Some(d) = self.devices[dev].as_mut() {
            d.flush(now);
        }
        true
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
