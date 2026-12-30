//! IP link endpoints. DMA ownership remains in the queue runtime.
use alloc::{string::String, vec::Vec};
use core::net::IpAddr;

use crate::Ipv4Cidr;
mod driver;
mod ethernet;

mod tun;
#[cfg(feature = "vsock")]
mod vsock;

pub use driver::*;
pub use ethernet::*;
pub use tun::{TunEndpoint, TunShared};
pub(crate) use tun::{create_tap, create_tun, tap_mac};
#[cfg(feature = "vsock")]
pub use vsock::*;

#[derive(Clone, Debug, Eq, PartialEq)]
/// One neighbor or ARP entry reported by a device for userspace queries.
pub struct ArpEntry {
    /// IPv4 address in network byte order.
    pub ip_addr: [u8; 4],
    /// ARP hardware type.
    pub hw_type: u16,
    /// ARP entry flags exposed to userspace.
    pub flags: u16,
    /// Link-layer address.
    pub hw_addr: [u8; 6],
    /// Interface name that owns this neighbor entry.
    pub device: String,
}

#[derive(Default, Eq, PartialEq)]
pub(crate) struct Ipv6Config {
    pub link_local: Option<core::net::Ipv6Addr>,
    pub addresses: Vec<core::net::Ipv6Addr>,
    pub router: Option<core::net::Ipv6Addr>,
}

pub(crate) trait Device: Send {
    fn ipv6_config(&self) -> Option<&Ipv6Config> {
        None
    }
    fn name(&self) -> &str;
    fn send_frame(&mut self, _frame: &[u8]) -> NetDeviceResult<usize> {
        Err(NetDeviceError::InvalidParam)
    }

    fn receive(
        &mut self,
        now: u64,
        taps: &mut crate::namespace::Taps,
        deliver: &mut dyn FnMut(&[u8]),
    ) -> usize;
    fn send(&mut self, next_hop: IpAddr, packet: &[u8], now: u64) -> NetDeviceResult<usize>;
    fn send_batch(
        &mut self,
        hop: IpAddr,
        packets: &[&[u8]],
        now: u64,
    ) -> NetDeviceResult<(usize, usize)> {
        self.send(
            hop,
            packets.first().ok_or(NetDeviceError::InvalidParam)?,
            now,
        )
        .map(|bytes| (1, bytes))
    }
    fn set_ipv4_addr(&mut self, _addr: Option<Ipv4Cidr>) {}
    fn arp_entries(&self, _now: u64) -> Vec<ArpEntry> {
        Vec::new()
    }
    fn drops(&mut self) -> (u64, u64) {
        (0, 0)
    }
    fn deadline(&self) -> Option<u64> {
        None
    }
}
pub(crate) struct LoopbackDevice;
impl Device for LoopbackDevice {
    fn name(&self) -> &str {
        "lo"
    }
    fn receive(
        &mut self,
        _: u64,
        _: &mut crate::namespace::Taps,
        _: &mut dyn FnMut(&[u8]),
    ) -> usize {
        0
    }
    fn send(&mut self, _: IpAddr, _: &[u8], _: u64) -> NetDeviceResult<usize> {
        Err(NetDeviceError::InvalidParam)
    }
}
