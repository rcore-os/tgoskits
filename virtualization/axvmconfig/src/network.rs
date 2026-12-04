//! Per-guest network mode and static access policy.

use alloc::{collections::BTreeSet, vec::Vec};
use core::net::IpAddr;

use crate::{AxVmConfigError, AxVmConfigResult};

/// Selects the host-controlled network or the legacy bridge.
#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GuestNetworkMode {
    /// A private link with default-deny access policy.
    #[default]
    Isolated,
    /// Explicit opt-in to the legacy shared network and independent channels.
    Shared,
}

/// One address family on a private guest link.
#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestNetworkLink {
    pub guest: IpAddr,
    pub gateway: IpAddr,
    pub prefix_len: u8,
}

/// Network endpoint class an authorization addresses.
#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(
    Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum GuestNetworkTarget {
    Host,
    Guest,
    External,
}

/// Transport protocols with an explicit destination port.
#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(
    Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum GuestNetworkProtocol {
    Tcp,
    Udp,
}

/// Permits connections from this VM to one transport endpoint.
#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(
    Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct GuestNetworkRule {
    pub target: GuestNetworkTarget,
    pub destination: IpAddr,
    pub protocol: GuestNetworkProtocol,
    pub port: u16,
}

/// Network policy supplied by the host operator for one VM.
#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GuestNetworkConfig {
    pub mode: GuestNetworkMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipv4: Option<GuestNetworkLink>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipv6: Option<GuestNetworkLink>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<GuestNetworkRule>,
}

impl GuestNetworkConfig {
    /// Validates the mode, link addresses and authorization rules together.
    pub fn validate(&self) -> AxVmConfigResult {
        if self.mode == GuestNetworkMode::Shared {
            return if self.ipv4.is_none() && self.ipv6.is_none() && self.allow.is_empty() {
                Ok(())
            } else {
                Err(AxVmConfigError::InvalidNetwork(
                    "shared mode cannot carry isolated link settings",
                ))
            };
        }
        for (link, ipv4) in [(self.ipv4, true), (self.ipv6, false)] {
            if let Some(link) = link {
                link.validate(ipv4)?;
            }
        }
        let mut seen = BTreeSet::new();
        for rule in &self.allow {
            let link = if rule.destination.is_ipv4() {
                self.ipv4
            } else {
                self.ipv6
            }
            .ok_or(AxVmConfigError::InvalidNetwork(
                "rule requires a static link of the destination address family",
            ))?;
            if rule.port == 0 || !unicast(rule.destination) || rule.destination == link.guest {
                return Err(AxVmConfigError::InvalidNetwork(
                    "rule requires a reachable unicast destination and nonzero port",
                ));
            }
            if (rule.target == GuestNetworkTarget::Host) != (rule.destination == link.gateway) {
                return Err(AxVmConfigError::InvalidNetwork(
                    "only host rules may target the local link gateway",
                ));
            }
            if !seen.insert(*rule) {
                return Err(AxVmConfigError::InvalidNetwork(
                    "duplicate authorization rule",
                ));
            }
        }
        Ok(())
    }
}

impl GuestNetworkLink {
    fn validate(self, ipv4: bool) -> AxVmConfigResult {
        let valid_subnet = match (self.guest, self.gateway) {
            (IpAddr::V4(guest), IpAddr::V4(gateway))
                if ipv4 && (1..=31).contains(&self.prefix_len) =>
            {
                let host_bits = 32 - self.prefix_len;
                let guest = u32::from(guest);
                let gateway = u32::from(gateway);
                let host_mask = u32::MAX >> self.prefix_len;
                let usable = |ip| {
                    self.prefix_len == 31 || (ip & host_mask != 0 && ip & host_mask != host_mask)
                };
                guest >> host_bits == gateway >> host_bits && usable(guest) && usable(gateway)
            }
            (IpAddr::V6(guest), IpAddr::V6(gateway))
                if !ipv4 && (1..=127).contains(&self.prefix_len) =>
            {
                let host_bits = 128 - self.prefix_len;
                u128::from(guest) >> host_bits == u128::from(gateway) >> host_bits
            }
            _ => false,
        };
        if !valid_subnet
            || !unicast(self.guest)
            || !unicast(self.gateway)
            || self.guest == self.gateway
        {
            return Err(AxVmConfigError::InvalidNetwork(
                "guest and gateway must be distinct unicast addresses on the same static link",
            ));
        }
        Ok(())
    }
}

fn unicast(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            !address.is_unspecified()
                && !address.is_loopback()
                && address.octets()[0] < 224
                && address.octets()[0] != 0
        }
        IpAddr::V6(address) => {
            !address.is_unspecified()
                && !address.is_loopback()
                && !address.is_multicast()
                && address.to_ipv4_mapped().is_none()
        }
    }
}
