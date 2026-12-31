//! Network prefixes and hardware addresses shared by routing and device adapters.
use core::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

/// A six-octet IEEE 802 link address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EthernetAddress(pub [u8; 6]);
impl EthernetAddress {
    /// Octets in wire order.
    pub const fn as_bytes(&self) -> &[u8; 6] {
        &self.0
    }
}
impl fmt::Display for EthernetAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}")
    }
}
impl From<[u8; 6]> for EthernetAddress {
    fn from(mac: [u8; 6]) -> Self {
        Self(mac)
    }
}
/// Interface address with a validated IPv4 prefix length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ipv4Cidr(Ipv4Addr, u8);
impl Ipv4Cidr {
    /// Constructs a known IPv4 prefix.
    ///
    /// # Panics
    /// Panics for lengths above 32. Use [`IpCidr::new`] for external input.
    pub const fn new(ip: Ipv4Addr, bits: u8) -> Self {
        assert!(bits <= 32);
        Self(ip, bits)
    }
    /// Configured host address.
    pub fn address(self) -> Ipv4Addr {
        self.0
    }
    /// Prefix length in bits.
    pub fn prefix_len(self) -> u8 {
        self.1
    }
    /// Subnet mask.
    pub fn netmask(self) -> Ipv4Addr {
        mask_from_prefix(self.1)
    }
    /// Network with host bits cleared.
    pub fn network(self) -> Self {
        Self(self.0 & self.netmask(), self.1)
    }
    /// Whether the prefix contains the host.
    pub fn contains_addr(self, ip: &Ipv4Addr) -> bool {
        (*ip & self.netmask()) == self.network().0
    }
    /// Directed broadcast, if the subnet has one.
    pub fn broadcast(self) -> Option<Ipv4Addr> {
        (self.1 < 31).then(|| self.0 | !self.netmask())
    }
}
/// A route destination prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpCidr {
    /// IPv4 prefix.
    Ipv4(Ipv4Cidr),
    /// IPv6 prefix.
    Ipv6(Ipv6Addr, u8),
}
impl From<Ipv4Cidr> for IpCidr {
    fn from(ip: Ipv4Cidr) -> Self {
        Self::Ipv4(ip)
    }
}
impl IpCidr {
    /// Validates an externally supplied prefix length for the address family.
    pub const fn new(ip: IpAddr, bits: u8) -> Option<Self> {
        match ip {
            IpAddr::V4(v) if bits <= 32 => Some(Self::Ipv4(Ipv4Cidr::new(v, bits))),
            IpAddr::V6(v) if bits <= 128 => Some(Self::Ipv6(v, bits)),
            _ => None,
        }
    }

    /// Number of bits participating in a route lookup.
    pub fn prefix_len(self) -> u8 {
        match self {
            Self::Ipv4(v) => v.prefix_len(),
            Self::Ipv6(_, n) => n,
        }
    }
    /// Prefix match in the given family.
    pub fn contains_addr(self, ip: &IpAddr) -> bool {
        match (self, ip) {
            (Self::Ipv4(c), IpAddr::V4(v)) => c.contains_addr(v),
            (Self::Ipv6(a, n), IpAddr::V6(v)) => {
                (a.to_bits() ^ v.to_bits()).leading_zeros() >= u32::from(n)
            }
            _ => false,
        }
    }
}
/// IPv4 network mask for a validated prefix length.
///
/// # Panics
/// Panics when the prefix length exceeds 32.
pub const fn mask_from_prefix(prefix: u8) -> Ipv4Addr {
    assert!(prefix <= 32);
    Ipv4Addr::from_bits(if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    })
}
impl fmt::Display for Ipv4Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.0, self.1)
    }
}
