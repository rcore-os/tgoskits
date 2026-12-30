//! Interface-scoped IPv6 configuration. The link owner publishes the source
//! and its on-link prefix together so ND and routing see the same binding.
use super::*;

fn subnet(address: Ipv6Addr, prefix: u8) -> NetResult<Ipv6Addr> {
    if prefix > 128 {
        return Err(NetError::InvalidInput);
    }
    let mask = u128::MAX.checked_shl(u32::from(128 - prefix)).unwrap_or(0);
    Ok((address.to_bits() & mask).into())
}

impl NetworkNamespace {
    /// Returns the addresses currently assigned to each interface, including SLAAC.
    pub fn ipv6_addresses(&self) -> Vec<(InterfaceId, Ipv6Addr, u8)> {
        self.control.routes.read().ipv6_addresses().collect()
    }

    /// Returns the routing table in lookup order with destinations in network form.
    pub fn routes(&self) -> Vec<RouteInfo> {
        self.control
            .routes
            .read()
            .routes()
            .copied()
            .map(|mut route| {
                route.filter = match route.filter {
                    IpCidr::Ipv4(cidr) => cidr.network().into(),
                    IpCidr::Ipv6(ip, bits) => {
                        IpCidr::Ipv6(subnet(ip, bits).expect("validated prefix"), bits)
                    }
                };
                route
            })
            .collect()
    }

    /// Assigns a static unicast address and its connected route.
    pub fn add_ipv6_address(&self, id: InterfaceId, address: Ipv6Addr, prefix: u8) -> NetResult {
        if prefix > 128
            || address.is_unspecified()
            || address.is_multicast()
            || address.to_ipv4_mapped().is_some()
            || (address.is_loopback() && id != InterfaceId::LOOPBACK)
        {
            return Err(NetError::InvalidInput);
        }
        self.configure(id, move |service| {
            service.update_ipv6(id, |dev, routes| {
                if routes.owns_ipv6_on(id, address) {
                    return Err(NetError::AlreadyExists);
                }
                // Linux's default priority for a kernel-created IPv6 prefix.
                if !routes.add_rule(Rule::ipv6_address(dev, id, 256, address, prefix)) {
                    return Err(NetError::NoMemory);
                }
                Ok(())
            })
        })
    }

    /// Withdraws a static address without disturbing other addresses on the link.
    pub fn del_ipv6_address(&self, id: InterfaceId, address: Ipv6Addr, prefix: u8) -> NetResult {
        if prefix > 128 {
            return Err(NetError::InvalidInput);
        }
        self.configure(id, move |service| {
            service.update_ipv6(id, |_, routes| {
                routes
                    .remove_ipv6_address(id, address, prefix)
                    .then_some(())
                    .ok_or(NetError::AddrNotAvailable)
            })
        })
    }

    /// Installs a unicast IPv6 route. A gateway must already be reachable on-link.
    pub fn add_ipv6_route(
        &self,
        id: InterfaceId,
        destination: Ipv6Addr,
        prefix: u8,
        gateway: Option<Ipv6Addr>,
        metric: u32,
    ) -> NetResult {
        let destination = subnet(destination, prefix)?;
        if gateway.is_some_and(|ip| ip.is_unspecified() || ip.is_multicast() || ip.is_loopback()) {
            return Err(NetError::InvalidInput);
        }
        self.configure(id, move |service| {
            service.update_ipv6(id, |dev, routes| {
                let filter = IpCidr::Ipv6(destination, prefix);
                let via = gateway.map(IpAddr::V6);
                if routes.routes().any(|r| {
                    r.interface_id == id
                        && r.metric == metric
                        && r.via == via
                        && r.filter.prefix_len() == prefix
                        && r.filter.contains_addr(&destination.into())
                }) {
                    return Err(NetError::AlreadyExists);
                }
                if let Some(hop) = gateway
                    && (routes.owns_ipv6_on(id, hop)
                        || !routes.routes().any(|r| {
                            r.interface_id == id
                                && r.via.is_none()
                                && r.filter.contains_addr(&hop.into())
                        }))
                {
                    return Err(NetError::NetworkUnreachable);
                }
                // A link-local next hop may carry global traffic. Select a source
                // for the destination, independently of the gateway's scope.
                let source = routes
                    .ipv6_addresses()
                    .filter(|(owner, ..)| *owner == id)
                    .max_by_key(|(_, addr, bits)| {
                        (
                            addr.is_unicast_link_local() == destination.is_unicast_link_local(),
                            IpCidr::Ipv6(*addr, *bits).contains_addr(&destination.into()),
                            (addr.to_bits() ^ destination.to_bits()).leading_zeros(),
                        )
                    })
                    .map(|(_, addr, _)| addr)
                    .ok_or(NetError::NoSuchDeviceOrAddress)?;
                if !routes.add_rule(Rule::new(filter, via, dev, id, source.into(), metric)) {
                    return Err(NetError::NoMemory);
                }
                Ok(())
            })
        })
    }

    /// Deletes a matching static route. Zero metric means any priority.
    pub fn del_ipv6_route(
        &self,
        id: InterfaceId,
        destination: Ipv6Addr,
        prefix: u8,
        gateway: Option<Ipv6Addr>,
        metric: u32,
    ) -> NetResult {
        let destination = subnet(destination, prefix)?;
        self.configure(id, move |service| {
            service.update_ipv6(id, |_, routes| {
                routes
                    .remove_ipv6_route(id, destination, prefix, gateway, metric)
                    .then_some(())
                    .ok_or(NetError::NotFound)
            })
        })
    }
}
