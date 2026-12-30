//! `AF_NETLINK` socket family.
//!
//! Minimal but real implementation covering the use cases that matter for
//! libudev / iproute2 / genl-ctrl-list interop:
//!
//! - `NETLINK_KOBJECT_UEVENT` (15): subscribe to kernel uevent broadcasts;
//!   listener side only — kernel emitters call [`broadcast`].
//! - `NETLINK_ROUTE` (0): rtnetlink socket; `bind` + `read`/`recv` work,
//!   exposes link, address and IPv4/IPv6 route control in the creating namespace.
//! - `NETLINK_GENERIC` (16): same shape as NETLINK_ROUTE — a queued byte
//!   transport that genl userspace can drive.
//!
//! The kernel calls [`broadcast`] with a protocol id, a group bit, and a
//! byte payload; every socket subscribed to that protocol + group
//! gets the payload pushed into its receive queue and its pollers woken.
//! Queue full → drop (matches Linux `sock_queue_rcv_skb_reason()`).

mod ipv6;

use alloc::{
    borrow::Cow,
    collections::VecDeque,
    format,
    string::String,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::{
    mem::size_of,
    net::{IpAddr, Ipv4Addr},
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};

use ax_lazyinit::LazyLock;
use ax_net_runtime::{
    InterfaceFlags, InterfaceId, InterfaceKind, IpCidr, RouteInfo, options::UnixCredentials,
};
use axpoll::{IoEvents, Pollable};
use axpoll_set::PollSet;
use linux_raw_sys::{
    general::{CAP_NET_ADMIN, O_RDWR, S_IFSOCK, SOCKFS_MAGIC},
    net::AF_NETLINK,
    netlink::{
        NETLINK_GENERIC, NETLINK_KOBJECT_UEVENT, NETLINK_ROUTE, rtnetlink_groups, sockaddr_nl,
    },
};

use super::{InodeKey, allocate_socket_inode, link, net};
use crate::{
    Errno, StarryError, StarryResult,
    file::{FileLike, IoDst, IoSrc, Socket, StatfsIdentity},
    namespace::NetNamespaceView,
    sync::Mutex,
    task::{
        current_user_task,
        future::{block_on_user, poll_io},
    },
};

/// Maximum number of queued receive messages per socket.  Matches
/// libudev's default monitor buffer expectation (~32 messages × 4 KiB).
const MAX_QUEUED: usize = 128;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const NLM_F_REQUEST: u16 = 1;
const NLM_F_MULTI: u16 = 2;
const NLM_F_ACK: u16 = 4;
const NLM_F_ROOT: u16 = 0x100;
const NLM_F_MATCH: u16 = 0x200;
const NLM_F_DUMP: u16 = NLM_F_ROOT | NLM_F_MATCH;

/// Generic netlink controller family ID. Linux's
/// `Documentation/netlink/genetlink-legacy.rst` reserves this for
/// the controller and only the controller; family ID assignment for
/// other families starts above this.
const GENL_ID_CTRL: u16 = 0x10;

const CTRL_CMD_NEWFAMILY: u8 = 1;
const CTRL_CMD_GETFAMILY: u8 = 3;
const CTRL_ATTR_FAMILY_ID: u16 = 1;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;
const CTRL_ATTR_VERSION: u16 = 3;
const CTRL_ATTR_HDRSIZE: u16 = 4;
const CTRL_ATTR_MAXATTR: u16 = 5;

/// Linux's max length of a family name, including the NUL terminator.
const GENL_NAMSIZ: usize = 16;
const CTRL_VERSION: u32 = 2;
const CTRL_MAX_ATTR: u32 = 11;

const RTM_GETLINK: u16 = 18;
const RTM_NEWLINK: u16 = 16;
const RTM_DELLINK: u16 = 17;
const RTM_SETLINK: u16 = 19;
const RTM_GETADDR: u16 = 22;
const RTM_NEWADDR: u16 = 20;
const RTM_DELADDR: u16 = 21;
const RTM_NEWROUTE: u16 = 24;
const RTM_DELROUTE: u16 = 25;
const RTM_GETROUTE: u16 = 26;
const RTM_F_CLONED: u32 = 0x200;
const RTM_F_LOOKUP_TABLE: u32 = 0x1000;
const RTA_UID: u16 = 25;
const RT_SCOPE_LINK: u8 = 253;
const RT_TABLE_LOCAL: u8 = 255;
const RTPROT_KERNEL: u8 = 2;
const RTN_LOCAL: u8 = 2;
const RTM_F_PREFIX: u32 = 0x800;

const AF_UNSPEC: u8 = 0;
const AF_INET: u8 = 2;
const AF_INET6: u8 = 10;

const IFLA_ADDRESS: u16 = 1;
const IFLA_BROADCAST: u16 = 2;
const IFLA_IFNAME: u16 = 3;
const IFLA_MTU: u16 = 4;
const IFLA_QDISC: u16 = 6;
const IFLA_TXQLEN: u16 = 13;
const IFLA_OPERSTATE: u16 = 16;
const IFLA_LINKINFO: u16 = 18;

const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFA_LABEL: u16 = 3;
const IFA_BROADCAST: u16 = 4;

const RTA_DST: u16 = 1;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
const RTA_PRIORITY: u16 = 6;
const RTA_PREFSRC: u16 = 7;

const IF_OPER_UNKNOWN: u8 = 0;
const IF_OPER_UP: u8 = 6;

const RT_SCOPE_UNIVERSE: u8 = 0;
const RT_SCOPE_HOST: u8 = 254;

const RT_TABLE_MAIN: u8 = 254;

const RTPROT_BOOT: u8 = 3;

const RTN_UNICAST: u8 = 1;

#[repr(C)]
#[derive(Clone, Copy)]
struct NlMsgHdr {
    len: u32,
    ty: u16,
    flags: u16,
    seq: u32,
    pid: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct GenlMsgHdr {
    cmd: u8,
    version: u8,
    reserved: u16,
}

/// Linux errno values used in `NLMSG_ERROR` payloads. Spelled out
/// here so the genl controller doesn't depend on a target-specific
/// errno table.
#[allow(non_upper_case_globals)]
const libc_ENOENT: i32 = 2;

#[allow(non_upper_case_globals)]
const libc_EOPNOTSUPP: i32 = 95;

#[repr(C)]
#[derive(Clone, Copy)]
struct RtAttr {
    len: u16,
    ty: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IfInfoMsg {
    family: u8,
    pad: u8,
    ty: u16,
    index: i32,
    flags: u32,
    change: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IfAddrMsg {
    family: u8,
    prefix_len: u8,
    flags: u8,
    scope: u8,
    index: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RtMsg {
    family: u8,
    dst_len: u8,
    src_len: u8,
    tos: u8,
    table: u8,
    protocol: u8,
    scope: u8,
    ty: u8,
    flags: u32,
}

struct LinkInfo {
    index: i32,
    name: String,
    ty: u16,
    flags: u32,
    mtu: u32,
    qlen: u32,
    qdisc: &'static str,
    operstate: u8,
    /// `dev_addr` and `broadcast`, reported only when `addr_len` is nonzero.
    link_addresses: Option<([u8; 6], [u8; 6])>,
}

struct AddrInfo {
    index: u32,
    label: String,
    prefix_len: u8,
    scope: u8,
    local: [u8; 4],
    broadcast: Option<[u8; 4]>,
}

#[derive(Default)]
struct LinkFilter {
    index: Option<i32>,
    name: Option<String>,
}

impl LinkFilter {
    // `iproute2` resolves `dev <name>` by sending RTM_GETLINK with either an
    // ifindex or IFLA_IFNAME. Keep dump requests unfiltered, but honor those
    // selectors so a lookup for eth1 does not accidentally return lo first.
    fn matches(&self, link: &LinkInfo) -> bool {
        self.index.is_none_or(|index| link.index == index)
            && self.name.as_ref().is_none_or(|name| link.name == *name)
    }

    fn has_selector(&self) -> bool {
        self.index.is_some() || self.name.is_some()
    }
}

#[derive(Default)]
struct AddrFilter {
    family: u8,
    index: Option<u32>,
    label: Option<String>,
}

impl AddrFilter {
    // `ip addr show dev <name>` resolves the link first, then sends
    // RTM_GETADDR with `ifaddrmsg.ifa_index`. Some callers also include
    // IFA_LABEL. An unfiltered dump still returns every IPv4 address.
    fn matches(&self, addr: &AddrInfo) -> bool {
        matches!(self.family, AF_UNSPEC | AF_INET)
            && self.index.is_none_or(|index| addr.index == index)
            && self.label.as_ref().is_none_or(|label| addr.label == *label)
    }

    fn has_selector(&self) -> bool {
        self.index.is_some() || self.label.is_some()
    }
}

#[derive(Clone, Copy, Default)]
struct NetlinkState {
    addr: Option<sockaddr_nl>,
    memberships: Option<u64>,
    registered: bool,
    receive_buffer_size: usize,
    passcred: bool,
    pktinfo: bool,
    reuse_address: bool,
    broadcast: bool,
}

pub struct NetlinkSocket {
    inode: u64,
    protocol: u32,
    network: NetNamespaceView,
    socket_type: u32,
    non_blocking: AtomicBool,
    poll_rx: PollSet,
    state: Mutex<NetlinkState>,
    queue: Mutex<VecDeque<NetlinkDatagram>>,
}

#[derive(Clone)]
struct NetlinkDatagram {
    payload: Arc<[u8]>,
    groups: u32,
    port: u32,
    credentials: Option<UnixCredentials>,
}

pub struct NetlinkRead {
    pub len: usize,
    pub truncated: bool,
    pub source: sockaddr_nl,
    pub credentials: Option<UnixCredentials>,
}

/// Global registry of bound or subscribed netlink sockets, used by [`broadcast`] to dispatch
/// kernel-side messages. Holds weak refs so socket close drops naturally; dead
/// entries are pruned on each broadcast.
static NETLINK_SOCKETS: LazyLock<Mutex<Vec<Weak<NetlinkSocket>>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

static NEXT_AUTOBIND_PORT: AtomicU32 = AtomicU32::new(u32::MAX);

impl NetlinkSocket {
    pub(crate) fn network(&self) -> &NetNamespaceView {
        &self.network
    }

    pub fn new(protocol: u32, socket_type: u32) -> Arc<Self> {
        Arc::new(Self {
            inode: allocate_socket_inode(),
            protocol,
            network: NetNamespaceView::current(),
            socket_type,
            non_blocking: AtomicBool::new(false),
            poll_rx: PollSet::new(),
            state: Mutex::new(NetlinkState::default()),
            queue: Mutex::new(VecDeque::with_capacity(MAX_QUEUED)),
        })
    }

    pub fn bind(self: &Arc<Self>, addr: sockaddr_nl) -> StarryResult {
        if addr.nl_family as u32 != AF_NETLINK {
            return Err(StarryError::InvalidInput);
        }
        self.bind_address(addr, false)
    }

    fn bind_address(self: &Arc<Self>, mut addr: sockaddr_nl, autobind: bool) -> StarryResult {
        let mut sockets = NETLINK_SOCKETS.lock();
        let mut state = self.state.lock();
        if let Some(bound) = state.addr {
            return if autobind
                || (addr.nl_pid != 0
                    && bound.nl_pid == addr.nl_pid
                    && state.memberships.unwrap_or_default() as u32 == addr.nl_groups)
            {
                Ok(())
            } else {
                Err(StarryError::InvalidInput)
            };
        }
        {
            sockets.retain(|weak| weak.strong_count() != 0);
            let port_used = |port| {
                sockets.iter().filter_map(Weak::upgrade).any(|socket| {
                    !Arc::ptr_eq(&socket, self)
                        && socket.protocol == self.protocol
                        && socket.network.same_namespace(&self.network)
                        && socket
                            .state
                            .lock()
                            .addr
                            .is_some_and(|bound| bound.nl_pid == port)
                })
            };
            if addr.nl_pid == 0 {
                let preferred = Socket::current_unix_credentials().pid;
                addr.nl_pid = if preferred != 0 && !port_used(preferred) {
                    preferred
                } else {
                    loop {
                        let port = NEXT_AUTOBIND_PORT.fetch_sub(1, Ordering::Relaxed);
                        if port != 0 && !port_used(port) {
                            break port;
                        }
                    }
                };
            } else if port_used(addr.nl_pid) {
                return Err(Errno::EADDRINUSE.into());
            }
        }
        if !autobind && (state.memberships.is_some() || addr.nl_groups != 0) {
            let groups = state.memberships.get_or_insert(0);
            *groups = (*groups & !(u32::MAX as u64)) | u64::from(addr.nl_groups);
        }
        state.addr = Some(addr);
        self.register(&mut sockets, &mut state);
        Ok(())
    }

    fn register(self: &Arc<Self>, sockets: &mut Vec<Weak<Self>>, state: &mut NetlinkState) {
        if !state.registered {
            sockets.retain(|socket| socket.strong_count() != 0);
            sockets.push(Arc::downgrade(self));
            state.registered = true;
        }
    }

    fn group_count(&self) -> u32 {
        match self.protocol {
            NETLINK_ROUTE => rtnetlink_groups::__RTNLGRP_MAX as u32 - 1,
            _ => u32::BITS,
        }
    }

    pub fn set_membership(self: &Arc<Self>, group: u32, join: bool) -> StarryResult {
        let mut sockets = NETLINK_SOCKETS.lock();
        let mut state = self.state.lock();
        let groups = state.memberships.get_or_insert(0);
        if !(1..=self.group_count()).contains(&group) {
            return Err(StarryError::InvalidInput);
        }
        let mask = 1_u64 << (group - 1);
        if join {
            *groups |= mask;
            self.register(&mut sockets, &mut state);
        } else {
            *groups &= !mask;
        }
        Ok(())
    }

    pub fn membership_words(&self) -> ([u32; 2], usize) {
        match self.state.lock().memberships {
            Some(groups) => (
                [groups as u32, (groups >> u32::BITS) as u32],
                self.group_count().div_ceil(u32::BITS) as usize,
            ),
            None => ([0; 2], 0),
        }
    }

    pub fn local_addr(&self) -> sockaddr_nl {
        let state = self.state.lock();
        sockaddr_nl {
            nl_family: AF_NETLINK as _,
            nl_pad: 0,
            nl_pid: state.addr.map_or(0, |address| address.nl_pid),
            nl_groups: state.memberships.unwrap_or_default() as u32,
        }
    }

    pub fn set_receive_buffer_size(&self, size: usize) {
        self.state.lock().receive_buffer_size = size;
    }
    pub fn passcred(&self) -> bool {
        self.state.lock().passcred
    }
    pub fn set_passcred(&self, enabled: bool) {
        self.state.lock().passcred = enabled;
    }
    pub fn pktinfo(&self) -> bool {
        self.state.lock().pktinfo
    }
    pub fn set_pktinfo(&self, enabled: bool) {
        self.state.lock().pktinfo = enabled;
    }
    pub fn reuse_address(&self) -> bool {
        self.state.lock().reuse_address
    }
    pub fn set_reuse_address(&self, enabled: bool) {
        self.state.lock().reuse_address = enabled;
    }

    /// Returns the generic SO_BROADCAST policy stored on this socket.
    pub fn broadcast(&self) -> bool {
        self.state.lock().broadcast
    }

    /// Updates socket policy without changing netlink multicast membership.
    pub fn set_broadcast(&self, enabled: bool) {
        self.state.lock().broadcast = enabled;
    }
    pub fn protocol(&self) -> u32 {
        self.protocol
    }
    pub fn socket_type(&self) -> u32 {
        self.socket_type
    }

    /// Enqueue a kernel-originated datagram and wake readers.
    pub fn deliver_datagram(&self, payload: Vec<u8>) {
        self.enqueue(NetlinkDatagram {
            payload: payload.into(),
            groups: 0,
            port: 0,
            credentials: None,
        });
    }

    fn enqueue(&self, datagram: NetlinkDatagram) {
        let mut queue = self.queue.lock();
        if queue.len() < MAX_QUEUED {
            queue.push_back(datagram);
            drop(queue);
            unsafe { self.poll_rx.wake(IoEvents::IN) };
        }
    }

    fn local_pid(&self) -> u32 {
        let mut state = self.state.lock();
        match state.addr {
            Some(addr) if addr.nl_pid != 0 => addr.nl_pid,
            _ => {
                let task = crate::task::current_user_task();
                let thread = task.as_thread();
                let pid = crate::task::current_pid_view()
                    .visible_number(&thread.proc_data.identity())
                    .expect("current process is visible in its active PID namespace")
                    .get();
                state.addr = Some(sockaddr_nl {
                    nl_family: AF_NETLINK as _,
                    nl_pad: 0,
                    nl_pid: pid,
                    nl_groups: 0,
                });
                pid
            }
        }
    }

    /// Minimal NETLINK_GENERIC controller responder. Recognizes
    /// `CTRL_CMD_GETFAMILY` on the controller family (`GENL_ID_CTRL`)
    /// and either reports the controller itself (for a `nlctrl` name
    /// query or a `NLM_F_DUMP`) or returns `NLMSG_ERROR(-ENOENT)`
    /// for any other family name. Any request whose `nlmsg_type` is
    /// not `GENL_ID_CTRL` — i.e. addressed to an unregistered family
    /// — also returns `-ENOENT`. This matches what libnl-genl and
    /// `genl-ctrl-list` need to enumerate the controller and report
    /// "no other families" cleanly.
    fn build_genl_response(&self, request: &[u8]) -> StarryResult<Vec<u8>> {
        if request.len() < size_of::<NlMsgHdr>() + size_of::<GenlMsgHdr>() {
            return Err(StarryError::InvalidInput);
        }
        let header = unsafe { request.as_ptr().cast::<NlMsgHdr>().read_unaligned() };
        let genl = unsafe {
            request
                .as_ptr()
                .add(size_of::<NlMsgHdr>())
                .cast::<GenlMsgHdr>()
                .read_unaligned()
        };
        let pid = self.local_pid();
        let mut response = Vec::new();

        // Unknown family (anything not the controller) → ENOENT.
        if header.ty != GENL_ID_CTRL {
            push_nlmsg_error(&mut response, request, pid, -libc_ENOENT);
            return Ok(response);
        }

        if genl.cmd != CTRL_CMD_GETFAMILY {
            // Other controller commands are unimplemented.
            push_nlmsg_error(&mut response, request, pid, -libc_EOPNOTSUPP);
            return Ok(response);
        }

        // Parse attributes to see whether the caller asked for a
        // specific family by name. NLM_F_DUMP omits the name and
        // expects all families back — we only have the controller.
        let attrs_start = size_of::<NlMsgHdr>() + size_of::<GenlMsgHdr>();
        let want_name = parse_genl_family_name(&request[attrs_start..]);

        let target_is_ctrl = match want_name.as_deref() {
            None => true, // dump
            Some(name) => name == "nlctrl",
        };

        if !target_is_ctrl {
            push_nlmsg_error(&mut response, request, pid, -libc_ENOENT);
            return Ok(response);
        }
        let is_dump = want_name.is_none();
        push_ctrl_family(&mut response, header.seq, pid, is_dump);
        if is_dump {
            push_done_message(&mut response, header.seq, pid);
        }
        Ok(response)
    }

    fn build_route_response(&self, request: &[u8]) -> Option<Vec<u8>> {
        let pid = self.local_pid();
        if request.len() < size_of::<NlMsgHdr>() {
            return None;
        }

        // SAFETY: The fixed-width integer header is inside the checked slice;
        // read_unaligned permits the request buffer's byte alignment.
        let header = unsafe { request.as_ptr().cast::<NlMsgHdr>().read_unaligned() };
        let message_len = header.len as usize;
        if message_len < size_of::<NlMsgHdr>() || message_len > request.len() {
            return None;
        }
        let mut response = Vec::new();
        match header.ty {
            RTM_GETLINK => {
                let filter = parse_link_filter(request);
                let mut matched = false;
                for link in link_infos(&self.network) {
                    if !filter.matches(&link) {
                        continue;
                    }
                    matched = true;
                    push_link_message(&mut response, header.seq, pid, &link);
                }
                if !matched && !is_dump_request(header.flags) && filter.has_selector() {
                    push_nlmsg_error_from_ax(
                        &mut response,
                        request,
                        pid,
                        StarryError::NoSuchDevice,
                    );
                    return Some(response);
                }
            }
            RTM_GETADDR => {
                let payload = &request[size_of::<NlMsgHdr>()..message_len];
                let filter = parse_addr_filter(payload);
                for addr in addr_infos(&self.network) {
                    if !filter.matches(&addr) {
                        continue;
                    }
                    push_addr_message(&mut response, header.seq, pid, &addr);
                }
                if matches!(filter.family, AF_UNSPEC | AF_INET6) && filter.label.is_none() {
                    if let Err(err) = ipv6::addresses(
                        &self.network,
                        &header,
                        payload,
                        filter.index,
                        pid,
                        &mut response,
                    ) {
                        push_nlmsg_error_from_ax(&mut response, request, pid, err);
                        return Some(response);
                    }
                    if filter.family == AF_INET6 && !is_dump_request(header.flags) {
                        return Some(response);
                    }
                }
                if response.is_empty() && !is_dump_request(header.flags) && filter.has_selector() {
                    push_nlmsg_error_from_ax(
                        &mut response,
                        request,
                        pid,
                        StarryError::NoSuchDevice,
                    );
                    return Some(response);
                }
            }
            RTM_GETROUTE => {
                let payload = &request[size_of::<NlMsgHdr>()..message_len];
                if let Err(err) = get_routes(&self.network, &header, payload, pid, &mut response) {
                    push_nlmsg_error_from_ax(&mut response, request, pid, err);
                    return Some(response);
                }
                if !is_dump_request(header.flags) {
                    return Some(response);
                }
            }
            RTM_NEWLINK | RTM_SETLINK | RTM_DELLINK | RTM_NEWROUTE | RTM_DELROUTE => {
                let payload = &request[size_of::<NlMsgHdr>()..message_len];
                let result = if header.ty == RTM_DELLINK && header.flags & NLM_F_REQUEST == 0 {
                    // A notification can request an ACK but cannot delete a link.
                    Ok(())
                } else if matches!(header.ty, RTM_NEWLINK | RTM_SETLINK | RTM_DELLINK) {
                    update_link(&self.network, header.ty, payload)
                } else {
                    update_route(&self.network, header.ty, payload)
                };
                if header.ty == RTM_DELLINK && result.is_ok() && header.flags & NLM_F_ACK == 0 {
                    return None;
                }
                let error = result.err().map_or(0, |e| -e.linux_errno().into_raw());
                push_nlmsg_error(&mut response, request, pid, error);
                return Some(response);
            }
            RTM_NEWADDR | RTM_DELADDR => {
                let payload = &request[size_of::<NlMsgHdr>()..message_len];
                let error = match update_address(&self.network, header.ty, payload) {
                    Ok(()) => 0,
                    // Linux reports EADDRNOTAVAIL when the requested address
                    // is not assigned; ax-net uses NotFound for that internal
                    // state so translate it explicitly for iproute2.
                    Err(
                        StarryError::NotFound
                        | StarryError::Net(ax_net_runtime::NetError::NotFound),
                    ) if header.ty == RTM_DELADDR => -Errno::EADDRNOTAVAIL.into_raw(),
                    Err(err) => -err.linux_errno().into_raw(),
                };
                push_nlmsg_error(&mut response, request, pid, error);
                return Some(response);
            }
            _ => {
                push_nlmsg_error(&mut response, request, pid, -libc_EOPNOTSUPP);
                return Some(response);
            }
        }
        push_done_message(&mut response, header.seq, pid);
        Some(response)
    }

    /// Drain at most one queued message into `dst`.  Returns `WouldBlock`
    /// when the queue is empty.
    ///
    /// `peek` (MSG_PEEK): copy the front message into `dst` without removing it
    /// from the queue, so a following non-peek recv reads the same message.
    /// glibc/musl `getifaddrs()` and dnsmasq size their buffer with a
    /// `MSG_PEEK|MSG_TRUNC` recv first, then read for real; popping on peek
    /// loses the dump and the second recv blocks forever (startup stall).
    ///
    /// `truncate` (MSG_TRUNC): netlink datagrams are not coalesced, so a short
    /// buffer drops the tail. Linux returns the *real* datagram length (not the
    /// copied length) so the caller can resize and retry.
    fn read_one(&self, dst: &mut IoDst, peek: bool, truncate: bool) -> StarryResult<NetlinkRead> {
        let msg = {
            let mut queue = self.queue.lock();
            if peek {
                let Some(msg) = queue.front() else {
                    return Err(StarryError::WouldBlock);
                };
                msg.clone()
            } else {
                let Some(msg) = queue.pop_front() else {
                    return Err(StarryError::WouldBlock);
                };
                msg
            }
        };
        // Cap at the message length; netlink datagrams are not coalesced.
        let full = msg.payload.len();
        let copied = dst.write(&msg.payload)?;
        Ok(NetlinkRead {
            len: if truncate { full } else { copied },
            truncated: full > copied,
            source: sockaddr_nl {
                nl_family: AF_NETLINK as _,
                nl_pad: 0,
                nl_pid: msg.port,
                nl_groups: msg.groups,
            },
            credentials: msg.credentials,
        })
    }
}

/// Push `payload` onto every netlink socket that matches
/// `protocol` and has any of the bits in `group_mask` set in its
/// subscribed-groups bitmask.  Kernel-side broadcast entry point — call
/// this from uevent emission / rtnetlink event generators.
///
/// Silently drops the payload for any socket whose queue is full (same
/// as Linux: the kernel buffer is bounded and consumers that don't drain
/// fast enough lose events, not the producer).
#[allow(dead_code)]
pub fn broadcast(protocol: u32, group_mask: u32, payload: &[u8]) {
    let datagram = NetlinkDatagram {
        payload: Arc::from(payload),
        groups: group_mask,
        port: 0,
        credentials: None,
    };
    let mut sockets = NETLINK_SOCKETS.lock();
    sockets.retain(|weak| weak.strong_count() > 0);
    for weak in sockets.iter() {
        let Some(sock) = weak.upgrade() else { continue };
        if sock.protocol != protocol
            || (protocol == NETLINK_KOBJECT_UEVENT && !sock.network.is_root())
        {
            continue;
        }
        let state = sock.state.lock();
        if state.addr.is_none() {
            continue;
        }
        let subscribed = state.memberships.unwrap_or_default();
        drop(state);
        if group_mask != 0 && subscribed & u64::from(group_mask) == 0 {
            continue;
        }
        sock.enqueue(datagram.clone());
    }
}

impl NetlinkSocket {
    /// Sends an explicitly addressed uevent datagram to peers in this socket's network namespace.
    pub fn send_to(
        self: &Arc<Self>,
        src: &mut IoSrc,
        destination: sockaddr_nl,
    ) -> StarryResult<usize> {
        if self.protocol != NETLINK_KOBJECT_UEVENT {
            return self.write(src);
        }
        let task = current_user_task();
        let thread = task.as_thread();
        if destination.nl_groups == 0 && destination.nl_pid == 0 {
            return self.write(src);
        }
        if !thread
            .cred()
            .has_cap_in(&self.network.owner(), CAP_NET_ADMIN)
        {
            return Err(StarryError::OperationNotPermitted);
        }
        let size = src.remaining();
        if size == 0 {
            return Err(Errno::ENODATA.into());
        }
        if size > 64 * 1024 {
            return Err(Errno::EMSGSIZE.into());
        }
        self.bind_address(
            sockaddr_nl {
                nl_family: AF_NETLINK as _,
                nl_pad: 0,
                nl_pid: 0,
                nl_groups: 0,
            },
            true,
        )?;
        let port = self.local_addr().nl_pid;
        let mut payload = vec![0; size];
        let copied = src.read(&mut payload)?;
        payload.truncate(copied);
        let groups = if destination.nl_groups == 0 {
            0
        } else {
            1 << destination.nl_groups.trailing_zeros()
        };
        let datagram = NetlinkDatagram {
            payload: payload.into(),
            groups,
            port,
            credentials: Some(Socket::current_unix_credentials()),
        };
        let sockets = NETLINK_SOCKETS.lock();
        let mut found_unicast = false;
        for socket in sockets.iter().filter_map(Weak::upgrade) {
            if socket.protocol != self.protocol || !socket.network.same_namespace(&self.network) {
                continue;
            }
            let address = socket.local_addr();
            let unicast = destination.nl_pid != 0 && address.nl_pid == destination.nl_pid;
            let multicast = address.nl_pid != port
                && address.nl_pid != destination.nl_pid
                && address.nl_groups & groups != 0;
            if unicast || multicast {
                socket.enqueue(datagram.clone());
            }
            found_unicast |= unicast;
        }
        if destination.nl_pid != 0 && !found_unicast {
            return Err(Errno::ECONNREFUSED.into());
        }
        Ok(copied)
    }

    /// Flag-aware receive used by `recvmsg`/`recvfrom`. Honors MSG_PEEK (do not
    /// consume), MSG_TRUNC (return full datagram length), and MSG_DONTWAIT
    /// (per-call non-blocking).
    pub fn recv(
        &self,
        dst: &mut IoDst,
        peek: bool,
        truncate: bool,
        dontwait: bool,
    ) -> StarryResult<NetlinkRead> {
        let non_blocking = self.nonblocking() || dontwait;
        let task = current_user_task();
        block_on_user(
            &task,
            poll_io(self, IoEvents::IN, non_blocking, || {
                self.read_one(dst, peek, truncate)
            }),
        )
        .into_result()?
    }
}

impl FileLike for NetlinkSocket {
    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(SOCKFS_MAGIC))
    }

    fn validate_write_access(&self) -> StarryResult {
        Ok(())
    }

    fn ioctl(
        &self,
        current: &crate::task::UserTaskRef,
        cmd: u32,
        arg: usize,
    ) -> crate::StarryResult<usize> {
        // Device ioctls (SIOCGIF*) are family-agnostic in Linux sock_ioctl, so a
        // netlink socket answers them too rather than returning ENOTTY.
        if let Some(result) = crate::file::net::device_ioctl(&self.network, current, cmd, arg) {
            return result;
        }
        Err(StarryError::NotATty)
    }

    fn read(&self, dst: &mut IoDst) -> crate::StarryResult<usize> {
        let task = current_user_task();
        block_on_user(
            &task,
            poll_io(self, IoEvents::IN, self.nonblocking(), || {
                self.read_one(dst, false, false)
            }),
        )
        .into_result()?
        .map(|message| message.len)
    }

    fn write(&self, src: &mut IoSrc) -> StarryResult<usize> {
        let size = src.remaining().min(64 * 1024);
        let mut request = vec![0; size];
        let total = src.read(&mut request)?;
        request.truncate(total);

        let response = match self.protocol {
            NETLINK_ROUTE => self.build_route_response(&request),
            NETLINK_GENERIC => Some(self.build_genl_response(&request)?),
            _ => None,
        };
        if let Some(response) = response {
            self.deliver_datagram(response);
        }
        Ok(total)
    }

    fn stat(&self) -> StarryResult<crate::file::Kstat> {
        Ok(crate::file::Kstat {
            ino: self.inode,
            mode: S_IFSOCK | 0o777,
            blksize: 4096,
            ..Default::default()
        })
    }

    fn inode_key(&self) -> Option<InodeKey> {
        Some(InodeKey::Socket(self.inode))
    }

    fn nonblocking(&self) -> bool {
        self.non_blocking.load(Ordering::Acquire)
    }

    fn set_nonblocking(&self, non_blocking: bool) -> StarryResult {
        self.non_blocking.store(non_blocking, Ordering::Release);
        Ok(())
    }

    fn path(&self) -> Cow<'_, str> {
        format!("socket:[{}]", self.inode).into()
    }

    fn open_flags(&self) -> u32 {
        O_RDWR
    }
}

impl Pollable for NetlinkSocket {
    fn poll(&self) -> IoEvents {
        let mut events = IoEvents::empty();
        events.set(IoEvents::IN, !self.queue.lock().is_empty());
        events.insert(IoEvents::OUT);
        events
    }

    unsafe fn register_shared(
        &self,
        sink: &mut dyn axpoll::SharedRegistrationSink,
        events: IoEvents,
    ) {
        if events.contains(IoEvents::IN) {
            unsafe { sink.register_shared(&self.poll_rx, IoEvents::IN) };
        }
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn axpoll::ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        if events.contains(IoEvents::IN) {
            unsafe { sink.register_exclusive(&self.poll_rx, IoEvents::IN) };
        }
    }
}

fn link_infos(network: &NetNamespaceView) -> impl Iterator<Item = LinkInfo> + '_ {
    network.interfaces().map(|info| LinkInfo {
        index: info.id.get() as i32,
        name: info.name,
        ty: link::hardware_type(info.kind),
        flags: link::device_flags(info.flags),
        mtu: info.mtu as u32,
        qlen: 1000,
        qdisc: match info.kind {
            InterfaceKind::Loopback => "noqueue",
            InterfaceKind::Ethernet | InterfaceKind::Tun | InterfaceKind::Tap => "mq",
        },
        operstate: if info.flags.contains(InterfaceFlags::RUNNING) {
            IF_OPER_UP
        } else {
            IF_OPER_UNKNOWN
        },
        link_addresses: (info.kind != InterfaceKind::Tun).then(|| {
            let broadcast = if matches!(info.kind, InterfaceKind::Ethernet | InterfaceKind::Tap) {
                [0xff; 6]
            } else {
                [0; 6]
            };
            (info.mac.map_or([0; 6], |mac| mac.0), broadcast)
        }),
    })
}

fn addr_infos(network: &NetNamespaceView) -> impl Iterator<Item = AddrInfo> + '_ {
    network.interfaces().filter_map(|info| {
        let ipv4 = info.ipv4?;
        let local = ipv4.address.address().octets();
        let broadcast = matches!(info.kind, InterfaceKind::Ethernet | InterfaceKind::Tap)
            .then(|| net::ipv4_broadcast(ipv4));
        Some(AddrInfo {
            index: info.id.get(),
            label: info.name,
            prefix_len: ipv4.address.prefix_len(),
            scope: match info.kind {
                InterfaceKind::Loopback => RT_SCOPE_HOST,
                InterfaceKind::Ethernet | InterfaceKind::Tun | InterfaceKind::Tap => {
                    RT_SCOPE_UNIVERSE
                }
            },
            local,
            broadcast,
        })
    })
}

