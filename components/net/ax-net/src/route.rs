//! Multi-interface routing for a single owner or an externally synchronized
//! control plane. The device slot is a caller-owned index. Stable interface
//! identifiers can survive device table reordering. Lookups never allocate.
use alloc::vec::Vec;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::addr::{IpCidr, Ipv4Cidr};

/// Stable network interface identifier.
///
/// The numeric value is also used as the Linux ifindex exposed by Starry.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct InterfaceId(u32);

impl InterfaceId {
    /// Stable interface identifier assigned to the loopback interface.
    pub const LOOPBACK: Self = Self(1);

    /// Creates an interface identifier from its raw numeric value.
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the raw numeric identifier.
    pub const fn get(self) -> u32 {
        self.0
    }

    /// Convert to Linux ifindex (i32).
    pub const fn to_linux_ifindex(self) -> i32 {
        self.0 as i32
    }

    /// Create from Linux ifindex (i32), rejecting invalid values.
    pub const fn from_linux_ifindex(ifindex: i32) -> Option<Self> {
        if ifindex > 0 {
            Some(Self(ifindex as u32))
        } else {
            None
        }
    }
}

/// Public route snapshot.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct RouteInfo {
    /// Destination prefix.
    pub filter: IpCidr,
    /// Optional gateway/next hop.
    pub via: Option<IpAddr>,
    /// Egress interface.
    pub interface_id: InterfaceId,
    /// Source address selected by this route.
    pub source: IpAddr,
    /// Route metric; lower values are preferred.
    pub metric: u32,
}

/// Egress choice for one destination.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct RouteDecision {
    /// Selected router device index.
    pub dev: usize,
    /// Selected public interface id.
    pub interface_id: InterfaceId,
    /// Source address that should be used for this route.
    pub source: IpAddr,
    /// Next hop to pass to the device.
    pub next_hop: IpAddr,
    /// Metric of the selected route.
    pub metric: u32,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum Origin {
    Static,
    Address,
    Autoconf,
}

/// A route associated with a caller-owned egress slot.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Rule {
    info: RouteInfo,
    dev: usize,
    origin: Origin,
}

impl Rule {
    /// Describes an explicit route. The table validates address families
    /// before installing it.
    pub const fn new(
        filter: IpCidr,
        via: Option<IpAddr>,
        dev: usize,
        interface_id: InterfaceId,
        source: IpAddr,
        metric: u32,
    ) -> Self {
        Self {
            info: RouteInfo {
                filter,
                via,
                interface_id,
                source,
                metric,
            },
            dev,
            origin: Origin::Static,
        }
    }

    /// Installs an IPv6 address and its connected prefix as one entry.
    /// A route's preferred source alone never grants local ownership.
    pub fn ipv6_address(
        dev: usize,
        id: InterfaceId,
        metric: u32,
        address: Ipv6Addr,
        prefix: u8,
    ) -> Self {
        let mut rule = Self::new(
            IpCidr::Ipv6(address, prefix),
            None,
            dev,
            id,
            address.into(),
            metric,
        );
        rule.origin = Origin::Address;
        rule
    }

    fn bound_ipv6(&self) -> Option<(InterfaceId, Ipv6Addr, u8)> {
        let IpCidr::Ipv6(ip, prefix) = self.info.filter else {
            return None;
        };
        (self.origin != Origin::Static
            && self.info.source == IpAddr::V6(ip)
            && self.info.via.is_none())
        .then_some((self.info.interface_id, ip, prefix))
    }

    /// Builds connected and optional default routes for a static address or
    /// DHCP lease. An absent address withdraws both routes on replacement.
    pub fn ipv4(
        dev: usize,
        id: InterfaceId,
        metric: u32,
        address: Option<Ipv4Cidr>,
        gateway: Option<Ipv4Addr>,
    ) -> Vec<Self> {
        let Some(address) = address else {
            return Vec::new();
        };
        let source = address.address().into();
        let mut routes = Vec::with_capacity(1 + usize::from(gateway.is_some()));
        routes.push(Self::new(address.into(), None, dev, id, source, metric));
        if let Some(gateway) = gateway {
            routes.push(Self::new(
                Ipv4Cidr::new(Ipv4Addr::UNSPECIFIED, 0).into(),
                Some(gateway.into()),
                dev,
                id,
                source,
                metric,
            ));
        }
        routes
    }

    fn valid(&self) -> bool {
        let info = self.info;
        let v4 = matches!(info.filter, IpCidr::Ipv4(_));
        info.interface_id.get() != 0
            && info.filter.prefix_len() <= if v4 { 32 } else { 128 }
            && info.source.is_ipv4() == v4
            && info.via.is_none_or(|ip| ip.is_ipv4() == v4)
    }
}

