//! IPv6 rtnetlink encoding and request validation. The namespace owns all state.

use core::net::Ipv6Addr;

use ax_net_runtime::{Ipv6AddressState, NetError};

use super::*;

const IFA_FLAGS: u16 = 8;
const IFA_F_NODAD: u8 = 0x02;
const IFA_F_DADFAILED: u8 = 0x08;
const IFA_F_TENTATIVE: u8 = 0x40;
const IFA_F_PERMANENT: u8 = 0x80;
const RTA_TABLE: u16 = 15;
const IP6_RT_PRIO_USER: u32 = 1024;

fn address(attrs: &[u8], flags: u8) -> StarryResult<(Ipv6Addr, u32)> {
    let mut flags = u32::from(flags);
    let mut local = None;
    let mut peer = None;
    attributes(attrs, |ty, data| {
        match ty {
            IFA_FLAGS => flags = u32::from_ne_bytes(value(data)?),
            IFA_LOCAL => local = Some(Ipv6Addr::from(value::<16>(data)?)),
            IFA_ADDRESS => peer = Some(Ipv6Addr::from(value::<16>(data)?)),
            _ => return Err(StarryError::OperationNotSupported),
        }
        Ok(())
    })?;
    if local.is_some() && peer.is_some() && local != peer {
        return Err(StarryError::OperationNotSupported);
    }
    Ok((local.or(peer).ok_or(StarryError::InvalidInput)?, flags))
}

pub(super) fn update_address(
    network: &NetNamespaceView,
    ty: u16,
    addr: IfAddrMsg,
    attrs: &[u8],
) -> StarryResult {
    let (ip, flags) = address(attrs, addr.flags)?;
    if addr.prefix_len > 128 {
        return Err(StarryError::InvalidInput);
    }
    let id = InterfaceId::new(addr.index);
    let runtime = network.runtime();
    if ty == RTM_NEWADDR {
        runtime.configure_ipv6_address(
            id,
            ip,
            addr.prefix_len,
            flags & u32::from(IFA_F_NODAD) != 0,
        )?;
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
        Some(address(attrs, 0)?.0)
    } else {
        None
    };
    for (id, ip, prefix_len, state) in network.runtime().ipv6_assignments() {
        if index.is_some_and(|idx| idx != id.get()) || target.is_some_and(|t| t != ip) {
            continue;
        }
        let flags = IFA_F_PERMANENT
            | match state {
                Ipv6AddressState::Ready => 0,
                Ipv6AddressState::NoDad => IFA_F_NODAD,
                Ipv6AddressState::Tentative => IFA_F_TENTATIVE,
                Ipv6AddressState::Duplicate => IFA_F_TENTATIVE | IFA_F_DADFAILED,
            };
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
                flags,
                scope,
                index: id.get(),
            },
        );
        push_attr(&mut body, IFA_ADDRESS, &ip.octets());
        push_attr(&mut body, IFA_FLAGS, &u32::from(flags).to_ne_bytes());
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
