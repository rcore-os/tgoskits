use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{net::Ipv4Addr, time::Duration};

use ax_io::prelude::*;
use ax_net_runtime::{
    CMsgData, InterfaceId, IpCmsg, Ipv4SendPacketInfo, RecvFlags, RecvOptions, SendCredentials,
    SendFlags, SendOptions, SocketAddrEx, SocketCmsg, options::UnixCredentials,
};
use ax_time::monotonic_time;
use linux_raw_sys::{
    general::{timespec, timeval},
    net::{
        IP_PKTINFO, IP_TOS, IP_TTL, IPPROTO_IPV6, IPV6_HOPLIMIT, IPV6_PKTINFO, IPV6_TCLASS,
        MSG_CMSG_CLOEXEC, MSG_CTRUNC, MSG_DONTWAIT, MSG_ERRQUEUE, MSG_OOB, MSG_PEEK, MSG_TRUNC,
        SCM_CREDENTIALS, SCM_TIMESTAMP, SOL_SOCKET, cmsghdr, mmsghdr, msghdr, sockaddr, socklen_t,
        ucred,
    },
};

use super::{
    addr::{SocketAddrExt, socket_addr_ex_for_user_name},
    cmsg::parse_unix_credentials,
};
use crate::{
    StarryError, StarryResult,
    file::{FileLike, PacketSocket, Socket, get_file_like, netlink::NetlinkSocket},
    mm::{
        IoVec, IoVectorBuf, UserConstPtr, UserPtr, VmBytes, VmBytesMut, VmMutPtr, VmPtr, vm_load,
    },
    syscall::net::{CMsg, CMsgBuilder, cmsg_space},
    task::UserTaskRef,
    time::TimeValueLike,
};

// Linux ABI for sendmmsg/recvmmsg limits vlen to UIO_MAXIOV (1024).
const MMSG_MAX_VLEN: u32 = 1024;
// recvmmsg-only flag (uapi/linux/socket.h): after the first datagram is
// received, the remaining recvs behave as if MSG_DONTWAIT were set.
const MSG_WAITFORONE: u32 = 0x10000;
const PROTO_IP: u32 = linux_raw_sys::net::IPPROTO_IP as u32;

fn decode_msg_namelen(value: i32) -> StarryResult<socklen_t> {
    value.try_into().map_err(|_| StarryError::InvalidInput)
}

fn parse_recvmmsg_timeout(
    current: &UserTaskRef,
    timeout: *const timespec,
) -> StarryResult<Option<Duration>> {
    if timeout.is_null() {
        return Ok(None);
    }
    // SAFETY: Linux `timespec` is made only of integer fields.
    let ts = unsafe { timeout.vm_read_any(current)? };
    let tv = ts.try_into_time_value()?;
    Ok(Some(Duration::new(tv.as_secs(), tv.subsec_nanos())))
}

#[derive(Default)]
struct SendControl {
    messages: Vec<CMsgData>,
    credentials: Option<UnixCredentials>,
    ipv4_packet_info: Option<Ipv4SendPacketInfo>,
    ipv6_packet_info: Option<ax_net_runtime::options::Ipv6PacketInfo>,
    ipv6_hop_limit: Option<u8>,
}

impl SendControl {
    fn has_ipv6_control(&self) -> bool {
        self.ipv6_packet_info.is_some() || self.ipv6_hop_limit.is_some()
    }
}

// Linux in_pktinfo has a native 32-bit interface index followed by two
// network-order IPv4 addresses on every supported syscall ABI.
const IPV4_PACKET_INFO_LEN: usize = size_of::<linux_raw_sys::net::in_pktinfo>();
const _: () = assert!(IPV4_PACKET_INFO_LEN == 12);

fn parse_ipv4_packet_info(body: &[u8]) -> StarryResult<Ipv4SendPacketInfo> {
    if body.len() != IPV4_PACKET_INFO_LEN {
        return Err(StarryError::InvalidInput);
    }
    let index = u32::from_ne_bytes([body[0], body[1], body[2], body[3]]);
    let source = Ipv4Addr::new(body[4], body[5], body[6], body[7]);
    // Preserve all ifindex bits. The route owner validates the requested
    // source before looking up the interface, matching Linux error ordering.
    Ok(Ipv4SendPacketInfo {
        interface: (index != 0).then(|| InterfaceId::new(index)),
        source: (!source.is_unspecified()).then_some(source),
    })
}

