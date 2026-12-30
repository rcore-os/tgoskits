//! IPv6 rtnetlink encoding and request validation. The namespace owns all state.

use core::net::{IpAddr, Ipv6Addr};

use ax_net_runtime::{IpCidr, NetError, RouteInfo};

use super::*;

const RT_SCOPE_LINK: u8 = 253;
const IFA_F_PERMANENT: u8 = 0x80;
const RTA_TABLE: u16 = 15;
const IP6_RT_PRIO_USER: u32 = 1024;

/// Check the entire attribute stream before mutating the namespace. A malformed
/// optional gateway must never turn an indirect route into a direct one.
fn attributes(mut bytes: &[u8], mut visit: impl FnMut(u16, &[u8]) -> StarryResult) -> StarryResult {
    while !bytes.is_empty() {
        let [a, b, c, d, ..] = bytes else {
            return Err(StarryError::InvalidInput);
        };
        let len = usize::from(u16::from_ne_bytes([*a, *b]));
        let ty = u16::from_ne_bytes([*c, *d]);
        let data = bytes.get(4..len).ok_or(StarryError::InvalidInput)?;
        visit(ty, data)?;
        bytes = bytes.get(len.next_multiple_of(4)..).unwrap_or_default();
    }
    Ok(())
}

fn value<const N: usize>(bytes: &[u8]) -> StarryResult<[u8; N]> {
    bytes.try_into().map_err(|_| StarryError::InvalidInput)
}

fn address(attrs: &[u8]) -> StarryResult<Ipv6Addr> {
    let mut local = None;
    let mut peer = None;
    attributes(attrs, |ty, data| {
        match ty {
            IFA_LOCAL => local = Some(Ipv6Addr::from(value::<16>(data)?)),
            IFA_ADDRESS => peer = Some(Ipv6Addr::from(value::<16>(data)?)),
            _ => return Err(StarryError::OperationNotSupported),
        }
        Ok(())
    })?;
    if local.is_some() && peer.is_some() && local != peer {
        return Err(StarryError::OperationNotSupported);
    }
    local.or(peer).ok_or(StarryError::InvalidInput)
}

pub(super) fn update_address(
    network: &NetNamespaceView,
    ty: u16,
    addr: IfAddrMsg,
    attrs: &[u8],
) -> StarryResult {
    let ip = address(attrs)?;
    if addr.prefix_len > 128 {
        return Err(StarryError::InvalidInput);
    }
    let id = InterfaceId::new(addr.index);
    let runtime = network.runtime();
    if ty == RTM_NEWADDR {
        runtime.add_ipv6_address(id, ip, addr.prefix_len)?;
    } else {
        runtime.del_ipv6_address(id, ip, addr.prefix_len)?;
    }
    Ok(())
}

pub(super) fn addresses(
    network: &NetNamespaceView,
    header: &NlMsgHdr,
    payload: &[u8],
    index: Option<u32>,
    pid: u32,
    out: &mut Vec<u8>,
) -> StarryResult {
    let single = payload.first() == Some(&AF_INET6) && !is_dump_request(header.flags);
    let target = if single {
        let (_, attrs) = parse_address(payload).ok_or(StarryError::InvalidInput)?;
        Some(address(attrs)?)
    } else {
        None
    };
    for (id, ip, prefix_len) in network.runtime().ipv6_addresses() {
        if index.is_some_and(|idx| idx != id.get()) || target.is_some_and(|t| t != ip) {
            continue;
        }
        let scope = if ip.is_loopback() {
            RT_SCOPE_HOST
        } else if ip.is_unicast_link_local() {
            RT_SCOPE_LINK
        } else {
            RT_SCOPE_UNIVERSE
        };
        let mut body = Vec::new();
        push_struct(
            &mut body,
            &IfAddrMsg {
                family: AF_INET6,
                prefix_len,
                flags: IFA_F_PERMANENT,
                scope,
                index: id.get(),
            },
        );
        push_attr(&mut body, IFA_ADDRESS, &ip.octets());
        push_nl_message(
            out,
            RTM_NEWADDR,
            if single { 0 } else { NLM_F_MULTI },
            header.seq,
            pid,
            &body,
        );
        if single {
            return Ok(());
        }
    }
    if single {
        return Err(Errno::EADDRNOTAVAIL.into());
    }
    Ok(())
}

pub(super) fn update_route(
    network: &NetNamespaceView,
    ty: u16,
    route: RtMsg,
    attrs: &[u8],
) -> StarryResult {
    if route.dst_len > 128 {
        return Err(StarryError::InvalidInput);
    }
    let mut dst = None;
    let mut gateway = None;
    let mut output = None;
    let mut metric = 0;
    attributes(attrs, |ty, data| {
        match ty {
            RTA_DST => {
                let n = usize::from(route.dst_len).div_ceil(8);
                let mut bytes = [0; 16];
                bytes[..n].copy_from_slice(data.get(..n).ok_or(StarryError::InvalidInput)?);
                dst = Some(Ipv6Addr::from(bytes));
            }
            RTA_OIF => output = Some(InterfaceId::new(u32::from_ne_bytes(value(data)?))),
            RTA_GATEWAY => gateway = Some(Ipv6Addr::from(value::<16>(data)?)),
            RTA_PRIORITY => metric = u32::from_ne_bytes(value(data)?),
            RTA_TABLE if u32::from_ne_bytes(value(data)?) == u32::from(RT_TABLE_MAIN) => {}
            _ => return Err(StarryError::OperationNotSupported),
        }
        Ok(())
    })?;
    let id = output.ok_or(StarryError::NoSuchDevice)?;
    let dst = match dst {
        Some(addr) => addr,
        None if route.dst_len == 0 => Ipv6Addr::UNSPECIFIED,
        None => return Err(StarryError::InvalidInput),
    };
    let runtime = network.runtime();
    if ty == RTM_NEWROUTE {
        if metric == 0 {
            metric = IP6_RT_PRIO_USER;
        }
        runtime.add_ipv6_route(id, dst, route.dst_len, gateway, metric)?;
    } else {
        runtime
            .del_ipv6_route(id, dst, route.dst_len, gateway, metric)
            .map_err(|err| match err {
                NetError::NotFound => StarryError::from(Errno::ESRCH),
                err => err.into(),
            })?;
    }
    Ok(())
}

pub(super) fn push_route(out: &mut Vec<u8>, seq: u32, pid: u32, route: &RouteInfo) {
    let IpCidr::Ipv6(dst, dst_len) = route.filter else {
        return;
    };
    let mut body = Vec::new();
    push_struct(
        &mut body,
        &RtMsg {
            family: AF_INET6,
            dst_len,
            src_len: 0,
            tos: 0,
            table: RT_TABLE_MAIN,
            protocol: RTPROT_BOOT,
            scope: RT_SCOPE_UNIVERSE,
            ty: RTN_UNICAST,
            flags: 0,
        },
    );
    if dst_len != 0 {
        push_attr(&mut body, RTA_DST, &dst.octets());
    }
    if let Some(IpAddr::V6(gateway)) = route.via {
        push_attr(&mut body, RTA_GATEWAY, &gateway.octets());
    }
    push_attr(&mut body, RTA_OIF, &route.interface_id.get().to_ne_bytes());
    push_attr(&mut body, RTA_PRIORITY, &route.metric.to_ne_bytes());
    push_nl_message(out, RTM_NEWROUTE, NLM_F_MULTI, seq, pid, &body);
}