fn push_link_message(out: &mut Vec<u8>, seq: u32, pid: u32, link: &LinkInfo) {
    let mut body = Vec::new();
    push_struct(
        &mut body,
        &IfInfoMsg {
            family: 0,
            pad: 0,
            ty: link.ty,
            index: link.index,
            flags: link.flags,
            change: 0,
        },
    );
    push_attr_string(&mut body, IFLA_IFNAME, &link.name);
    if let Some((address, broadcast)) = &link.link_addresses {
        push_attr(&mut body, IFLA_ADDRESS, address);
        push_attr(&mut body, IFLA_BROADCAST, broadcast);
    }
    push_attr(&mut body, IFLA_MTU, &link.mtu.to_ne_bytes());
    push_attr_string(&mut body, IFLA_QDISC, link.qdisc);
    push_attr(&mut body, IFLA_TXQLEN, &link.qlen.to_ne_bytes());
    push_attr(&mut body, IFLA_OPERSTATE, &[link.operstate]);

    push_nl_message(out, RTM_NEWLINK, NLM_F_MULTI, seq, pid, &body);
}

fn push_addr_message(out: &mut Vec<u8>, seq: u32, pid: u32, addr: &AddrInfo) {
    let mut body = Vec::new();
    push_struct(
        &mut body,
        &IfAddrMsg {
            family: AF_INET,
            prefix_len: addr.prefix_len,
            flags: 0,
            scope: addr.scope,
            index: addr.index,
        },
    );
    push_attr(&mut body, IFA_ADDRESS, &addr.local);
    push_attr(&mut body, IFA_LOCAL, &addr.local);
    push_attr_string(&mut body, IFA_LABEL, &addr.label);
    if let Some(broadcast) = addr.broadcast {
        push_attr(&mut body, IFA_BROADCAST, &broadcast);
    }

    push_nl_message(out, RTM_NEWADDR, NLM_F_MULTI, seq, pid, &body);
}