fn parse_send_cmsgs(
    current: &UserTaskRef,
    control_ptr: usize,
    control_len: usize,
) -> StarryResult<SendControl> {
    let mut control = SendControl::default();
    if control_ptr == 0 || control_len == 0 {
        return Ok(control);
    }

    let mut ptr = control_ptr;
    let ptr_end = ptr
        .checked_add(control_len)
        .ok_or(StarryError::InvalidInput)?;

    while let Some(next) = ptr.checked_add(size_of::<cmsghdr>()) {
        if next > ptr_end {
            break;
        }

        // SAFETY: Linux `cmsghdr` is made only of integer fields.
        let hdr = unsafe { (ptr as *const cmsghdr).vm_read_any(current)? };
        if hdr.cmsg_len < size_of::<cmsghdr>() || ptr_end - ptr < hdr.cmsg_len {
            return Err(StarryError::InvalidInput);
        }

        let Some(next_ptr) = cmsg_space(hdr.cmsg_len - size_of::<cmsghdr>())
            .and_then(|space| ptr.checked_add(space))
        else {
            return Err(StarryError::InvalidInput);
        };

        let body = vm_load(
            current,
            (ptr + size_of::<cmsghdr>()) as *const u8,
            hdr.cmsg_len - size_of::<cmsghdr>(),
        )?;
        if hdr.cmsg_level as u32 == SOL_SOCKET && hdr.cmsg_type as u32 == SCM_CREDENTIALS {
            control.credentials = Some(parse_unix_credentials(current, &body)?);
        } else if hdr.cmsg_level as u32 == PROTO_IP && hdr.cmsg_type as u32 == IP_PKTINFO {
            control.ipv4_packet_info = Some(parse_ipv4_packet_info(&body)?);
        } else if hdr.cmsg_level as u32 == IPPROTO_IPV6 as u32 {
            match hdr.cmsg_type as u32 {
                IPV6_PKTINFO => {
                    control.ipv6_packet_info = Some(super::cmsg::ipv6_packet_info(&body)?)
                }
                IPV6_HOPLIMIT => {
                    let value = i32::from_ne_bytes(
                        body.as_slice()
                            .try_into()
                            .map_err(|_| StarryError::InvalidInput)?,
                    );
                    control.ipv6_hop_limit = match value {
                        -1 => None,
                        0..=255 => Some(value as u8),
                        _ => return Err(StarryError::InvalidInput),
                    };
                }
                _ => return Err(StarryError::InvalidInput),
            }
        } else if let Some(message) = CMsg::parse(&hdr, &body)? {
            control.messages.push(Box::new(message) as CMsgData);
        }
        ptr = next_ptr;
    }

    Ok(control)
}

fn send_impl(
    current: &UserTaskRef,
    fd: i32,
    mut src: impl Read + IoBuf,
    flags: u32,
    addr: *const sockaddr,
    addrlen: socklen_t,
    control: SendControl,
) -> StarryResult<isize> {
    if let Ok(packet) = PacketSocket::from_fd(fd) {
        if control.credentials.is_some()
            || control.ipv4_packet_info.is_some()
            || control.has_ipv6_control()
        {
            return Err(StarryError::InvalidInput);
        }
        let destination = if addr.is_null() {
            None
        } else {
            Some(crate::file::SockAddrLl::read_from_user(
                current, addr, addrlen,
            )?)
        };
        return Ok(packet.send_packet(&mut src, destination)? as isize);
    }

    if let Ok(socket) = Socket::from_fd(fd) {
        return send_socket(current, &socket, src, flags, addr, addrlen, control);
    }

    if let Ok(netlink) = NetlinkSocket::from_fd(fd) {
        if control.credentials.is_some()
            || control.ipv4_packet_info.is_some()
            || control.has_ipv6_control()
        {
            return Err(StarryError::InvalidInput);
        }
        let sent = if addr.is_null() {
            netlink.write(&mut src)?
        } else {
            let destination =
                super::addr::read_netlink_addr(current, UserConstPtr::from(addr), addrlen)?;
            netlink.send_to(&mut src, destination, flags & MSG_DONTWAIT != 0)?
        };
        return Ok(sent as isize);
    }

    get_file_like(fd)?;
    Err(StarryError::NotASocket)
}

pub fn sys_sendto(
    current: &UserTaskRef,
    fd: i32,
    buf: *const u8,
    len: usize,
    flags: u32,
    addr: UserConstPtr<sockaddr>,
    addrlen: socklen_t,
) -> StarryResult<isize> {
    let addr = addr.as_ptr();
    send_impl(
        current,
        fd,
        VmBytes::new(current, buf, len),
        flags,
        addr,
        addrlen,
        SendControl::default(),
    )
}

pub fn sys_sendmsg(
    current: &UserTaskRef,
    fd: i32,
    msg: UserConstPtr<msghdr>,
    flags: u32,
) -> StarryResult<isize> {
    let msg = msg.as_ptr();
    // SAFETY: Linux `msghdr` contains only integers and raw pointers.
    let msg = unsafe { msg.vm_read_any(current)? };
    let cmsg = parse_send_cmsgs(current, msg.msg_control as usize, msg.msg_controllen)?;
    send_impl(
        current,
        fd,
        IoVectorBuf::new(current, msg.msg_iov as *const IoVec, msg.msg_iovlen)?.into_io(),
        flags,
        msg.msg_name.cast(),
        decode_msg_namelen(msg.msg_namelen)?,
        cmsg,
    )
}

// Data-truncation and control-truncation are reported through separate out
// flags because they feed different sinks (one into RecvOptions, one set
// directly), so they stay as distinct parameters rather than a bundled struct.
#[derive(Clone, Copy)]
struct RecvName {
    addr: *mut sockaddr,
    capacity: RecvNameCapacity,
}

#[derive(Clone, Copy)]
enum RecvNameCapacity {
    Header(socklen_t),
    User(*const socklen_t),
}