/// Longest prefix wins, followed by lowest metric and earliest insertion.
/// Equal-priority entries keep their relative order across unrelated updates.
#[derive(Default, Debug)]
pub struct RouteTable {
    rules: Vec<Rule>,
    limit: Option<usize>,
}

impl RouteTable {
    /// Creates an empty table without allocating.
    pub const fn new() -> Self {
        Self {
            rules: Vec::new(),
            limit: None,
        }
    }

    /// Preallocates all route slots for a fixed memory budget. An update
    /// exceeding this limit is rejected before withdrawing any old routes.
    pub fn with_limit(limit: usize) -> Result<Self, crate::Error> {
        let mut rules = Vec::new();
        rules
            .try_reserve_exact(limit)
            .map_err(|_| crate::Error::NoBuffer)?;
        Ok(Self {
            rules,
            limit: Some(limit),
        })
    }

    fn fits(&self, removed: usize, added: usize) -> bool {
        self.limit
            .is_none_or(|limit| added <= limit - (self.rules.len() - removed))
    }

    /// Adds a route, returning false without modifying the table for an
    /// invalid prefix, mixed address families, zero interface number or a full table.
    pub fn add_rule(&mut self, rule: Rule) -> bool {
        if !rule.valid() || !self.fits(0, 1) {
            return false;
        }
        let key = |r: &Rule| {
            (
                core::cmp::Reverse(r.info.filter.prefix_len()),
                r.info.metric,
            )
        };
        let position = self.rules.partition_point(|r| key(r) <= key(&rule));
        self.rules.insert(position, rule);
        true
    }

    /// Iterates over routes in lookup order without copying the table.
    pub fn routes(&self) -> impl Iterator<Item = &RouteInfo> {
        self.rules.iter().map(|r| &r.info)
    }

    /// Tests IPv6 ownership on a particular interface, including link-local scope.
    pub fn owns_ipv6_on(&self, id: InterfaceId, addr: Ipv6Addr) -> bool {
        self.ipv6_addresses()
            .any(|(owner, ip, _)| owner == id && ip == addr)
    }