fn push_ip_attr(body: &mut Vec<u8>, ty: u16, address: IpAddr) {
    match address {
        IpAddr::V4(ip) => push_attr(body, ty, &ip.octets()),
        IpAddr::V6(ip) => push_attr(body, ty, &ip.octets()),
    }
}

fn push_route(out: &mut Vec<u8>, header: &NlMsgHdr, pid: u32, route: &RouteInfo, uid: Option<u32>) {
    let dump = is_dump_request(header.flags);
    let (family, destination) = match route.filter {
        IpCidr::Ipv4(cidr) => (AF_INET, IpAddr::V4(cidr.address())),
        IpCidr::Ipv6(ip, _) => (AF_INET6, IpAddr::V6(ip)),
    };
    let local = route.interface_id == InterfaceId::LOOPBACK;
    let dst_len = route.filter.prefix_len();
    let scope = if local {
        RT_SCOPE_HOST
    } else if dump && family == AF_INET && route.via.is_none() {
        RT_SCOPE_LINK
    } else {
        RT_SCOPE_UNIVERSE
    };
    let mut body = Vec::new();
    push_struct(
        &mut body,
        &RtMsg {
            family,
            dst_len,
            src_len: 0,
            tos: 0,
            table: if local { RT_TABLE_LOCAL } else { RT_TABLE_MAIN },
            protocol: if local {
                RTPROT_KERNEL
            } else if !dump && family == AF_INET {
                0
            } else {
                RTPROT_BOOT
            },
            scope,
            ty: if local { RTN_LOCAL } else { RTN_UNICAST },
            flags: if !dump && family == AF_INET {
                RTM_F_CLONED
            } else {
                0
            },
        },
    );
    if dst_len != 0 {
        push_ip_attr(&mut body, RTA_DST, destination);
    }
    if let Some(gateway) = route.via {
        push_ip_attr(&mut body, RTA_GATEWAY, gateway);
    }
    push_attr(&mut body, RTA_OIF, &route.interface_id.get().to_ne_bytes());
    if dump || family == AF_INET6 {
        push_attr(&mut body, RTA_PRIORITY, &route.metric.to_ne_bytes());
    }
    if !route.source.is_unspecified() {
        push_ip_attr(&mut body, RTA_PREFSRC, route.source);
    }
    if let Some(uid) = uid {
        push_attr(&mut body, RTA_UID, &uid.to_ne_bytes());
    }
    push_nl_message(
        out,
        RTM_NEWROUTE,
        if dump { NLM_F_MULTI } else { 0 },
        header.seq,
        pid,
        &body,
    );
}