impl RecvNameCapacity {
    fn read(self, current: &UserTaskRef) -> StarryResult<socklen_t> {
        match self {
            Self::Header(capacity) => Ok(capacity),
            Self::User(pointer) => Ok(pointer.vm_read(current)?),
        }
    }
}

struct RecvOutcome {
    output_flags: u32,
    received: isize,
    name_len: Option<socklen_t>,
}

impl RecvOutcome {
    fn message_flags(&self, truncated: bool, control_truncated: bool) -> u32 {
        let mut flags = self.output_flags;
        if truncated {
            flags |= MSG_TRUNC;
        }
        if control_truncated {
            flags |= MSG_CTRUNC;
        }
        flags
    }
}

/// A receive target resolved once per entry point.
///
/// Linux looks the descriptor up before any userspace copy (`EBADF`/
/// `ENOTSOCK` precede `EFAULT`/`EINVAL`), and `do_recvmmsg` resolves it
/// once for the whole batch rather than once per message
/// (net/socket.c:2992).
enum RecvTarget {
    Packet(Arc<PacketSocket>),
    Netlink(Arc<NetlinkSocket>),
    Stream(Arc<Socket>),
}

fn resolve_recv_target(fd: i32) -> StarryResult<RecvTarget> {
    // Linux do_recvmmsg looks the descriptor up once for the whole batch
    // (net/socket.c:2992): one fget, then classify that single object. The
    // family probes downcast the one Arc instead of re-looking the fd up — a
    // concurrent close/dup2 must not change the object mid-syscall. Errors:
    // an unknown descriptor is EBADF from the one lookup, a non-socket file
    // is NotASocket (ENOTSOCK), both before any userspace copy.
    let file = get_file_like(fd)?;
    let file = match file.downcast_arc::<PacketSocket>() {
        Ok(packet) => return Ok(RecvTarget::Packet(packet)),
        Err(file) => file,
    };
    let file = match file.downcast_arc::<Socket>() {
        Ok(socket) => return Ok(RecvTarget::Stream(socket)),
        Err(file) => file,
    };
    match file.downcast_arc::<NetlinkSocket>() {
        Ok(netlink) => Ok(RecvTarget::Netlink(netlink)),
        Err(_) => Err(StarryError::NotASocket),
    }
}

