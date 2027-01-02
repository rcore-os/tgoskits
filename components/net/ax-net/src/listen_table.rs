//! TCP listen table and accept backlog management.
//!
//! smoltcp sockets are connection endpoints, so ax-net keeps a listener table
//! that maps bound listen endpoints to pending child sockets. Incoming TCP
//! packets create per-connection smoltcp sockets, queue them for accept(), and
//! wake the listener when a child becomes ready.
//!
//! # Why Not One smoltcp Listener Socket
//!
//! The public TCP listen socket is a stable userspace object, but smoltcp needs
//! an actual TCP socket to advance each handshake. This table bridges that
//! mismatch: the listener owns an accept queue, while each pending flow owns a
//! child smoltcp socket that can move through SYN-RECEIVED to ESTABLISHED.
//!
//! # Address Semantics
//!
//! Bind conflicts follow Linux-style wildcard behavior. A wildcard listener
//! conflicts with every specific address on the same port, while two distinct
//! specific addresses may share a port. Incoming packets are matched by port and
//! local destination address before a child is created.
//!
//! Listeners that all requested `SO_REUSEPORT` on the same local address form a
//! group and may share one endpoint, mirroring the bind-side reuseport group. A
//! listener that did not request `SO_REUSEPORT` still conflicts with the port.
//!
//! # Lock Ordering
//!
//! Callers that inspect child socket state pass a locked `SocketSet` into this
//! module. The required order is `SOCKET_SET -> listen-table bucket`; this file
//! must never acquire the outer service lock.

use alloc::{collections::VecDeque, sync::Arc, vec, vec::Vec};

use ax_sync::RawSpinLock;
use axpoll::{IoEvents, Source};
use hashbrown::HashMap;
use smoltcp::{
    iface::{SocketHandle, SocketSet},
    socket::tcp::{self, SocketBuffer, State},
    wire::{IpAddress, IpEndpoint, IpListenEndpoint},
};

use crate::{
    NetError, NetResult, SOCKET_SET,
    addr::listen_addrs_conflict,
    consts::{LISTEN_QUEUE_SIZE, TCP_RX_BUF_LEN, TCP_TX_BUF_LEN},
    readiness::{Protocol, ProtocolBinding},
    tcp::ip_options::{TcpIpOptions, TcpIpOptionsSnapshot},
};

struct ListenTableEntryInner {
    /// Local endpoint accepted by this listener.
    listen_endpoint: IpListenEndpoint,
    /// Maximum pending child sockets.
    backlog: usize,
    /// Pending smoltcp child sockets waiting for accept().
    syn_queue: VecDeque<PendingTcp>,
    /// The listener's single live IPv4 option owner.
    ip_options: Arc<TcpIpOptions>,
    /// Wakes accept/poll waiters when child readiness changes.
    accept_poll: Arc<Source>,
    /// Whether this listener joined via `SO_REUSEPORT`, letting several
    /// listeners share the same endpoint.
    reuse_port: bool,
}

/// Child TCP socket transferred from the listen queue to accept().
pub(crate) struct AcceptedTcp {
    /// smoltcp child socket handle.
    pub(crate) handle: SocketHandle,
    /// Local endpoint observed for this connection.
    pub(crate) local_endpoint: IpEndpoint,
    /// Remote endpoint observed for this connection.
    pub(crate) remote_endpoint: IpEndpoint,
    /// Independent option values inherited when this child became ready.
    pub(crate) ip_options: TcpIpOptionsSnapshot,
}

struct PendingTcp {
    _binding: ProtocolBinding,
    handle: SocketHandle,
    local_endpoint: IpEndpoint,
    remote_endpoint: IpEndpoint,
    /// Captured before the first listener option change after readiness.
    ip_options: Option<TcpIpOptionsSnapshot>,
}

impl PendingTcp {
    fn into_accepted(self, current: TcpIpOptionsSnapshot) -> AcceptedTcp {
        AcceptedTcp {
            handle: self.handle,
            local_endpoint: self.local_endpoint,
            remote_endpoint: self.remote_endpoint,
            ip_options: self.ip_options.unwrap_or(current),
        }
    }
}