fn get_routes(
    network: &NetNamespaceView,
    header: &NlMsgHdr,
    payload: &[u8],
    pid: u32,
    out: &mut Vec<u8>,
) -> StarryResult {
    if is_dump_request(header.flags) {
        // Legacy dumps may carry only rtgenmsg. Table and attribute filters
        // require NETLINK_GET_STRICT_CHK, which is not exposed here.
        let &family = payload.first().ok_or(StarryError::InvalidInput)?;
        if let Ok((route, _)) = route_header(payload)
            && route.flags & RTM_F_PREFIX != 0
        {
            return Ok(());
        }
        for route in network.runtime().routes() {
            if matches!(
                (family, route.filter),
                (AF_UNSPEC, _) | (AF_INET, IpCidr::Ipv4(_)) | (AF_INET6, IpCidr::Ipv6(..))
            ) {
                push_route(out, header, pid, &route, None);
            }
        }
        return Ok(());
    }
    let (route, attrs) = route_header(payload)?;
    let host_len = match route.family {
        AF_INET => 32,
        AF_INET6 => 128,
        _ => return Err(Errno::EAFNOSUPPORT.into()),
    };
    if route.dst_len != 0 && route.dst_len != host_len {
        return Err(StarryError::InvalidInput);
    }
    if route.src_len != 0
        || route.tos != 0
        || route.table != 0
        || route.protocol != 0
        || route.scope != 0
        || route.ty != 0
        || route.flags & !RTM_F_LOOKUP_TABLE != 0
    {
        return Err(StarryError::OperationNotSupported);
    }
    let mut dst = None;
    let mut output = None;
    let mut uid = None;
    attributes(attrs, |ty, data| {
        match ty {
            RTA_DST => {
                dst = Some(if route.family == AF_INET {
                    IpAddr::from(value::<4>(data)?)
                } else {
                    IpAddr::from(value::<16>(data)?)
                })
            }
            RTA_OIF => output = Some(InterfaceId::new(u32::from_ne_bytes(value(data)?))),
            // The namespace has one routing table and no UID-specific rules.
            RTA_UID => uid = Some(u32::from_ne_bytes(value(data)?)),
            _ => return Err(StarryError::OperationNotSupported),
        }
        Ok(())
    })?;
    let route = network
        .runtime()
        .lookup_route(dst.ok_or(StarryError::InvalidInput)?, output)?;
    push_route(out, header, pid, &route, uid);
    Ok(())
}