#[allow(clippy::too_many_arguments)]
fn recv_impl(
    current: &UserTaskRef,
    target: &RecvTarget,
    mut dst: impl Write + IoBufMut,
    flags: u32,
    name: Option<RecvName>,
    mut cmsg_builder: Option<CMsgBuilder<'_, '_>>,
    truncated_out: &mut bool,
    control_truncated_out: &mut bool,
) -> StarryResult<RecvOutcome> {
    let socket = match target {
        RecvTarget::Packet(packet) => {
            // Recv flags are per-call: MSG_DONTWAIT must reach the packet
            // path even when the fd itself is blocking.
            let (recv, from, truncated) = packet.recv_packet(&mut dst, flags)?;
            *truncated_out = truncated;
            let name_len = if let Some(name) = name {
                let mut len = name.capacity.read(current)?;
                from.write_to_user(current, name.addr, &mut len)?;
                Some(len)
            } else {
                None
            };
            if let Some(builder) = cmsg_builder.take() {
                builder.finish();
            }
            return Ok(RecvOutcome {
                output_flags: 0,
                received: recv as isize,
                name_len,
            });
        }
        RecvTarget::Netlink(netlink) => {
            // Netlink is a FileLike, not an ax_net_runtime Socket, so the flag-aware
            // recv path below is unreachable for it. Honor the recv flags
            // here: MSG_PEEK (do not consume the dump — getifaddrs/dnsmasq
            // peek-then-read to size their buffer), MSG_TRUNC (full datagram
            // length), MSG_DONTWAIT (non-blocking).
            let received = netlink.recv(
                &mut dst,
                flags & MSG_PEEK != 0,
                flags & MSG_TRUNC != 0,
                flags & MSG_DONTWAIT != 0,
            )?;
            // Surface MSG_TRUNC in the returned `msg_flags` when the datagram
            // did not fit (Linux sets it; getifaddrs sizes its buffer from it).
            *truncated_out = received.truncated;
            let name_len = if let Some(name) = name {
                let mut len = name.capacity.read(current)?;
                super::addr::write_netlink_addr(
                    current,
                    &received.source,
                    UserPtr::from(name.addr),
                    &mut len,
                )?;
                Some(len)
            } else {
                None
            };
            let credentials = netlink.passcred().then(|| {
                received.credentials.map_or_else(
                    || {
                        let credentials = current.as_thread().cred();
                        let user_ns = credentials.user_namespace().lock_irqsave();
                        ucred {
                            pid: 0,
                            uid: user_ns.project_kernel_uid(0).unwrap_or(65534),
                            gid: user_ns.project_kernel_gid(0).unwrap_or(65534),
                        }
                    },
                    |credentials| {
                        let credentials = Socket::project_unix_credentials(&credentials);
                        ucred {
                            pid: credentials.pid as _,
                            uid: credentials.uid,
                            gid: credentials.gid,
                        }
                    },
                )
            });
            let pktinfo = netlink.pktinfo();
            match cmsg_builder.take() {
                Some(mut builder) => {
                    if pktinfo {
                        use linux_raw_sys::{net::SOL_NETLINK, netlink::NETLINK_PKTINFO};

                        let group_mask = received.source.nl_groups;
                        let group = if group_mask == 0 {
                            0
                        } else {
                            group_mask.trailing_zeros() + 1
                        };
                        // Netlink preserves payload success when ancillary user copies fault.
                        if let Ok(copied) = builder.push_sized(
                            SOL_NETLINK,
                            NETLINK_PKTINFO,
                            size_of::<u32>(),
                            |data| {
                                data.copy_from_slice(&group.to_ne_bytes());
                                Ok(size_of::<u32>())
                            },
                        ) {
                            *control_truncated_out |= !copied;
                        }
                    }
                    if let Some(credentials) = credentials
                        && let Ok(copied) = push_credentials(&mut builder, credentials)
                    {
                        *control_truncated_out |= !copied;
                    }
                    builder.finish();
                }
                None => *control_truncated_out = pktinfo || credentials.is_some(),
            }
            return Ok(RecvOutcome {
                output_flags: 0,
                received: received.len as isize,
                name_len,
            });
        }
        RecvTarget::Stream(socket) => socket,
    };
    let mut recv_flags = RecvFlags::empty();
    if flags & MSG_ERRQUEUE != 0
        && matches!(
            socket.ip_domain(),
            linux_raw_sys::net::AF_INET | linux_raw_sys::net::AF_INET6
        )
    {
        recv_flags |= RecvFlags::ERRQUEUE | RecvFlags::DONTWAIT;
    }
    if flags & MSG_PEEK != 0 {
        recv_flags |= RecvFlags::PEEK;
    }
    if flags & MSG_TRUNC != 0 {
        recv_flags |= RecvFlags::TRUNCATE;
    }
    if flags & MSG_DONTWAIT != 0 {
        recv_flags |= RecvFlags::DONTWAIT;
    }
    if flags & MSG_OOB != 0 {
        recv_flags |= RecvFlags::OOB;
    }
    // Received SCM_RIGHTS fds get O_CLOEXEC when the caller passes
    // MSG_CMSG_CLOEXEC (recvmsg(2)); Linux net/core/scm.c scm_detach_fds.
    let cmsg_cloexec = flags & MSG_CMSG_CLOEXEC != 0;

    let mut cmsg = Vec::new();

    let mut remote_addr = name.map(|_| SocketAddrEx::Ip((Ipv4Addr::UNSPECIFIED, 0).into()));
    let recv = socket.recv_to_user(
        &mut dst,
        RecvOptions {
            from: remote_addr.as_mut(),
            flags: recv_flags,
            cmsg: Some(&mut cmsg),
            truncated: Some(truncated_out),
        },
    )?;

    let name_len = if let (Some(remote_addr), Some(name)) = (remote_addr, name) {
        let mut len = name.capacity.read(current)?;
        socket_addr_ex_for_user_name(socket.ip_domain(), remote_addr).write_to_user(
            current,
            UserPtr::from(name.addr),
            &mut len,
        )?;
        Some(len)
    } else {
        None
    };

    if cmsg_builder.is_none() && !cmsg.is_empty() {
        *control_truncated_out = true;
    }
    if let Some(mut builder) = cmsg_builder {
        for cmsg in cmsg {
            let pushed = match cmsg.into_any().downcast::<CMsg>() {
                Ok(cmsg) => match *cmsg {
                    CMsg::Rights { fds } => {
                        let total = fds.len();
                        let installed = builder.push_rights(fds, cmsg_cloexec)?;
                        if installed < total {
                            *control_truncated_out = true;
                        }
                        installed != 0
                    }
                },
                Err(cmsg) => match cmsg.downcast::<IpCmsg>() {
                    Ok(cmsg) => match *cmsg {
                        IpCmsg::Ipv4PacketInfo {
                            interface,
                            local_address,
                            destination,
                        } => builder.push_sized(
                            PROTO_IP,
                            IP_PKTINFO,
                            IPV4_PACKET_INFO_LEN,
                            |data| {
                                let index = interface.map_or(0, InterfaceId::to_linux_ifindex);
                                data[..4].copy_from_slice(&index.to_ne_bytes());
                                data[4..8].copy_from_slice(&local_address.octets());
                                data[8..12].copy_from_slice(&destination.octets());
                                Ok(IPV4_PACKET_INFO_LEN)
                            },
                        )?,
                        IpCmsg::Ipv4Ttl(ttl) => {
                            builder.push_sized(PROTO_IP, IP_TTL, size_of::<i32>(), |data| {
                                data.copy_from_slice(&i32::from(ttl).to_ne_bytes());
                                Ok(size_of::<i32>())
                            })?
                        }
                        IpCmsg::Ipv4Tos(tos) => {
                            builder.push_sized(PROTO_IP, IP_TOS, 1, |data| {
                                data[0] = tos;
                                Ok(1)
                            })?
                        }
                        IpCmsg::ExtendedError(error) => builder.push_extended_error(error)?,
                        IpCmsg::Ipv6PacketInfo(info) => builder.push_ipv6_packet_info(info)?,
                        IpCmsg::Ipv6HopLimit(hops) => builder.push_bytes(
                            IPPROTO_IPV6 as u32,
                            IPV6_HOPLIMIT,
                            &i32::from(hops).to_ne_bytes(),
                        )?,
                        IpCmsg::Ipv6TrafficClass(tclass) => builder.push_sized(
                            IPPROTO_IPV6 as u32,
                            IPV6_TCLASS,
                            size_of::<i32>(),
                            |data| {
                                data.copy_from_slice(&i32::from(tclass).to_ne_bytes());
                                Ok(size_of::<i32>())
                            },
                        )?,
                    },
                    Err(cmsg) => match cmsg.downcast::<SocketCmsg>() {
                        Ok(cmsg) => match *cmsg {
                            SocketCmsg::Credentials(credentials) => {
                                let credentials = Socket::project_unix_credentials(&credentials);
                                push_credentials(
                                    &mut builder,
                                    ucred {
                                        pid: credentials.pid as _,
                                        uid: credentials.uid,
                                        gid: credentials.gid,
                                    },
                                )?
                            }
                            SocketCmsg::Timestamp(timestamp) => builder.push_sized(
                                SOL_SOCKET,
                                SCM_TIMESTAMP,
                                size_of::<timeval>(),
                                |data| {
                                    let timestamp = timeval::from_time_value(timestamp);
                                    // SAFETY: `timestamp` lives through the
                                    // copy, and `timeval` is a plain C ABI
                                    // record with no padding requirements for
                                    // reading its initialized byte layout.
                                    data.copy_from_slice(unsafe {
                                        core::slice::from_raw_parts(
                                            (&timestamp as *const timeval).cast::<u8>(),
                                            size_of::<timeval>(),
                                        )
                                    });
                                    Ok(size_of::<timeval>())
                                },
                            )?,
                        },
                        Err(_) => {
                            warn!("received unexpected cmsg");
                            continue;
                        }
                    },
                },
            };
            if !pushed {
                *control_truncated_out = true;
                break;
            }
        }
        builder.finish();
    }

    debug!("sys_recv => recv: {recv}");
    Ok(RecvOutcome {
        output_flags: if recv_flags.contains(RecvFlags::ERRQUEUE) {
            MSG_ERRQUEUE
        } else {
            0
        },
        received: recv as isize,
        name_len,
    })
}

