//! Interface-scoped IPv6 configuration. The link owner publishes the source
//! and its on-link prefix together so ND and routing see the same binding.
use super::*;
use crate::Ipv6AddressState;

pub(super) fn subnet(address: Ipv6Addr, prefix: u8) -> NetResult<Ipv6Addr> {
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

    /// Lists all assignments, including those not yet usable as sources.
    pub fn ipv6_assignments(&self) -> Vec<(InterfaceId, Ipv6Addr, u8, Ipv6AddressState)> {
        self.control.routes.read().ipv6_assignments().collect()
    }

    /// Immediately assigns a trusted static address and its connected route.
    pub fn add_ipv6_address(&self, id: InterfaceId, address: Ipv6Addr, prefix: u8) -> NetResult {
        self.configure_ipv6_address(id, address, prefix, true)
    }

    /// Installs a manual address. Unless explicitly skipped, duplicate
    /// detection runs on multicast links supporting neighbor discovery.
    pub fn configure_ipv6_address(
        &self,
        id: InterfaceId,
        address: Ipv6Addr,
        prefix: u8,
        no_dad: bool,
    ) -> NetResult {
        if prefix > 128
            || address.is_unspecified()
            || address.is_multicast()
            || address.to_ipv4_mapped().is_some()
            || (address.is_loopback() && id != InterfaceId::LOOPBACK)
        {
            return Err(NetError::InvalidInput);
        }
        self.configure(id, move |service| {
            service.assign_ipv6(id, address, prefix, no_dad)
        })
    }

    /// Withdraws a static address without disturbing other addresses on the link.
    pub fn del_ipv6_address(&self, id: InterfaceId, address: Ipv6Addr, prefix: u8) -> NetResult {
        if prefix > 128 {
            return Err(NetError::InvalidInput);
        }
        self.configure(id, move |service| {
            service.update_ipv6(id, |_, _, routes| {
                routes
                    .remove_ipv6_address(id, address, prefix)
                    .then_some(())
                    .ok_or(NetError::AddrNotAvailable)
            })?;
            service.cancel_dad(id, address);
            Ok(())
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
            service.update_ipv6(id, |dev, _, routes| {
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
            service.update_ipv6(id, |_, _, routes| {
                routes
                    .remove_ipv6_route(id, destination, prefix, gateway, metric)
                    .then_some(())
                    .ok_or(NetError::NotFound)
            })
        })
    }
}