fn push_ctrl_family(out: &mut Vec<u8>, seq: u32, pid: u32, multi: bool) {
    let mut payload = Vec::new();
    push_struct(
        &mut payload,
        &GenlMsgHdr {
            cmd: CTRL_CMD_NEWFAMILY,
            version: CTRL_VERSION as u8,
            reserved: 0,
        },
    );
    push_attr(
        &mut payload,
        CTRL_ATTR_FAMILY_ID,
        &GENL_ID_CTRL.to_ne_bytes(),
    );
    push_attr_string(&mut payload, CTRL_ATTR_FAMILY_NAME, "nlctrl");
    push_attr(&mut payload, CTRL_ATTR_VERSION, &CTRL_VERSION.to_ne_bytes());
    push_attr(&mut payload, CTRL_ATTR_HDRSIZE, &0u32.to_ne_bytes());
    push_attr(
        &mut payload,
        CTRL_ATTR_MAXATTR,
        &CTRL_MAX_ATTR.to_ne_bytes(),
    );

    let flags = if multi { NLM_F_MULTI } else { 0 };
    push_nl_message(out, GENL_ID_CTRL, flags, seq, pid, &payload);
}

/// Emit a `NLMSG_ERROR` whose payload echoes the entire original
/// request — `i32 error` followed by the request bytes. Linux's
/// `struct nlmsgerr { int error; struct nlmsghdr msg; }` is followed
/// by the request payload, and libnl `nl_recvmsgs` walks the inner
/// nlmsghdr's `nlmsg_len` to find the end of the error frame. Echoing
/// only the header would leave the inner `nlmsg_len` pointing past
/// the bytes actually written and trip libnl's parser.
fn push_nlmsg_error(out: &mut Vec<u8>, request_bytes: &[u8], pid: u32, error: i32) {
    let header = unsafe { request_bytes.as_ptr().cast::<NlMsgHdr>().read_unaligned() };
    let req_len = (header.len as usize).min(request_bytes.len());
    let mut payload = Vec::with_capacity(size_of::<i32>() + req_len);
    payload.extend_from_slice(&error.to_ne_bytes());
    payload.extend_from_slice(&request_bytes[..req_len]);
    push_nl_message(out, NLMSG_ERROR, 0, header.seq, pid, &payload);
}