fn push_credentials(builder: &mut CMsgBuilder<'_, '_>, credentials: ucred) -> StarryResult<bool> {
    builder.push_sized(SOL_SOCKET, SCM_CREDENTIALS, size_of::<ucred>(), |data| {
        // SAFETY: ucred is an initialized C ABI record of three 32-bit integers.
        data.copy_from_slice(unsafe {
            core::slice::from_raw_parts((&credentials as *const ucred).cast(), size_of::<ucred>())
        });
        Ok(size_of::<ucred>())
    })
}

pub fn sys_recvfrom(
    current: &UserTaskRef,
    fd: i32,
    buf: *mut u8,
    len: usize,
    flags: u32,
    addr: UserPtr<sockaddr>,
    addrlen: UserPtr<socklen_t>,
) -> StarryResult<isize> {
    // Linux resolves the descriptor before touching the user buffers
    // (EBADF/ENOTSOCK precede EFAULT).
    let target = resolve_recv_target(fd)?;
    let addr = addr.as_ptr();
    let addrlen = addrlen.as_ptr();
    let name = if addr.is_null() {
        None
    } else {
        Some(RecvName {
            addr,
            capacity: RecvNameCapacity::User(addrlen),
        })
    };
    let outcome = recv_impl(
        current,
        &target,
        VmBytesMut::new(current, buf, len),
        flags,
        name,
        None,
        &mut false,
        &mut false,
    )?;
    if let Some(name_len) = outcome.name_len {
        addrlen.vm_write(current, name_len)?;
    }
    Ok(outcome.received)
}

pub fn sys_recvmsg(
    current: &UserTaskRef,
    fd: i32,
    msg: UserPtr<msghdr>,
    flags: u32,
) -> StarryResult<isize> {
    // Linux resolves the descriptor before copying the user msghdr
    // (EBADF/ENOTSOCK precede EFAULT).
    let target = resolve_recv_target(fd)?;
    let msg = msg.as_ptr();
    // SAFETY: Linux `msghdr` contains only integers and raw pointers.
    let mut header = unsafe { msg.vm_read_any(current)? };
    let mut truncated = false;
    let mut control_truncated = false;
    let name = (!header.msg_name.is_null()).then_some(RecvName {
        addr: header.msg_name.cast(),
        capacity: RecvNameCapacity::Header(decode_msg_namelen(header.msg_namelen)?),
    });
    let outcome = recv_impl(
        current,
        &target,
        IoVectorBuf::new(current, header.msg_iov as *mut IoVec, header.msg_iovlen)?.into_io(),
        flags,
        name,
        (!header.msg_control.is_null()).then(|| {
            CMsgBuilder::new(
                current,
                UserPtr::from(header.msg_control as *mut cmsghdr),
                &mut header.msg_controllen,
            )
        }),
        &mut truncated,
        &mut control_truncated,
    )?;
    if let Some(name_len) = outcome.name_len {
        header.msg_namelen = name_len as _;
    }
    // Linux: on success, set msg.msg_flags to indicate truncation etc.
    header.msg_flags = outcome.message_flags(truncated, control_truncated);
    write_recvmsg_outputs(current, msg, &header)?;
    Ok(outcome.received)
}