type ListenTableEntry = Arc<RawSpinLock<Vec<ListenTableEntryInner>>>;

/// Per-port table of active TCP listeners.
pub struct ListenTable {
    tcp: RawSpinLock<HashMap<u16, ListenTableEntry>>,
}

impl ListenTable {
    /// Creates an empty listen table indexed by TCP port.
    pub fn new() -> Self {
        Self {
            tcp: RawSpinLock::new_initialized(HashMap::new()),
        }
    }

    /// Checks whether a listen endpoint can be registered.
    pub fn can_listen(&self, listen_endpoint: IpListenEndpoint) -> bool {
        let Some(entries) = self.listen_entry(listen_endpoint.port) else {
            return true;
        };
        entries
            .lock()
            .iter()
            .all(|entry| !listen_addrs_conflict(entry.listen_endpoint.addr, listen_endpoint.addr))
    }

    /// Registers a listening endpoint and backlog.
    ///
    /// Several `SO_REUSEPORT` listeners may share one endpoint: a new listener
    /// joins an existing group only when it and every colliding owner requested
    /// `SO_REUSEPORT` on the exact same local address, matching the bind-side
    /// group rule. Any other overlap returns `EADDRINUSE`.
    pub(crate) fn listen(
        &self,
        listen_endpoint: IpListenEndpoint,
        backlog: usize,
        reuse_port: bool,
        ip_options: Arc<TcpIpOptions>,
        accept_poll: Arc<Source>,
    ) -> NetResult {
        let port = listen_endpoint.port;
        assert_ne!(port, 0);
        let entries = self.listen_entry_or_create(port);
        let mut entries = entries.lock();
        if entries.iter().any(|entry| {
            listen_addrs_conflict(entry.listen_endpoint.addr, listen_endpoint.addr)
                && !(reuse_port
                    && entry.reuse_port
                    && entry.listen_endpoint.addr == listen_endpoint.addr)
        }) {
            warn!("socket already listening on {}", listen_endpoint);
            return Err(NetError::AddrInUse);
        }
        entries.push(ListenTableEntryInner::new(
            listen_endpoint,
            backlog,
            reuse_port,
            ip_options,
            accept_poll,
        ));
        Ok(())
    }

    /// Removes a listener and destroys any unaccepted child sockets.
    pub fn unlisten(&self, listen_endpoint: IpListenEndpoint, source: &Arc<Source>) {
        debug!("TCP socket unlisten on {}", listen_endpoint);
        let (handles, remove_port) = {
            let Some(entries) = self.listen_entry(listen_endpoint.port) else {
                return;
            };
            let mut entries = entries.lock();
            let Some(idx) = entries
                .iter()
                .position(|entry| Arc::ptr_eq(&entry.accept_poll, source))
            else {
                return;
            };
            let handles = entries.swap_remove(idx).into_handles();
            (handles, entries.is_empty())
        };
        if remove_port {
            self.tcp.lock().remove(&listen_endpoint.port);
        }
        for handle in handles {
            SOCKET_SET.remove(handle);
        }
    }

    fn listen_entry(&self, port: u16) -> Option<ListenTableEntry> {
        self.tcp.lock().get(&port).cloned()
    }

    fn listen_entry_or_create(&self, port: u16) -> ListenTableEntry {
        self.tcp.lock().entry(port).or_default().clone()
    }

    // Callers pass the locked SocketSet to keep the global order:
    // SERVICE -> SOCKET_SET -> listen entry.
    /// Returns whether accept() can return a ready child socket.
    pub fn can_accept(
        &self,
        listen_endpoint: IpListenEndpoint,
        sockets: &SocketSet<'_>,
    ) -> NetResult<bool> {
        let Some(entries) = self.listen_entry(listen_endpoint.port) else {
            warn!("accept before listen");
            return Err(NetError::InvalidInput);
        };
        let table = entries.lock();
        if let Some(entry) = table
            .iter()
            .find(|entry| entry.listen_endpoint == listen_endpoint)
        {
            Ok(entry
                .syn_queue
                .iter()
                .any(|pending| is_acceptable(sockets, pending.handle)))
        } else {
            warn!("accept before listen");
            Err(NetError::InvalidInput)
        }
    }