fn push_nlmsg_error_from_ax(out: &mut Vec<u8>, request_bytes: &[u8], pid: u32, err: StarryError) {
    push_nlmsg_error(out, request_bytes, pid, -err.linux_errno().into_raw());
}

fn update_link(network: &NetNamespaceView, ty: u16, payload: &[u8]) -> StarryResult {
    net::require_net_admin(network, &current_user_task())?;
    let (header, attrs) = payload
        .split_at_checked(size_of::<IfInfoMsg>())
        .ok_or(StarryError::InvalidInput)?;
    // SAFETY: the checked header consists only of integer fields.
    let link = unsafe { header.as_ptr().cast::<IfInfoMsg>().read_unaligned() };
    let name = if ty == RTM_DELLINK {
        let mut name = None;
        attributes(attrs, |attr, data| {
            match attr {
                IFLA_IFNAME => {
                    if data.is_empty() || data.strip_suffix(&[0]).unwrap_or(data).len() >= 16 {
                        return Err(StarryError::InvalidInput);
                    }
                    let bytes = data.split(|b| *b == 0).next().unwrap_or_default();
                    name = Some(String::from(
                        core::str::from_utf8(bytes).map_err(|_| StarryError::InvalidInput)?,
                    ));
                }
                IFLA_LINKINFO => {}
                // Never interpret an unsupported namespace selector locally.
                _ => return Err(StarryError::OperationNotSupported),
            }
            Ok(())
        })?;
        if link.index <= 0 && name.is_none() {
            return Err(StarryError::InvalidInput);
        }
        name
    } else {
        parse_string_attr(attrs, IFLA_IFNAME)
    };
    let gate = network.tun_control();
    let _control = gate.lock();
    let info = if link.index > 0 {
        network.interface_by_id(InterfaceId::new(link.index as u32))
    } else {
        name.as_deref()
            .and_then(|name| network.interface_by_name(name))
    }
    .ok_or(StarryError::NoSuchDevice)?;
    let runtime = network.runtime();
    if ty == RTM_DELLINK {
        let shared = runtime
            .tun_shared_by_id(info.id)
            .ok_or(StarryError::OperationNotSupported)?;
        runtime.destroy_tun(&shared)?;
        return Ok(());
    }
    let mtu = parse_ipv4_attr(attrs, IFLA_MTU).map(u32::from_ne_bytes);
    if link.change & !1 != 0 {
        return Err(StarryError::OperationNotSupported);
    }
    if let Some(name) = name.filter(|name| *name != info.name) {
        runtime.rename_tun(info.id, &name)?;
    } else if mtu.is_none() && link.change == 0 && link.flags == 0 {
        return Err(StarryError::OperationNotSupported);
    }
    if let Some(mtu) = mtu {
        runtime.set_interface_mtu(info.id, mtu as usize)?;
    }
    if link.change & 1 != 0 || link.flags != 0 {
        runtime.set_interface_up(info.id, link.flags & 1 != 0)?;
    }
    Ok(())
}