/// Copies only Linux's value-result fields. Input pointers may reside in a
/// read-only page and must not be overwritten by a whole-structure copyout.
fn write_recvmsg_outputs(
    current: &UserTaskRef,
    pointer: *mut msghdr,
    header: &msghdr,
) -> StarryResult<()> {
    if !header.msg_name.is_null() {
        pointer
            .cast::<u8>()
            .wrapping_add(core::mem::offset_of!(msghdr, msg_namelen))
            .cast::<i32>()
            .vm_write(current, header.msg_namelen)?;
    }
    pointer
        .cast::<u8>()
        .wrapping_add(core::mem::offset_of!(msghdr, msg_flags))
        .cast::<u32>()
        .vm_write(current, header.msg_flags)?;
    pointer
        .cast::<u8>()
        .wrapping_add(core::mem::offset_of!(msghdr, msg_controllen))
        .cast::<usize>()
        .vm_write(current, header.msg_controllen)?;
    Ok(())
}

fn write_mmsg_len(current: &UserTaskRef, pointer: *mut mmsghdr, len: u32) -> StarryResult<()> {
    pointer
        .cast::<u8>()
        .wrapping_add(core::mem::offset_of!(mmsghdr, msg_len))
        .cast::<u32>()
        .vm_write(current, len)?;
    Ok(())
}

/// Send multiple datagrams in one syscall.
pub fn sys_sendmmsg(
    current: &UserTaskRef,
    fd: i32,
    msgvec: UserPtr<mmsghdr>,
    vlen: u32,
    flags: u32,
) -> StarryResult<isize> {
    let msgvec = msgvec.as_ptr();
    if vlen == 0 {
        return Ok(0);
    }
    // Linux clamps vlen to UIO_MAXIOV and proceeds (net/socket.c:2796); it
    // never rejects an over-cap batch with EINVAL.
    let vlen = vlen.min(MMSG_MAX_VLEN);

    let mut sent = 0;
    for index in 0..vlen as usize {
        let slot = msgvec.wrapping_add(index);
        // Include import and copyout failures in the per-message result:
        // once a prefix completed, Linux returns its count over a later error.
        let result = (|| -> StarryResult<()> {
            // SAFETY: Linux mmsghdr contains only integers and raw pointers.
            let msg = unsafe { slot.vm_read_any(current)? };
            let cmsg = parse_send_cmsgs(
                current,
                msg.msg_hdr.msg_control as usize,
                msg.msg_hdr.msg_controllen,
            )?;
            let sent = send_impl(
                current,
                fd,
                IoVectorBuf::new(
                    current,
                    msg.msg_hdr.msg_iov as *const IoVec,
                    msg.msg_hdr.msg_iovlen,
                )?
                .into_io(),
                flags,
                msg.msg_hdr.msg_name.cast(),
                decode_msg_namelen(msg.msg_hdr.msg_namelen)?,
                cmsg,
            )?;
            write_mmsg_len(current, slot, sent as u32)
        })();
        match result {
            Ok(()) => sent += 1,
            Err(error) if sent == 0 => return Err(error),
            Err(_) => break,
        }
    }
    Ok(sent)
}

