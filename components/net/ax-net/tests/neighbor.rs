//! Exchange actual Ethernet control frames between independent link owners.
#![cfg(all(feature = "ethernet", any(feature = "ipv4", feature = "ipv6")))]
use std::net::IpAddr;

use ax_net::{
    ethernet::Frame,
    neighbor::{Cache, Resolution},
};

const A: [u8; 6] = [2, 0, 0, 0, 0, 1];
const B: [u8; 6] = [2, 0, 0, 0, 0, 2];

fn probe(cache: &mut Cache, ip: IpAddr, now: u64) -> Vec<u8> {
    let mut packet = Vec::new();
    assert_eq!(
        cache.resolve(ip, now, |frame| {
            packet.extend_from_slice(frame);
            Ok::<_, ()>(())
        }),
        Ok(Resolution::Pending)
    );
    assert!(!packet.is_empty());
    packet
}

fn cached(cache: &mut Cache, ip: IpAddr, now: u64) -> Resolution {
    cache
        .resolve::<()>(ip, now, |_| panic!("unexpected probe"))
        .unwrap()
}

#[cfg(feature = "ipv4")]
#[test]
fn arp_learns_only_matching_wire_addresses_and_expires_on_time() {
    use std::net::Ipv4Addr;

    use ax_net::addr::Ipv4Cidr;
    let a = Ipv4Cidr::new(Ipv4Addr::new(192, 0, 2, 1), 24);
    let b = Ipv4Cidr::new(Ipv4Addr::new(192, 0, 2, 2), 24);
    let target = IpAddr::V4(b.address());
    let mut left = Cache::new(A, Some(a), 1);
    let mut right = Cache::new(B, Some(b), 1);
    let request = probe(&mut left, target, 0);
    assert_eq!(request.len(), 60);
    let mut invalid = request.clone();
    invalid[22] ^= 2;
    assert!(right.ingress(&Frame::parse(&invalid).unwrap(), 1).is_none());
    assert_eq!(right.entries(1).count(), 0);
    let tags: &[u8] = if cfg!(feature = "vlan") {
        &[0x88, 0xa8, 0xb0, 3, 0x81, 0, 0x60, 2]
    } else {
        &[]
    };
    let tagged = [&request[..12], tags, &request[12..]].concat();
    let response = right.ingress(&Frame::parse(&tagged).unwrap(), 2).unwrap();
    assert_eq!(&response[12..12 + tags.len()], tags);
    assert!(left.ingress(&Frame::parse(&response).unwrap(), 3).is_none());
    let Resolution::Ready(link) = cached(&mut left, target, 60_002) else {
        panic!("missing reply")
    };
    assert_eq!(link.mac, B);
    assert_eq!(link.tags(), tags);
    assert_eq!(left.entries(60_003).count(), 0);
    let _ = probe(&mut left, target, 60_003);
    assert_eq!(cached(&mut left, target, 61_002), Resolution::Pending);
    assert_eq!(left.resolve(target, 61_003, |_| Err("busy")), Err("busy"));
    let _ = probe(&mut left, target, 61_004);
    let _ = probe(&mut left, target, 62_004);
    assert_eq!(cached(&mut left, target, 63_004), Resolution::Unreachable);
    assert!(right.set_ipv4(None));
    assert_eq!(right.entries(4).count(), 0);
}

#[cfg(feature = "ipv6")]
#[test]
fn neighbor_advertisement_completes_only_a_matching_live_solicitation() {
    let mut left = Cache::new(A, None, 2);
    let mut right = Cache::new(B, None, 2);
    for cache in [&mut left, &mut right] {
        let dad = cache.poll_ipv6(0).unwrap();
        assert_eq!(Frame::parse(&dad).unwrap().payload[40], 135);
        let _ = cache.poll_ipv6(1000);
        assert!(cache.slaac().link_local_ready());
    }
    let target = IpAddr::V6(right.slaac().link_local());
    let request = probe(&mut left, target, 1001);
    let response = right
        .ingress(&Frame::parse(&request).unwrap(), 1002)
        .unwrap();
    let mut corrupt = response.clone();
    corrupt[14 + 42] ^= 1;
    assert!(
        left.ingress(&Frame::parse(&corrupt).unwrap(), 1003)
            .is_none()
    );
    assert_eq!(cached(&mut left, target, 1003), Resolution::Pending);
    let response = Frame::parse(&response).unwrap();
    assert_eq!(response.payload[40], 136);
    let mut idle = Cache::new(A, None, 2);
    let _ = idle.poll_ipv6(0);
    let _ = idle.poll_ipv6(1000);
    assert!(idle.ingress(&response, 1004).is_none());
    assert_eq!(idle.entries(1004).count(), 0);
    assert!(left.ingress(&response, 1004).is_none());
    let Resolution::Ready(link) = cached(&mut left, target, 1004) else {
        panic!("missing advertisement")
    };
    assert_eq!(link.mac, B);
    assert!(left.set_mac([2, 0, 0, 0, 0, 3]));
    assert_eq!(left.entries(1004).count(), 0);
    assert!(!left.slaac().link_local_ready());
}