    /// Lists assigned addresses once, excluding gateways and multicast routes.
    pub fn ipv6_addresses(&self) -> impl Iterator<Item = (InterfaceId, Ipv6Addr, u8)> + '_ {
        self.rules.iter().filter_map(Rule::bound_ipv6)
    }

    /// Removes one configured address and the connected prefix it owns.
    pub fn remove_ipv6_address(&mut self, id: InterfaceId, ip: Ipv6Addr, prefix: u8) -> bool {
        let Some(index) = self
            .rules
            .iter()
            .position(|r| r.origin == Origin::Address && r.bound_ipv6() == Some((id, ip, prefix)))
        else {
            return false;
        };
        self.rules.remove(index);
        self.refresh_ipv6_sources(id);
        true
    }

    /// Drops IPv6 configuration when the device no longer supports IPv6.
    pub fn clear_ipv6(&mut self, id: InterfaceId) {
        self.rules
            .retain(|r| r.info.interface_id != id || r.info.source.is_ipv4());
    }

    /// Removes only a user route. An unspecified metric or gateway is a wildcard.
    pub fn remove_ipv6_route(
        &mut self,
        id: InterfaceId,
        destination: Ipv6Addr,
        prefix: u8,
        via: Option<Ipv6Addr>,
        metric: u32,
    ) -> bool {
        let Some(index) = self.rules.iter().position(|r| {
            r.origin == Origin::Static
                && r.info.interface_id == id
                && r.info.filter == IpCidr::Ipv6(destination, prefix)
                && via.is_none_or(|ip| r.info.via == Some(ip.into()))
                && (metric == 0 || r.info.metric == metric)
        }) else {
            return false;
        };
        self.rules.remove(index);
        true
    }

    // Run on configuration changes only. A static route must never retain
    // a source after DAD failure, lease expiry or manual address removal.
    fn refresh_ipv6_sources(&mut self, id: InterfaceId) {
        let mut index = 0;
        while index < self.rules.len() {
            let rule = self.rules[index];
            if let IpAddr::V6(source) = rule.info.source
                && rule.origin == Origin::Static
                && rule.info.interface_id == id
                && !self.owns_ipv6_on(id, source)
            {
                let replacement = self.ipv6_addresses().find_map(|(owner, ip, _)| {
                    (owner == id && ip.is_unicast_link_local() == source.is_unicast_link_local())
                        .then_some(ip)
                });
                if let Some(ip) = replacement {
                    self.rules[index].info.source = ip.into();
                } else {
                    self.rules.remove(index);
                    continue;
                }
            }
            index += 1;
        }
    }

    /// Replaces only the routes learned by IPv6 stateless configuration.
    /// Manual routes and routes on other devices remain intact.
    pub fn replace_autoconf(
        &mut self,
        dev: usize,
        id: InterfaceId,
        metric: u32,
        link_local: Option<Ipv6Addr>,
        addresses: &[Ipv6Addr],
        router: Option<Ipv6Addr>,
    ) -> bool {
        let replaces = |r: &Rule| r.dev == dev && r.origin == Origin::Autoconf;
        let old = self.rules.iter().filter(|r| replaces(r)).count();
        let required = link_local.map_or(0, |_| {
            2 + addresses.len() * (1 + usize::from(router.is_some()))
        });
        if id.get() == 0 || !self.fits(old, required) {
            return false;
        }
        self.rules.retain(|r| !replaces(r));
        let Some(local) = link_local else {
            self.refresh_ipv6_sources(id);
            return true;
        };
        let mut add = |prefix: Ipv6Addr, bits, via, source: Ipv6Addr| {
            let mut rule = Rule::new(
                IpCidr::Ipv6(prefix, bits),
                via,
                dev,
                id,
                source.into(),
                metric,
            );
            rule.origin = Origin::Autoconf;
            self.add_rule(rule);
        };
        add(local, 64, None, local);
        add(Ipv6Addr::new(0xff00, 0, 0, 0, 0, 0, 0, 0), 8, None, local);
        for &address in addresses {
            add(address, 64, None, address);
            if let Some(gateway) = router {
                add(Ipv6Addr::UNSPECIFIED, 0, Some(gateway.into()), address);
            }
        }
        self.refresh_ipv6_sources(id);
        true
    }

    /// Chooses an egress and preferred source among currently usable links.
    pub fn select_route_if(
        &self,
        dst: &IpAddr,
        mut is_usable: impl FnMut(InterfaceId) -> bool,
    ) -> Option<RouteDecision> {
        self.select_rule(dst, |r| is_usable(r.interface_id))
    }

    /// Preserves an existing source. A loopback route owns its entire prefix.
    pub fn select_route_for_source(&self, dst: &IpAddr, source: &IpAddr) -> Option<RouteDecision> {
        let mut route = self.select_rule(dst, |r| {
            &r.source == source
                || match *source {
                    IpAddr::V4(_) => {
                        r.interface_id == InterfaceId::LOOPBACK && r.filter.contains_addr(source)
                    }
                    IpAddr::V6(ip) => self.owns_ipv6_on(r.interface_id, ip),
                }
        })?;
        route.source = *source;
        Some(route)
    }

    fn select_rule(
        &self,
        dst: &IpAddr,
        mut accepts: impl FnMut(&RouteInfo) -> bool,
    ) -> Option<RouteDecision> {
        let rule = self
            .rules
            .iter()
            .find(|r| r.info.filter.contains_addr(dst) && accepts(&r.info))?;
        let info = rule.info;
        Some(RouteDecision {
            dev: rule.dev,
            interface_id: info.interface_id,
            source: info.source,
            next_hop: info.via.unwrap_or(*dst),
            metric: info.metric,
        })
    }

    /// Returns IPv4 default routes in lookup order.
    pub fn default_routes(&self) -> Vec<RouteInfo> {
        self.routes()
            .filter(|r| matches!(r.filter,IpCidr::Ipv4(c) if c.prefix_len()==0))
            .copied()
            .collect()
    }

    /// Removes the best matching entry, optionally constrained by gateway.
    pub fn remove_matching_rule(
        &mut self,
        filter: IpCidr,
        via: Option<IpAddr>,
        interface_id: InterfaceId,
    ) -> bool {
        let Some(index) = self.routes().position(|r| {
            r.interface_id == interface_id
                && r.filter == filter
                && via.is_none_or(|ip| r.via == Some(ip))
        }) else {
            return false;
        };
        self.rules.remove(index);
        true
    }

    /// Withdraws every route using a detached device before its slot is reused.
    pub fn remove_device(&mut self, dev: usize) {
        self.rules.retain(|r| r.dev != dev);
    }

    /// Withdraws an interface's IPv4 routes while retaining IPv6 state.
    pub fn remove_ipv4_rules_for_interface(&mut self, id: InterfaceId) {
        self.rules
            .retain(|r| r.info.interface_id != id || !matches!(r.info.filter, IpCidr::Ipv4(_)));
    }

    /// Replaces an interface's IPv4 routes as one operation. A malformed
    /// update leaves the previous routes installed.
    pub fn replace_ipv4_rules_for_interface(&mut self, id: InterfaceId, rules: Vec<Rule>) -> bool {
        if rules.iter().any(|r| {
            !r.valid() || r.info.interface_id != id || !matches!(r.info.filter, IpCidr::Ipv4(_))
        }) {
            return false;
        }
        let old = self
            .routes()
            .filter(|r| r.interface_id == id && matches!(r.filter, IpCidr::Ipv4(_)))
            .count();
        if !self.fits(old, rules.len()) {
            return false;
        }
        self.remove_ipv4_rules_for_interface(id);
        for rule in rules {
            self.add_rule(rule);
        }
        true
    }
}
