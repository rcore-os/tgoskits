//! Wire format validation for private guest links.

use alloc::{vec, vec::Vec};

use smoltcp::{
    phy::ChecksumCapabilities,
    wire::{
        ArpOperation, ArpPacket, ArpRepr, EthernetAddress, EthernetFrame, EthernetProtocol,
        Icmpv6Packet, Icmpv6Repr, IpAddress, IpProtocol, Ipv4Packet, Ipv6Packet, Ipv6Repr,
        NdiscNeighborFlags, NdiscRepr, TcpPacket, TcpSeqNumber, UdpPacket,
    },
};

use super::ManagedError;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct FlowKey {
    pub source: IpAddress,
    pub destination: IpAddress,
    pub protocol: IpProtocol,
    pub source_port: u16,
    pub destination_port: u16,
}

impl FlowKey {
    pub fn reverse(self) -> Self {
        Self {
            source: self.destination,
            destination: self.source,
            source_port: self.destination_port,
            destination_port: self.source_port,
            ..self
        }
    }
}

pub(super) struct Transport<'a> {
    pub key: FlowKey,
    pub bytes: &'a [u8],
    pub syn: Option<TcpSeqNumber>,
    pub syn_ack: Option<TcpSeqNumber>,
}

pub(super) fn transport(bytes: &[u8]) -> Result<Transport<'_>, ManagedError> {
    let (source, destination, protocol, payload, length) =
        match bytes.first().map(|version| version >> 4) {
            Some(4) => {
                let ip = Ipv4Packet::new_checked(bytes).map_err(|_| ManagedError::InvalidFrame)?;
                // Rules are evaluated on complete transport headers. Options and
                // fragments are outside this link's forwarding contract.
                if ip.header_len() != 20
                    || ip.more_frags()
                    || ip.frag_offset() != 0
                    || !ip.verify_checksum()
                {
                    return Err(ManagedError::InvalidFrame);
                }
                (
                    ip.src_addr().into(),
                    ip.dst_addr().into(),
                    ip.next_header(),
                    ip.payload(),
                    usize::from(ip.total_len()),
                )
            }
            Some(6) => {
                let ip = Ipv6Packet::new_checked(bytes).map_err(|_| ManagedError::InvalidFrame)?;
                (
                    ip.src_addr().into(),
                    ip.dst_addr().into(),
                    ip.next_header(),
                    ip.payload(),
                    40 + usize::from(ip.payload_len()),
                )
            }
            _ => return Err(ManagedError::InvalidFrame),
        };
    let (source_port, destination_port, syn, syn_ack) = match protocol {
        IpProtocol::Tcp => {
            let tcp = TcpPacket::new_checked(payload).map_err(|_| ManagedError::InvalidFrame)?;
            if !tcp.verify_checksum(&source, &destination) {
                return Err(ManagedError::InvalidFrame);
            }
            (
                tcp.src_port(),
                tcp.dst_port(),
                (tcp.syn() && !tcp.ack()).then(|| tcp.seq_number()),
                (tcp.syn() && tcp.ack()).then(|| tcp.ack_number()),
            )
        }
        IpProtocol::Udp => {
            let udp = UdpPacket::new_checked(payload).map_err(|_| ManagedError::InvalidFrame)?;
            if usize::from(udp.len()) != payload.len()
                || (udp.checksum() == 0 && matches!(source, IpAddress::Ipv6(_)))
                || !udp.verify_checksum(&source, &destination)
            {
                return Err(ManagedError::InvalidFrame);
            }
            (udp.src_port(), udp.dst_port(), None, None)
        }
        _ => return Err(ManagedError::Denied),
    };
    if source_port == 0 || destination_port == 0 {
        return Err(ManagedError::InvalidFrame);
    }
    Ok(Transport {
        key: FlowKey {
            source,
            destination,
            protocol,
            source_port,
            destination_port,
        },
        bytes: &bytes[..length],
        syn,
        syn_ack,
    })
}

pub(super) fn routed_packet(bytes: &[u8]) -> Result<Vec<u8>, ManagedError> {
    let mut bytes = bytes.to_vec();
    if bytes[0] >> 4 == 4 {
        let mut ip = Ipv4Packet::new_unchecked(&mut bytes);
        let ttl = ip.hop_limit();
        if ttl <= 1 {
            return Err(ManagedError::Denied);
        }
        ip.set_hop_limit(ttl - 1);
        ip.fill_checksum();
    } else {
        let mut ip = Ipv6Packet::new_unchecked(&mut bytes);
        let hop_limit = ip.hop_limit();
        if hop_limit <= 1 {
            return Err(ManagedError::Denied);
        }
        ip.set_hop_limit(hop_limit - 1);
    }
    Ok(bytes)
}

