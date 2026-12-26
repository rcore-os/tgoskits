//! Ingress packet metadata carried through smoltcp.
//!
//! smoltcp exposes only a small packet metadata id. ax-net uses that id to
//! carry receive-side TTL and traffic class from the router RX token without
//! keeping a packet-id table. Full interface/address metadata is handed off
//! synchronously into the UDP adapter's owned datagram queue.

use core::net::Ipv4Addr;

use smoltcp::{
    phy::PacketMeta,
    wire::{IpVersion, Ipv4Packet, Ipv6Packet},
};

use crate::InterfaceId;

/// IPv4 local-address classification captured by the protocol owner.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Ipv4IngressPacketInfo {
    pub local_address: Ipv4Addr,
    pub destination: Ipv4Addr,
}

/// Context of exactly one packet consumed by `poll_ingress_single`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct IngressPacketMetadata {
    pub interface: InterfaceId,
    pub ipv4: Option<Ipv4IngressPacketInfo>,
}

const RX_QOS_META_MARK: u32 = 0xa7 << 24;
const RX_QOS_META_MARK_MASK: u32 = 0xff << 24;
const RX_QOS_META_VERSION_SHIFT: u32 = 8;
const RX_META_HOP_LIMIT_SHIFT: u32 = 16;

/// Received IP traffic-class metadata that can be reported through recvmsg cmsg.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceivedTrafficClass {
    /// IPv4 TOS byte.
    Ipv4(u8),
    /// IPv6 traffic-class byte.
    Ipv6(u8),
}

/// Builds smoltcp packet metadata for one received IP packet.
pub(crate) fn packet_meta_for_rx_packet(packet: &[u8]) -> PacketMeta {
    let mut meta = PacketMeta::default();
    if let Some((traffic_class, hop_limit)) = ip_metadata_from_packet(packet) {
        meta.id =
            encode_traffic_class(traffic_class) | (u32::from(hop_limit) << RX_META_HOP_LIMIT_SHIFT);
    }
    meta
}

/// Decodes receive-side traffic-class metadata from smoltcp packet metadata.
pub(crate) fn received_traffic_class(meta: PacketMeta) -> Option<ReceivedTrafficClass> {
    if meta.id & RX_QOS_META_MARK_MASK != RX_QOS_META_MARK {
        return None;
    }

    let value = (meta.id & 0xff) as u8;
    match (meta.id >> RX_QOS_META_VERSION_SHIFT) & 0xff {
        4 => Some(ReceivedTrafficClass::Ipv4(value)),
        6 => Some(ReceivedTrafficClass::Ipv6(value)),
        _ => None,
    }
}

/// Decodes the received IPv4 TTL, independent of the sending socket's defaults.
pub(crate) fn received_ipv4_ttl(meta: PacketMeta) -> Option<u8> {
    match received_traffic_class(meta) {
        Some(ReceivedTrafficClass::Ipv4(_)) => Some((meta.id >> RX_META_HOP_LIMIT_SHIFT) as u8),
        _ => None,
    }
}

fn ip_metadata_from_packet(packet: &[u8]) -> Option<(ReceivedTrafficClass, u8)> {
    match IpVersion::of_packet(packet).ok()? {
        IpVersion::Ipv4 => {
            let packet = Ipv4Packet::new_checked(packet).ok()?;
            Some((
                ReceivedTrafficClass::Ipv4((packet.dscp() << 2) | packet.ecn()),
                packet.hop_limit(),
            ))
        }
        IpVersion::Ipv6 => {
            let packet = Ipv6Packet::new_checked(packet).ok()?;
            Some((
                ReceivedTrafficClass::Ipv6(packet.traffic_class()),
                packet.hop_limit(),
            ))
        }
    }
}

fn encode_traffic_class(traffic_class: ReceivedTrafficClass) -> u32 {
    let (version, value) = match traffic_class {
        ReceivedTrafficClass::Ipv4(value) => (4, value),
        ReceivedTrafficClass::Ipv6(value) => (6, value),
    };
    RX_QOS_META_MARK | (version << RX_QOS_META_VERSION_SHIFT) | u32::from(value)
}

#[cfg(test)]
mod tests {
    use smoltcp::wire::{IpProtocol, Ipv4Address, Ipv4Repr, Ipv6Address, Ipv6Repr};

    use super::*;

    #[test]
    fn ipv4_receive_metadata_round_trips_through_packet_meta() {
        let repr = Ipv4Repr {
            src_addr: Ipv4Address::new(127, 0, 0, 1),
            dst_addr: Ipv4Address::new(127, 0, 0, 1),
            next_header: IpProtocol::Udp,
            payload_len: 0,
            hop_limit: 64,
        };
        let mut packet = [0; 20];
        {
            let mut packet = Ipv4Packet::new_unchecked(&mut packet[..]);
            repr.emit(&mut packet, &Default::default());
            packet.set_dscp(0x0b);
            packet.set_ecn(0x02);
        }

        assert_eq!(
            received_traffic_class(packet_meta_for_rx_packet(&packet)),
            Some(ReceivedTrafficClass::Ipv4(0x2e))
        );
        assert_eq!(
            received_ipv4_ttl(packet_meta_for_rx_packet(&packet)),
            Some(64)
        );
    }

    #[test]
    fn ipv6_traffic_class_round_trips_through_packet_meta() {
        let repr = Ipv6Repr {
            src_addr: Ipv6Address::LOCALHOST,
            dst_addr: Ipv6Address::LOCALHOST,
            next_header: IpProtocol::Udp,
            payload_len: 0,
            hop_limit: 64,
        };
        let mut packet = [0; 40];
        {
            let mut packet = Ipv6Packet::new_unchecked(&mut packet[..]);
            repr.emit(&mut packet);
            packet.set_traffic_class(0x2e);
        }

        assert_eq!(
            received_traffic_class(packet_meta_for_rx_packet(&packet)),
            Some(ReceivedTrafficClass::Ipv6(0x2e))
        );
        assert_eq!(received_ipv4_ttl(packet_meta_for_rx_packet(&packet)), None);
    }

    #[test]
    fn unrelated_or_malformed_metadata_is_ignored() {
        assert_eq!(received_traffic_class(PacketMeta::default()), None);
        assert_eq!(received_ipv4_ttl(PacketMeta::default()), None);

        let mut unknown_version = PacketMeta::default();
        unknown_version.id = RX_QOS_META_MARK | (9 << RX_QOS_META_VERSION_SHIFT);
        assert_eq!(received_traffic_class(unknown_version), None);
        assert_eq!(packet_meta_for_rx_packet(&[0xff, 0]).id, 0);
    }
}