    /// Removes and returns one acceptable child socket from the listen queue.
    pub fn accept(
        &self,
        listen_endpoint: IpListenEndpoint,
        sockets: &mut SocketSet<'_>,
    ) -> NetResult<AcceptedTcp> {
        let Some(entries) = self.listen_entry(listen_endpoint.port) else {
            warn!("accept before listen");
            return Err(NetError::InvalidInput);
        };
        let mut table = entries.lock();
        let Some(entry) = table
            .iter_mut()
            .find(|entry| entry.listen_endpoint == listen_endpoint)
        else {
            warn!("accept before listen");
            return Err(NetError::InvalidInput);
        };

        let current_options = entry.ip_options.snapshot();
        let syn_queue = &mut entry.syn_queue;
        let mut idx = 0;
        while idx < syn_queue.len() {
            let handle = syn_queue[idx].handle;
            if is_closed_without_data(sockets, handle) {
                syn_queue.swap_remove_front(idx);
                sockets.remove(handle);
                continue;
            }
            if is_acceptable(sockets, handle) {
                if idx > 0 {
                    warn!(
                        "slow SYN queue enumeration: index = {}, len = {}!",
                        idx,
                        syn_queue.len()
                    );
                }
                return Ok(syn_queue
                    .swap_remove_front(idx)
                    .unwrap()
                    .into_accepted(current_options));
            }
            idx += 1;
        }
        Err(NetError::WouldBlock)
    }

    /// Freezes ready children before their listener's IPv4 options change.
    ///
    /// The caller holds SOCKET_SET, which serializes both protocol progress and
    /// option mutation. A child with no frozen snapshot has observed no option
    /// changes since becoming ready, so accept may use the live values. This
    /// cold path avoids polling every listener on each ingress packet. The Arc
    /// identity distinguishes registrations that share a SO_REUSEPORT endpoint.
    pub(crate) fn freeze_ready_ip_options(
        &self,
        options: &Arc<TcpIpOptions>,
        sockets: &SocketSet<'_>,
    ) {
        let snapshot = options.snapshot();
        let ports = self.tcp.lock();
        for entries in ports.values() {
            let mut entries = entries.lock();
            for entry in entries
                .iter_mut()
                .filter(|entry| Arc::ptr_eq(&entry.ip_options, options))
            {
                for pending in &mut entry.syn_queue {
                    if pending.ip_options.is_none() && is_acceptable(sockets, pending.handle) {
                        pending.ip_options = Some(snapshot);
                    }
                }
            }
        }
    }

    /// Projects the live IPv4 TTL only into children that have not become ready.
    ///
    /// The caller holds SOCKET_SET and freezes ready snapshots before changing
    /// the owner. Pending SYNACKs use the current listener policy; established
    /// children keep the policy they inherited at handshake completion.
    pub(crate) fn sync_pending_ipv4_ttl(
        &self,
        options: &Arc<TcpIpOptions>,
        sockets: &mut SocketSet<'_>,
    ) {
        let ttl = options.ttl().map(core::num::NonZeroU8::get);
        let ports = self.tcp.lock();
        for entries in ports.values() {
            let mut entries = entries.lock();
            for entry in entries
                .iter_mut()
                .filter(|entry| Arc::ptr_eq(&entry.ip_options, options))
            {
                for pending in &mut entry.syn_queue {
                    if pending.ip_options.is_none()
                        && matches!(pending.remote_endpoint.addr, IpAddress::Ipv4(_))
                        && !is_acceptable(sockets, pending.handle)
                    {
                        let socket: &mut tcp::Socket = sockets.get_mut(pending.handle);
                        socket.set_hop_limit(ttl);
                    }
                }
            }
        }
    }