fn route_header(payload: &[u8]) -> StarryResult<(RtMsg, &[u8])> {
    let (header, attrs) = payload
        .split_at_checked(size_of::<RtMsg>())
        .ok_or(StarryError::InvalidInput)?;
    // SAFETY: the checked header consists only of integer fields.
    let route = unsafe { header.as_ptr().cast::<RtMsg>().read_unaligned() };
    Ok((route, attrs))
}

fn update_route(network: &NetNamespaceView, ty: u16, payload: &[u8]) -> StarryResult {
    net::require_net_admin(network, &current_user_task())?;
    let (route, attrs) = route_header(payload)?;
    if !matches!(route.family, AF_INET | AF_INET6) {
        return Err(Errno::EAFNOSUPPORT.into());
    }
    if !matches!(route.table, 0 | RT_TABLE_MAIN)
        || !matches!(route.ty, 0 | RTN_UNICAST)
        || route.src_len != 0
        || route.tos != 0
    {
        return Err(StarryError::OperationNotSupported);
    }
    if route.family == AF_INET6 {
        return ipv6::update_route(network, ty, route, attrs);
    }
    let dst = match parse_ipv4_attr(attrs, RTA_DST) {
        Some(bytes) => Ipv4Addr::from(bytes),
        None if route.dst_len == 0 => Ipv4Addr::UNSPECIFIED,
        None => return Err(StarryError::InvalidInput),
    };
    if route.dst_len > 32
        || dst.to_bits() & u32::MAX.checked_shr(route.dst_len as u32).unwrap_or(0) != 0
    {
        return Err(StarryError::InvalidInput);
    }
    let gateway = parse_ipv4_attr(attrs, RTA_GATEWAY).map(Ipv4Addr::from);
    let id = parse_ipv4_attr(attrs, RTA_OIF)
        .map(u32::from_ne_bytes)
        .map(InterfaceId::new)
        .ok_or(StarryError::NoSuchDevice)?;
    let runtime = network.runtime();
    if ty == RTM_NEWROUTE {
        runtime.add_route(id, dst, route.dst_len, gateway)?;
    } else {
        runtime
            .del_route(id, dst, route.dst_len, gateway)
            .map_err(|err| match err {
                ax_net_runtime::NetError::NotFound => StarryError::from(Errno::ESRCH),
                err => err.into(),
            })?;
    }
    Ok(())
}

fn update_address(network: &NetNamespaceView, ty: u16, payload: &[u8]) -> StarryResult {
    net::require_net_admin(network, &current_user_task())?;
    let (addr, attrs) = parse_address(payload).ok_or(StarryError::InvalidInput)?;
    if addr.family == AF_INET6 {
        return ipv6::update_address(network, ty, addr, attrs);
    }
    if addr.family != AF_INET {
        return Err(StarryError::from(Errno::EAFNOSUPPORT));
    }

    let local = parse_ipv4_attr(attrs, IFA_LOCAL)
        .or_else(|| parse_ipv4_attr(attrs, IFA_ADDRESS))
        .ok_or(StarryError::InvalidInput)?;
    let id = InterfaceId::new(addr.index);
    let runtime = network.runtime();
    if ty == RTM_NEWADDR {
        runtime.set_interface_ipv4(id, Ipv4Addr::from(local), addr.prefix_len)?;
    } else {
        runtime.remove_interface_ipv4(id, Ipv4Addr::from(local), addr.prefix_len)?;
    }
    Ok(())
}