/// Receive multiple datagrams in one syscall.
pub fn sys_recvmmsg(
    current: &UserTaskRef,
    fd: i32,
    msgvec: UserPtr<mmsghdr>,
    vlen: u32,
    flags: u32,
    timeout: UserConstPtr<timespec>,
) -> StarryResult<isize> {
    let msgvec = msgvec.as_ptr();
    let timeout_ptr = timeout.as_ptr();
    if vlen == 0 {
        return Ok(0);
    }
    // Linux do_recvmmsg does not cap vlen; Starry bounds the batch to
    // UIO_MAXIOV so the fallible VM copy imports a bounded user array. Clamp
    // rather than reject with EINVAL so an over-cap batch still makes
    // progress, matching sendmmsg's UIO_MAXIOV clamp (net/socket.c:2796).
    let vlen = vlen.min(MMSG_MAX_VLEN);

    let timeout = parse_recvmmsg_timeout(current, timeout_ptr)?;
    // TODO: deadline is only checked between recv_impl calls. If a single
    // recv_impl blocks waiting for data (socket has nothing to read), the
    // deadline cannot interrupt it. Needs a non-blocking recv path or
    // SO_RCVTIMEO support at the socket layer to fix.
    let deadline = timeout.map(|t| monotonic_time().saturating_add(t));
    // Linux do_recvmmsg resolves the descriptor before any userspace
    // mmsghdr copy (EBADF/ENOTSOCK precede EFAULT/EINVAL) and resolves it
    // once for the batch, not once per message (net/socket.c:2992). The
    // resolver accepts every socket kind recvmsg accepts — including
    // netlink/packet, which the old Socket::from_fd pre-check rejected.
    let target = resolve_recv_target(fd)?;
    let mut received = 0;
    let mut remaining = None;
    let mut flags = flags;
    for index in 0..vlen as usize {
        let slot = msgvec.wrapping_add(index);
        let result = (|| -> StarryResult<()> {
            // SAFETY: Linux `mmsghdr` contains only integer fields and raw
            // pointers through its nested `msghdr`.
            let mut msg = unsafe { slot.vm_read_any(current)? };
            let name = (!msg.msg_hdr.msg_name.is_null()).then_some(RecvName {
                addr: msg.msg_hdr.msg_name.cast(),
                capacity: RecvNameCapacity::Header(decode_msg_namelen(msg.msg_hdr.msg_namelen)?),
            });
            let mut truncated = false;
            let mut control_truncated = false;
            let outcome = recv_impl(
                current,
                &target,
                IoVectorBuf::new(
                    current,
                    msg.msg_hdr.msg_iov as *mut IoVec,
                    msg.msg_hdr.msg_iovlen,
                )?
                .into_io(),
                flags,
                name,
                (!msg.msg_hdr.msg_control.is_null()).then(|| {
                    CMsgBuilder::new(
                        current,
                        UserPtr::from(msg.msg_hdr.msg_control as *mut cmsghdr),
                        &mut msg.msg_hdr.msg_controllen,
                    )
                }),
                &mut truncated,
                &mut control_truncated,
            )?;

            if let Some(name_len) = outcome.name_len {
                msg.msg_hdr.msg_namelen = name_len as _;
            }
            msg.msg_hdr.msg_flags = outcome.message_flags(truncated, control_truncated);
            let header_pointer = slot
                .cast::<u8>()
                .wrapping_add(core::mem::offset_of!(mmsghdr, msg_hdr))
                .cast::<msghdr>();
            write_recvmsg_outputs(current, header_pointer, &msg.msg_hdr)?;
            write_mmsg_len(current, slot, outcome.received as u32)
        })();
        match result {
            Ok(()) => {
                received += 1;
                // MSG_WAITFORONE: once a datagram is received, remaining
                // recvs must not block (Linux do_recvmmsg net/socket.c:3055
                // sets MSG_DONTWAIT after the first packet). Without this a
                // vlen>1 recvmmsg on a socket with fewer datagrams blocks
                // forever on the next recv.
                if flags & MSG_WAITFORONE != 0 {
                    flags |= MSG_DONTWAIT;
                }
                if let Some(deadline) = deadline {
                    let left = deadline.saturating_sub(monotonic_time());
                    remaining = Some(left);
                    if left.is_zero() {
                        break;
                    }
                }
            }
            Err(e) => {
                if received == 0 {
                    return Err(e);
                }
                break;
            }
        }
    }

    if let Some(left) = remaining {
        let ts = timespec::from_time_value(left);
        UserPtr::from(timeout_ptr as *mut timespec).write_abi_fields(
            current,
            &mut [0; size_of::<timespec>()],
            |writer| {
                writer.put_field(core::mem::offset_of!(timespec, tv_sec), &ts.tv_sec)?;
                writer.put_field(core::mem::offset_of!(timespec, tv_nsec), &ts.tv_nsec)
            },
        )?;
    }
    Ok(received)
}

fn send_socket(
    current: &UserTaskRef,
    socket: &Socket,
    mut src: impl Read + IoBuf,
    flags: u32,
    addr: *const sockaddr,
    addrlen: socklen_t,
    control: SendControl,
) -> StarryResult<isize> {
    if control.credentials.is_some() && !socket.is_unix() {
        return Err(StarryError::InvalidInput);
    }
    if control.has_ipv6_control() && socket.ip_domain() != linux_raw_sys::net::AF_INET6 {
        return Err(StarryError::InvalidInput);
    }
    if control.ipv4_packet_info.is_some() && !socket.is_inet() {
        return Err(StarryError::InvalidInput);
    }
    let addr = if addr.is_null() {
        // addr == NULL: treat as no address regardless of addrlen.
        // Linux sendto(..., NULL, nonzero) sends to connected peer or
        // returns EDESTADDRREQ on unconnected socket, never EINVAL.
        None
    } else if addrlen == 0 {
        return Err(StarryError::InvalidInput);
    } else {
        let addr = SocketAddrEx::read_from_user(current, UserConstPtr::from(addr), addrlen)?;
        Some(addr)
    };

    let send_flags = SendFlags::from_bits_retain(flags);

    let sent = socket.send_from_user(
        &mut src,
        Socket::with_current_sender_credentials(SendOptions {
            to: addr,
            flags: send_flags,
            cmsg: control.messages,
            sender_credentials: control.credentials.map(SendCredentials::Explicit),
            ipv4_packet_info: control.ipv4_packet_info,
            ipv6_packet_info: control.ipv6_packet_info,
            ipv6_hop_limit: control.ipv6_hop_limit,
        }),
    )?;

    Ok(sent as isize)
}