pub(super) fn ethernet(
    source: EthernetAddress,
    destination: EthernetAddress,
    protocol: EthernetProtocol,
    payload: &[u8],
) -> Vec<u8> {
    let mut bytes = vec![0; EthernetFrame::<&[u8]>::header_len() + payload.len()];
    let mut frame = EthernetFrame::new_unchecked(&mut bytes);
    frame.set_src_addr(source);
    frame.set_dst_addr(destination);
    frame.set_ethertype(protocol);
    frame.payload_mut().copy_from_slice(payload);
    bytes
}

pub(super) fn arp_reply(
    payload: &[u8],
    guest_mac: EthernetAddress,
    gateway_mac: EthernetAddress,
    guest: core::net::Ipv4Addr,
    gateway: core::net::Ipv4Addr,
) -> Result<Vec<u8>, ManagedError> {
    let packet = ArpPacket::new_checked(payload).map_err(|_| ManagedError::InvalidFrame)?;
    match ArpRepr::parse(&packet).map_err(|_| ManagedError::InvalidFrame)? {
        ArpRepr::EthernetIpv4 {
            operation: ArpOperation::Request,
            source_hardware_addr,
            source_protocol_addr,
            target_hardware_addr,
            target_protocol_addr,
        } if source_hardware_addr == guest_mac
            && source_protocol_addr == guest
            && target_protocol_addr == gateway
            && (target_hardware_addr.0 == [0; 6] || target_hardware_addr == gateway_mac) => {}
        _ => return Err(ManagedError::Denied),
    }
    let reply = ArpRepr::EthernetIpv4 {
        operation: ArpOperation::Reply,
        source_hardware_addr: gateway_mac,
        source_protocol_addr: gateway,
        target_hardware_addr: guest_mac,
        target_protocol_addr: guest,
    };
    let mut payload = vec![0; reply.buffer_len()];
    reply.emit(&mut ArpPacket::new_unchecked(&mut payload));
    Ok(ethernet(
        gateway_mac,
        guest_mac,
        EthernetProtocol::Arp,
        &payload,
    ))
}

pub(super) fn neighbor_reply(
    ip: &Ipv6Packet<&[u8]>,
    guest_mac: EthernetAddress,
    gateway_mac: EthernetAddress,
    guest: core::net::Ipv6Addr,
    gateway: core::net::Ipv6Addr,
) -> Result<Vec<u8>, ManagedError> {
    let packet = Icmpv6Packet::new_checked(ip.payload()).map_err(|_| ManagedError::InvalidFrame)?;
    let address = gateway.octets();
    let solicited_node = core::net::Ipv6Addr::new(
        0xff02,
        0,
        0,
        0,
        0,
        1,
        0xff00 | u16::from(address[13]),
        u16::from_be_bytes([address[14], address[15]]),
    );
    if ip.hop_limit() != 255
        || ip.src_addr() != guest
        || (ip.dst_addr() != gateway && ip.dst_addr() != solicited_node)
        || packet.msg_code() != 0
    {
        return Err(ManagedError::Denied);
    }
    let checksums = ChecksumCapabilities::default();
    match Icmpv6Repr::parse(&guest, &ip.dst_addr(), &packet, &checksums)
        .map_err(|_| ManagedError::InvalidFrame)?
    {
        Icmpv6Repr::Ndisc(NdiscRepr::NeighborSolicit {
            target_addr,
            lladdr,
        }) if target_addr == gateway && lladdr.is_none_or(|addr| addr == guest_mac.into()) => {}
        _ => return Err(ManagedError::Denied),
    }
    let reply = Icmpv6Repr::Ndisc(NdiscRepr::NeighborAdvert {
        flags: NdiscNeighborFlags::ROUTER
            | NdiscNeighborFlags::SOLICITED
            | NdiscNeighborFlags::OVERRIDE,
        target_addr: gateway,
        lladdr: Some(gateway_mac.into()),
    });
    let repr = Ipv6Repr {
        src_addr: gateway,
        dst_addr: guest,
        next_header: IpProtocol::Icmpv6,
        payload_len: reply.buffer_len(),
        hop_limit: 255,
    };
    let mut bytes = vec![0; repr.buffer_len() + repr.payload_len];
    let mut ip = Ipv6Packet::new_unchecked(&mut bytes);
    repr.emit(&mut ip);
    reply.emit(
        &gateway,
        &guest,
        &mut Icmpv6Packet::new_unchecked(ip.payload_mut()),
        &checksums,
    );
    Ok(ethernet(
        gateway_mac,
        guest_mac,
        EthernetProtocol::Ipv6,
        &bytes,
    ))
}