    /// Same-address SO_REUSEPORT listeners observe the same first accept
    /// queue. Snapshot their stable sources without invoking observers under
    /// the bucket lock.
    pub(crate) fn notify_accept_peers(&self, endpoint: IpListenEndpoint, owner: &Arc<Source>) {
        let Some(entries) = self.listen_entry(endpoint.port) else {
            return;
        };
        let peers = {
            let entries = entries.lock();
            if !entries
                .iter()
                .any(|entry| Arc::ptr_eq(owner, &entry.accept_poll))
            {
                return;
            }
            entries
                .iter()
                .filter(|entry| {
                    entry.listen_endpoint == endpoint && !Arc::ptr_eq(owner, &entry.accept_poll)
                })
                .map(|entry| entry.accept_poll.clone())
                .collect::<Vec<_>>()
        };
        for peer in peers {
            peer.notify(IoEvents::IN);
        }
    }

    /// Snoop hook called before smoltcp processes a potential passive open.
    pub fn incoming_tcp_packet(
        &self,
        src: IpEndpoint,
        dst: IpEndpoint,
        sockets: &mut SocketSet<'_>,
    ) {
        let Some(entries) = self.listen_entry(dst.port) else {
            return;
        };
        {
            let mut table = entries.lock();
            let Some(entry) = table
                .iter_mut()
                .find(|entry| entry.can_accept_endpoint(dst))
            else {
                return;
            };
            if entry.syn_queue.len() >= entry.backlog {
                // SYN queue is full, drop the packet
                warn!("SYN queue overflow!");
                return;
            }
            if entry.has_pending(src, dst) {
                return;
            }

            // The listening socket remains a userspace-facing object. Each new
            // flow gets a child smoltcp socket so the protocol core can advance
            // the handshake independently before accept() returns it.
            let mut socket = smoltcp::socket::tcp::Socket::new(
                SocketBuffer::new(vec![0; TCP_RX_BUF_LEN]),
                SocketBuffer::new(vec![0; TCP_TX_BUF_LEN]),
            );
            if matches!(dst.addr, IpAddress::Ipv4(_)) {
                socket.set_hop_limit(entry.ip_options.ttl().map(core::num::NonZeroU8::get));
            }
            if let Err(err) = socket.listen(IpListenEndpoint {
                addr: None,
                port: dst.port,
            }) {
                warn!("Failed to listen on {}: {:?}", entry.listen_endpoint, err);
                return;
            }
            let handle = sockets.add(socket);
            debug!(
                "TCP socket {}: prepare for connection {} -> {}",
                handle, src, entry.listen_endpoint
            );
            let group = entry.reuse_port.then_some(entry.listen_endpoint);
            let binding =
                ProtocolBinding::new(sockets, handle, Protocol::Accept(group), &entry.accept_poll);
            entry.syn_queue.push_back(PendingTcp {
                _binding: binding,
                handle,
                local_endpoint: dst,
                remote_endpoint: src,
                ip_options: None,
            });
        }
    }
}

impl ListenTableEntryInner {
    /// Creates a listener entry and clamps backlog to the global limit.
    pub fn new(
        listen_endpoint: IpListenEndpoint,
        backlog: usize,
        reuse_port: bool,
        ip_options: Arc<TcpIpOptions>,
        accept_poll: Arc<Source>,
    ) -> Self {
        let backlog = backlog.clamp(1, LISTEN_QUEUE_SIZE);
        Self {
            listen_endpoint,
            backlog,
            syn_queue: VecDeque::with_capacity(backlog),
            ip_options,
            accept_poll,
            reuse_port,
        }
    }

    /// Returns whether an incoming packet's destination matches this listener.
    fn can_accept_endpoint(&self, dst: IpEndpoint) -> bool {
        if self.listen_endpoint.port != dst.port {
            return false;
        }
        match self.listen_endpoint.addr {
            Some(addr) => addr == dst.addr,
            None => true,
        }
    }

    /// Consumes the entry and returns all queued child handles for cleanup.
    fn into_handles(self) -> Vec<SocketHandle> {
        self.syn_queue
            .into_iter()
            .map(|pending| pending.handle)
            .collect()
    }

