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

/// A route associated with a caller-owned egress slot.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Rule {
    info: RouteInfo,
    dev: usize,
    automatic: bool,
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
            automatic: false,
        }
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
        self.routes()
            .any(|r| r.interface_id == id && r.source == IpAddr::V6(addr))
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
        let replaces = |r: &Rule| r.dev == dev && r.automatic;
        let old = self.rules.iter().filter(|r| replaces(r)).count();
        let required = link_local.map_or(0, |_| {
            2 + addresses.len() * (1 + usize::from(router.is_some()))
        });
        if id.get() == 0 || !self.fits(old, required) {
            return false;
        }
        self.rules.retain(|r| !replaces(r));
        let Some(local) = link_local else { return true };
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
        add(local, 64, None, local);
        add(Ipv6Addr::new(0xff00, 0, 0, 0, 0, 0, 0, 0), 8, None, local);
        for &address in addresses {
            add(address, 64, None, address);
            if let Some(gateway) = router {
                add(Ipv6Addr::UNSPECIFIED, 0, Some(gateway.into()), address);
            }
        }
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
                || (r.interface_id == InterfaceId::LOOPBACK && r.filter.contains_addr(source))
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