fn parse_ipv4_attr(mut buf: &[u8], ty: u16) -> Option<[u8; 4]> {
    while buf.len() >= size_of::<RtAttr>() {
        let attr = unsafe { buf.as_ptr().cast::<RtAttr>().read_unaligned() };
        let len = attr.len as usize;
        if len < size_of::<RtAttr>() || len > buf.len() {
            return None;
        }
        if attr.ty == ty {
            let payload = &buf[size_of::<RtAttr>()..len];
            return (payload.len() >= 4)
                .then(|| payload[..4].try_into().ok())
                .flatten();
        }
        let aligned = (len + 3) & !3;
        if aligned > buf.len() {
            return None;
        }
        buf = &buf[aligned..];
    }
    None
}

fn parse_address(payload: &[u8]) -> Option<(IfAddrMsg, &[u8])> {
    let (address, attrs) = payload.split_at_checked(size_of::<IfAddrMsg>())?;
    // SAFETY: The split above covers all integer fields, regardless of alignment.
    let addr = unsafe { address.as_ptr().cast::<IfAddrMsg>().read_unaligned() };
    Some((addr, attrs))
}

fn parse_addr_filter(payload: &[u8]) -> AddrFilter {
    let Some((info, attrs)) = parse_address(payload) else {
        return AddrFilter {
            family: payload.first().copied().unwrap_or(AF_UNSPEC),
            ..AddrFilter::default()
        };
    };
    AddrFilter {
        family: info.family,
        index: (info.index > 0).then_some(info.index),
        label: parse_string_attr(attrs, IFA_LABEL),
    }
}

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

fn parse_link_filter(request: &[u8]) -> LinkFilter {
    if request.len() < size_of::<NlMsgHdr>() + size_of::<IfInfoMsg>() {
        return LinkFilter::default();
    }
    let header = unsafe { request.as_ptr().cast::<NlMsgHdr>().read_unaligned() };
    let msg_len = (header.len as usize).min(request.len());
    if msg_len < size_of::<NlMsgHdr>() + size_of::<IfInfoMsg>() {
        return LinkFilter::default();
    }
    let info = unsafe {
        request
            .as_ptr()
            .add(size_of::<NlMsgHdr>())
            .cast::<IfInfoMsg>()
            .read_unaligned()
    };
    let attrs = &request[size_of::<NlMsgHdr>() + size_of::<IfInfoMsg>()..msg_len];
    LinkFilter {
        index: (info.index > 0).then_some(info.index),
        name: parse_string_attr(attrs, IFLA_IFNAME),
    }
}

fn parse_string_attr(mut buf: &[u8], ty: u16) -> Option<String> {
    while buf.len() >= size_of::<RtAttr>() {
        let attr = unsafe { buf.as_ptr().cast::<RtAttr>().read_unaligned() };
        let len = attr.len as usize;
        if len < size_of::<RtAttr>() || len > buf.len() {
            return None;
        }
        if attr.ty == ty {
            let payload = &buf[size_of::<RtAttr>()..len];
            let end = payload
                .iter()
                .position(|&byte| byte == 0)
                .unwrap_or(payload.len());
            return core::str::from_utf8(&payload[..end]).ok().map(String::from);
        }
        let aligned = (len + 3) & !3;
        if aligned > buf.len() {
            return None;
        }
        buf = &buf[aligned..];
    }
    None
}

fn is_dump_request(flags: u16) -> bool {
    flags & NLM_F_DUMP == NLM_F_DUMP
}

/// Walk the attribute stream after a `genlmsghdr` and return the
/// payload of the first `CTRL_ATTR_FAMILY_NAME` attribute, with the
/// trailing NUL stripped. Returns `None` when no name attribute is
/// present (e.g. a `NLM_F_DUMP` request).
fn parse_genl_family_name(mut buf: &[u8]) -> Option<alloc::string::String> {
    while buf.len() >= size_of::<RtAttr>() {
        let attr = unsafe { buf.as_ptr().cast::<RtAttr>().read_unaligned() };
        let len = attr.len as usize;
        if len < size_of::<RtAttr>() || len > buf.len() {
            return None;
        }
        if attr.ty == CTRL_ATTR_FAMILY_NAME {
            let payload = &buf[size_of::<RtAttr>()..len];
            let nul = payload
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(payload.len());
            let limited = &payload[..nul.min(GENL_NAMSIZ - 1)];
            return core::str::from_utf8(limited)
                .ok()
                .map(alloc::string::String::from);
        }
        let aligned = (len + 3) & !3;
        if aligned > buf.len() {
            return None;
        }
        buf = &buf[aligned..];
    }
    None
}

fn push_done_message(out: &mut Vec<u8>, seq: u32, pid: u32) {
    push_nl_message(out, NLMSG_DONE, NLM_F_MULTI, seq, pid, &0i32.to_ne_bytes());
}

/// Append one netlink message followed by the padding that ends it.
///
/// `nlmsg_len` carries the unpadded size, but the datagram itself has to reach
/// the next `NLMSG_ALIGNTO` boundary. Readers advance with `NLMSG_NEXT`, which
/// subtracts the *aligned* length from a byte count that `NLMSG_OK` validates
/// against the *unaligned* one; a message that ends mid-word therefore drives
/// that count below zero, and every reader holding it in an unsigned variable
/// then walks past the end of its receive buffer. Linux reserves the same
/// padding in `__nlmsg_put()` (include/linux/netlink.h), where `skb_put` takes
/// `NLMSG_ALIGN(size)` while the header stores the unaligned `size`.
fn push_nl_message(out: &mut Vec<u8>, ty: u16, flags: u16, seq: u32, pid: u32, payload: &[u8]) {
    push_nl_header(out, ty, flags, seq, pid, payload.len());
    out.extend_from_slice(payload);
    pad_to_align4(out);
}

fn push_nl_header(out: &mut Vec<u8>, ty: u16, flags: u16, seq: u32, pid: u32, payload_len: usize) {
    push_struct(
        out,
        &NlMsgHdr {
            len: (size_of::<NlMsgHdr>() + payload_len) as u32,
            ty,
            flags,
            seq,
            pid,
        },
    );
}

fn push_attr_string(out: &mut Vec<u8>, ty: u16, value: &str) {
    let mut data = String::from(value).into_bytes();
    data.push(0);
    push_attr(out, ty, &data);
}

fn push_attr(out: &mut Vec<u8>, ty: u16, payload: &[u8]) {
    let len = size_of::<RtAttr>() + payload.len();
    push_struct(
        out,
        &RtAttr {
            len: len as u16,
            ty,
        },
    );
    out.extend_from_slice(payload);
    pad_to_align4(out);
}

fn push_struct<T>(out: &mut Vec<u8>, value: &T) {
    out.extend_from_slice(unsafe { as_bytes(value) });
}

unsafe fn as_bytes<T>(value: &T) -> &[u8] {
    unsafe { core::slice::from_raw_parts(value as *const T as *const u8, size_of::<T>()) }
}

fn pad_to_align4(out: &mut Vec<u8>) {
    let aligned = (out.len() + 3) & !3;
    out.resize(aligned, 0);
}