    /// Returns whether a child socket for this endpoint pair already exists.
    fn has_pending(&self, src: IpEndpoint, dst: IpEndpoint) -> bool {
        self.syn_queue
            .iter()
            .any(|pending| pending.local_endpoint == dst && pending.remote_endpoint == src)
    }
}

pub(crate) fn is_acceptable(sockets: &SocketSet<'_>, handle: SocketHandle) -> bool {
    let socket: &tcp::Socket = sockets.get(handle);
    match socket.state() {
        State::Listen | State::SynReceived => false,
        State::Closed => socket.recv_queue() > 0,
        _ => true,
    }
}

fn is_closed_without_data(sockets: &SocketSet<'_>, handle: SocketHandle) -> bool {
    let socket: &tcp::Socket = sockets.get(handle);
    matches!(socket.state(), State::Closed) && socket.recv_queue() == 0
}

#[cfg(test)]
mod tests {
    use smoltcp::wire::{IpAddress, Ipv4Address};

    use super::*;
    use crate::observations::subscribe;

    #[test]
    fn distinct_addresses_share_a_port_but_wildcards_and_plain_owners_conflict() {
        let table = ListenTable::new();
        let first = endpoint(Some(Ipv4Address::new(192, 0, 2, 10)));
        let second = endpoint(Some(Ipv4Address::new(198, 51, 100, 20)));
        let wildcard = endpoint(None);
        let owner = Arc::new(Source::new());
        let other = Arc::new(Source::new());
        table
            .listen(first, 16, false, Arc::default(), owner.clone())
            .unwrap();
        assert!(table.can_listen(second));
        table
            .listen(second, 16, false, Arc::default(), other.clone())
            .unwrap();
        assert_eq!(
            table.listen(first, 16, true, Arc::default(), Arc::default()),
            Err(NetError::AddrInUse)
        );

        table.unlisten(first, &owner);
        assert!(table.can_listen(first));
        assert!(!table.can_listen(second));
        table.unlisten(second, &other);
        table
            .listen(wildcard, 16, false, Arc::default(), owner)
            .unwrap();
        assert!(!table.can_listen(first));
        assert_eq!(
            table.listen(first, 16, false, Arc::default(), Arc::default()),
            Err(NetError::AddrInUse)
        );
    }

    #[test]
    fn reuseport_notifies_only_surviving_members_of_the_same_group() {
        let table = ListenTable::new();
        let ep = endpoint(Some(Ipv4Address::LOCALHOST));
        let other = endpoint(Some(Ipv4Address::new(192, 0, 2, 10)));
        let owner = Arc::new(Source::new());
        let leaving = Arc::new(Source::new());
        let staying = Arc::new(Source::new());
        let unrelated = Arc::new(Source::new());
        for member in [&owner, &leaving, &staying] {
            table
                .listen(ep, 16, true, Arc::default(), member.clone())
                .unwrap();
        }
        table
            .listen(other, 16, true, Arc::default(), unrelated.clone())
            .unwrap();
        let left = subscribe(&leaving, IoEvents::IN);
        let live = subscribe(&staying, IoEvents::IN);
        let outside = subscribe(&unrelated, IoEvents::IN);
        table.notify_accept_peers(ep, &owner);
        assert_eq!((left.woke(), live.woke(), outside.woke()), (1, 1, 0));

        table.unlisten(ep, &leaving);
        table.notify_accept_peers(ep, &owner);
        table.notify_accept_peers(ep, &leaving);
        assert_eq!((left.woke(), live.woke(), outside.woke()), (1, 2, 0));
        table.unlisten(ep, &staying);
        assert_eq!(
            table.listen(ep, 16, false, Arc::default(), Arc::default()),
            Err(NetError::AddrInUse)
        );
        table.unlisten(ep, &owner);
        assert!(table.can_listen(ep));
        assert!(!table.can_listen(other));
    }

    fn endpoint(addr: Option<Ipv4Address>) -> IpListenEndpoint {
        IpListenEndpoint {
            addr: addr.map(IpAddress::Ipv4),
            port: 8080,
        }
    }
}