pub(crate) fn uring_send(
    current: &UserTaskRef,
    socket: &Socket,
    sqe: &crate::file::io_uring::IoUringSqe,
    message: bool,
    vectors: Option<IoVectorBuf<'_>>,
) -> StarryResult<isize> {
    let flags = sqe.rw_flags | MSG_DONTWAIT;
    if message {
        // SAFETY: msghdr contains only integer fields and raw pointers.
        let msg = unsafe { (sqe.addr as *const msghdr).vm_read_any(current)? };
        let control = parse_send_cmsgs(current, msg.msg_control as usize, msg.msg_controllen)?;
        send_socket(
            current,
            socket,
            match vectors {
                Some(vectors) => vectors,
                None => IoVectorBuf::new(current, msg.msg_iov.cast(), msg.msg_iovlen)?,
            }
            .into_io(),
            flags,
            msg.msg_name.cast(),
            decode_msg_namelen(msg.msg_namelen)?,
            control,
        )
    } else {
        send_socket(
            current,
            socket,
            VmBytes::new(current, sqe.addr as *const u8, sqe.len as usize),
            flags,
            sqe.off as *const sockaddr,
            sqe.splice_fd_in as u16 as u32,
            SendControl::default(),
        )
    }
}

/// Return the CQE result and the socket receive result separately. The
/// latter determines multishot termination before header accounting.
pub(crate) fn uring_recv(
    current: &UserTaskRef,
    socket: &Arc<Socket>,
    sqe: &crate::file::io_uring::IoUringSqe,
    message: bool,
    selected: Option<(u64, usize)>,
    multi: bool,
    vectors: Option<IoVectorBuf<'_>>,
) -> StarryResult<(isize, isize)> {
    let target = RecvTarget::Stream(socket.clone());
    let flags = sqe.rw_flags | MSG_DONTWAIT;
    if !message {
        let (addr, len) = selected.unwrap_or((sqe.addr, sqe.len as usize));
        let limit = if sqe.len == 0 {
            len
        } else {
            len.min(sqe.len as usize)
        };
        let received = recv_impl(
            current,
            &target,
            VmBytesMut::new(current, addr as *mut u8, limit),
            flags,
            None,
            None,
            &mut false,
            &mut false,
        )?
        .received;
        return Ok((received, received));
    }

    let pointer = sqe.addr as *mut msghdr;
    // SAFETY: msghdr contains only integer fields and raw pointers.
    let mut header = unsafe { pointer.vm_read_any(current)? };
    let mut prefix = 0;
    if multi {
        let (addr, len) = selected.ok_or(StarryError::InvalidInput)?;
        let name_len = decode_msg_namelen(header.msg_namelen)? as usize;
        prefix = (16 + name_len)
            .checked_add(header.msg_controllen)
            .filter(|&n| n <= len)
            .ok_or(StarryError::InvalidInput)?;
        header.msg_name = if name_len == 0 {
            core::ptr::null_mut()
        } else {
            (addr as *mut u8).wrapping_add(16).cast()
        };
        header.msg_control = (addr as *mut u8).wrapping_add(16 + name_len).cast();
    }
    let mut truncated = false;
    let mut control_truncated = false;
    let name = (!header.msg_name.is_null()).then_some(RecvName {
        addr: header.msg_name.cast(),
        capacity: RecvNameCapacity::Header(decode_msg_namelen(header.msg_namelen)?),
    });
    let control = (!header.msg_control.is_null()).then(|| {
        CMsgBuilder::new(
            current,
            UserPtr::from(header.msg_control.cast::<cmsghdr>()),
            &mut header.msg_controllen,
        )
    });
    let outcome = if let Some((addr, len)) = selected {
        let mut capacity = len - prefix;
        if !multi {
            if header.msg_iovlen > 1 {
                return Err(StarryError::InvalidInput);
            }
            if header.msg_iovlen == 1 {
                let iov = header.msg_iov.cast::<IoVec>().vm_read(current)?;
                if iov.iov_len != 0 {
                    capacity = capacity.min(
                        iov.iov_len
                            .try_into()
                            .map_err(|_| StarryError::InvalidInput)?,
                    );
                }
            }
        }
        recv_impl(
            current,
            &target,
            VmBytesMut::new(current, (addr as *mut u8).wrapping_add(prefix), capacity),
            flags,
            name,
            control,
            &mut truncated,
            &mut control_truncated,
        )?
    } else {
        recv_impl(
            current,
            &target,
            match vectors {
                Some(vectors) => vectors,
                None => IoVectorBuf::new(current, header.msg_iov.cast(), header.msg_iovlen)?,
            }
            .into_io(),
            flags,
            name,
            control,
            &mut truncated,
            &mut control_truncated,
        )?
    };
    header.msg_namelen = outcome.name_len.unwrap_or_default() as _;
    header.msg_flags = outcome.message_flags(truncated, control_truncated);
    if multi && let Some((addr, len)) = selected {
        let output = [
            header.msg_namelen as u32,
            header.msg_controllen as u32,
            outcome.received as u32,
            header.msg_flags,
        ];
        (addr as *mut [u32; 4]).vm_write(current, output)?;
        let written = prefix + (outcome.received as usize).min(len - prefix);
        return Ok((written as isize, outcome.received));
    }
    write_recvmsg_outputs(current, pointer, &header)?;
    Ok((outcome.received, outcome.received))
}
