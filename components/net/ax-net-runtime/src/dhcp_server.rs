//! SoftAP lease ownership and runtime MAC adaptation.
use alloc::vec::Vec;
use core::net::Ipv4Addr;

use ax_net::dhcpv4;
pub(crate) use dhcpv4::{DHCP_CLIENT_PORT, DHCP_SERVER_PORT};
use edge_dhcp::MessageType;

use crate::{EthernetAddress, InterfaceId};

pub(crate) fn parse_dhcp_packet(bytes: &[u8]) -> Option<dhcpv4::ParsedDhcp<EthernetAddress>> {
    dhcpv4::parse_dhcp_packet(bytes, EthernetAddress)
}

pub(crate) fn build_dhcp_packet(
    mac: EthernetAddress,
    xid: u32,
    kind: MessageType,
    requested: Option<Ipv4Addr>,
    server: Option<Ipv4Addr>,
) -> Vec<u8> {
    dhcpv4::build_dhcp_packet(mac.0, xid, kind, requested, server)
}

pub(crate) struct DhcpServer {
    pub dev: usize,
    interface_id: InterfaceId,
    server_ip: Ipv4Addr,
    client_ip: Ipv4Addr,
    subnet_mask: Ipv4Addr,
    leased_to: Option<EthernetAddress>,
}
impl DhcpServer {
    pub fn new(
        dev: usize,
        interface_id: InterfaceId,
        server_ip: Ipv4Addr,
        client_ip: Ipv4Addr,
        subnet_mask: Ipv4Addr,
    ) -> Self {
        Self {
            dev,
            interface_id,
            server_ip,
            client_ip,
            subnet_mask,
            leased_to: None,
        }
    }
    pub fn process_packet(&mut self, id: InterfaceId, data: &[u8]) -> Option<Vec<u8>> {
        if id != self.interface_id {
            return None;
        }
        let request = parse_dhcp_packet(data)?;
        if request.udp.source_port != 68
            || request
                .server_identifier
                .is_some_and(|ip| ip != self.server_ip)
            || self
                .leased_to
                .is_some_and(|mac| mac != request.client_hardware_address)
        {
            return None;
        }
        let kind = match request.message_type {
            MessageType::Discover => MessageType::Offer,
            MessageType::Request => {
                self.leased_to = Some(request.client_hardware_address);
                MessageType::Ack
            }
            MessageType::Release => {
                self.leased_to = None;
                return None;
            }
            _ => return None,
        };
        Some(dhcpv4::reply(
            request.client_hardware_address.0,
            request.transaction_id,
            kind,
            self.server_ip,
            self.client_ip,
            self.subnet_mask,
        ))
    }
}
