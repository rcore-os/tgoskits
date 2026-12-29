//! Routing is independent of host networking and the protocol clock.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use ax_net::{
    addr::{IpCidr, Ipv4Cidr},
    route::{InterfaceId, RouteTable, Rule},
};

#[test]
fn routing_respects_prefix_metric_binding_and_fixed_storage() {
    let mut table = RouteTable::with_limit(5).unwrap();
    let first = InterfaceId::new(7);
    let second = InterfaceId::new(11);
    let a = Ipv4Addr::new(192, 0, 2, 42);
    let b = Ipv4Addr::new(198, 51, 100, 17);
    let gw_a = Ipv4Addr::new(192, 0, 2, 1);
    let gw_b = Ipv4Addr::new(198, 51, 100, 1);
    let remote = IpAddr::from([203, 0, 113, 7]);
    let local = IpAddr::from([192, 0, 2, 2]);
    let update = |metric| Rule::ipv4(0, first, metric, Some(Ipv4Cidr::new(a, 24)), Some(gw_a));
    assert!(table.replace_ipv4_rules_for_interface(first, update(80)));
    assert!(table.replace_ipv4_rules_for_interface(
        second,
        Rule::ipv4(1, second, 20, Some(Ipv4Cidr::new(b, 24)), Some(gw_b))
    ));
    let best = table.select_route_if(&remote, |_| true).unwrap();
    assert_eq!(
        (best.dev, best.source, best.next_hop),
        (1, b.into(), gw_b.into())
    );
    let direct = table.select_route_if(&local, |_| true).unwrap();
    assert_eq!((direct.interface_id, direct.next_hop), (first, local));
    let bound = table.select_route_for_source(&remote, &a.into()).unwrap();
    assert_eq!(bound.next_hop, IpAddr::V4(gw_a));
    assert_eq!(
        Some(bound),
        table.select_route_if(&remote, |id| id != second)
    );
    assert!(table.replace_ipv4_rules_for_interface(first, update(20)));
    assert_eq!(table.default_routes()[0].interface_id, second);

    let mut too_many = update(1);
    too_many.extend(update(2));
    assert!(!table.replace_ipv4_rules_for_interface(first, too_many));
    assert_eq!(table.select_route_if(&remote, |_| true), Some(best));
    assert!(!table.add_rule(Rule::new(
        IpCidr::Ipv6(Ipv6Addr::UNSPECIFIED, 0),
        None,
        0,
        first,
        a.into(),
        0
    )));
    let lo = Ipv4Cidr::new(Ipv4Addr::LOCALHOST, 8);
    assert!(table.add_rule(Rule::new(
        lo.into(),
        None,
        2,
        InterfaceId::LOOPBACK,
        lo.address().into(),
        0
    )));
    let alias = IpAddr::from([127, 0, 0, 3]);
    assert_eq!(
        table
            .select_route_for_source(&lo.address().into(), &alias)
            .unwrap()
            .source,
        alias
    );
    assert!(table.select_route_for_source(&remote, &alias).is_none());
    table.remove_device(1);
    assert_eq!(table.default_routes().len(), 1);
    assert_eq!(
        table
            .select_route_if(&remote, |_| true)
            .unwrap()
            .interface_id,
        first
    );
}

#[test]
fn ipv6_router_withdrawal_preserves_static_and_scoped_addresses() {
    let mut table = RouteTable::with_limit(5).unwrap();
    let id = InterfaceId::new(4);
    let local = "fe80::5".parse().unwrap();
    let global = "2001:db8:1::7".parse().unwrap();
    let gateway = "fe80::1".parse().unwrap();
    let remote = "2001:db8:2::1".parse().unwrap();
    let manual = Ipv6Addr::LOCALHOST;
    assert!(table.add_rule(Rule::new(
        IpCidr::Ipv6(manual, 128),
        None,
        0,
        id,
        manual.into(),
        0
    )));
    assert!(table.replace_autoconf(0, id, 80, Some(local), &[global], Some(gateway)));
    let via = table.select_route_if(&remote, |_| true).unwrap();
    assert_eq!((via.next_hop, via.source), (gateway.into(), global.into()));
    assert!(table.owns_ipv6_on(id, local));
    assert!(!table.owns_ipv6_on(InterfaceId::new(5), local));
    assert!(!table.replace_autoconf(0, id, 80, Some(local), &[global, manual], Some(gateway)));
    assert_eq!(table.select_route_if(&remote, |_| true), Some(via));
    assert!(table.replace_autoconf(0, id, 80, None, &[], None));
    assert!(table.select_route_if(&remote, |_| true).is_none());
    assert!(!table.owns_ipv6_on(id, global));
    assert!(table.owns_ipv6_on(id, manual));
}
