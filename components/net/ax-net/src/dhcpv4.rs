//! DHCPv4 wire codec for clients and servers.
use alloc::{vec, vec::Vec};
use core::net::Ipv4Addr;

use edge_dhcp::{DhcpOption as Opt, Ipv4Addrs, MessageType, Options, Packet, Settings};
use etherparse::{Ipv4Header, Ipv4HeaderSlice, UdpHeader, UdpSlice};

pub const DHCP_SERVER_PORT: u16 = 67;
pub const DHCP_CLIENT_PORT: u16 = 68;

pub struct ParsedDhcp<M> {
    pub src_addr: Ipv4Addr,
    pub udp: UdpHeader,
    pub message_type: MessageType,
    pub transaction_id: u32,
    pub client_hardware_address: M,
    pub your_ip: Ipv4Addr,
    pub server_identifier: Option<Ipv4Addr>,
    pub subnet_mask: Option<Ipv4Addr>,
    pub router: Option<Ipv4Addr>,
    pub dns_servers: Vec<Ipv4Addr>,
}

pub fn parse_dhcp_packet<M>(bytes: &[u8], mac: fn([u8; 6]) -> M) -> Option<ParsedDhcp<M>> {
    let ip = Ipv4HeaderSlice::from_slice(bytes).ok()?;
    if ip.protocol() != etherparse::IpNumber::UDP
        || ip.is_fragmenting_payload()
        || ip.header_checksum() != ip.to_header().calc_header_checksum()
    {
        return None;
    }
    let udp =
        UdpSlice::from_slice(bytes.get(ip.slice().len()..usize::from(ip.total_len()))?).ok()?;
    if !matches!(
        (udp.source_port(), udp.destination_port()),
        (67, 68) | (68, 67)
    ) {
        return None;
    }
    let header = udp.to_header();
    if header.checksum != 0
        && header
            .calc_checksum_ipv4(&ip.to_header(), udp.payload())
            .ok()?
            != header.checksum
    {
        return None;
    }
    let packet = Packet::decode(udp.payload()).ok()?;
    if packet.reply != (header.source_port == DHCP_SERVER_PORT) {
        return None;
    }
    let settings = Settings::new(&packet);
    Some(ParsedDhcp {
        src_addr: ip.source_addr(),
        udp: header,
        message_type: packet.options.iter().find_map(|o| {
            if let Opt::MessageType(t) = o {
                Some(t)
            } else {
                None
            }
        })?,
        transaction_id: packet.xid,
        client_hardware_address: mac(packet.chaddr[..6].try_into().ok()?),
        your_ip: settings.ip,
        server_identifier: settings.server_ip,
        subnet_mask: settings.subnet,
        router: settings.gateway,
        dns_servers: [settings.dns1, settings.dns2]
            .into_iter()
            .flatten()
            .collect(),
    })
}

fn encode(packet: &Packet<'_>, source: Ipv4Addr) -> Vec<u8> {
    let mut data = vec![0; 576];
    let size = packet
        .encode(&mut data[28..])
        .expect("bounded DHCP options")
        .len()
        .max(300);
    data.truncate(28 + size);
    let mut ip = Ipv4Header::new(
        (size + 8) as u16,
        64,
        etherparse::IpNumber::UDP,
        source.octets(),
        Ipv4Addr::BROADCAST.octets(),
    )
    .expect("bounded DHCP packet");
    let (src, dst) = if packet.reply { (67, 68) } else { (68, 67) };
    let udp =
        UdpHeader::with_ipv4_checksum(src, dst, &ip, &data[28..]).expect("bounded DHCP payload");
    ip.header_checksum = ip.calc_header_checksum();
    data[..20].copy_from_slice(&ip.to_bytes());
    data[20..28].copy_from_slice(&udp.to_bytes());
    data
}

pub fn build_dhcp_packet(
    mac: [u8; 6],
    xid: u32,
    kind: MessageType,
    requested: Option<Ipv4Addr>,
    server: Option<Ipv4Addr>,
) -> Vec<u8> {
    let mut opts = vec![
        Opt::MessageType(kind),
        Opt::ParameterRequestList(&[1, 3, 6, 51, 54]),
    ];
    if let Some(ip) = requested {
        opts.push(Opt::RequestedIpAddress(ip))
    }
    if let Some(ip) = server {
        opts.push(Opt::ServerIdentifier(ip))
    }
    let packet = Packet::new_request(mac, xid, 0, None, true, Options::new(&opts));
    encode(&packet, Ipv4Addr::UNSPECIFIED)
}

pub fn reply(
    mac: [u8; 6],
    xid: u32,
    kind: MessageType,
    server: Ipv4Addr,
    client: Ipv4Addr,
    mask: Ipv4Addr,
) -> Vec<u8> {
    let router = [server];
    let opts = [
        Opt::MessageType(kind),
        Opt::ServerIdentifier(server),
        Opt::SubnetMask(mask),
        Opt::Router(Ipv4Addrs::new(&router)),
        Opt::IpAddressLeaseTime(86400),
    ];
    let mut packet = Packet::new_request(mac, xid, 0, None, true, Options::new(&opts));
    packet.reply = true;
    packet.yiaddr = client;
    packet.siaddr = server;
    encode(&packet, server)
}
