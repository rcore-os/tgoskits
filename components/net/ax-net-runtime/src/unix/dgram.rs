//! Unix datagram transport.
//!
//! Datagram sockets use async channels to preserve message boundaries and pass
//! ancillary data together with each packet. Bound endpoints publish a sender in
//! the Unix namespace, while connected socket pairs keep direct peer channels
//! for fast local delivery.
//!
//! # Delivery Semantics
//!
//! Each send builds one `Packet` containing payload, cmsg data, and sender
//! address. A receiver consumes exactly one packet per recv call, which keeps
//! Unix datagram behavior separate from the byte-stream logic in
//! `stream.rs`.
//!
//! # Readiness
//!
//! Bound sockets and socketpairs both carry a `PollSet`. Senders wake the
//! receiver after enqueueing a packet. Each socket registers waiters locally.

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};

use async_channel::TryRecvError;
use ax_io::{IoBuf, Read, Write};
use ax_sync::{RawSpinLock, RawSpinRwLock};
use ax_time::wall_time;
use axpoll::{ExclusiveRegistrationSink, IoEvents, Pollable, SharedRegistrationSink};
use axpoll_set::PollSet;

use crate::{
    CMsgData, NetError, NetResult, RecvFlags, RecvOptions, SendOptions, SocketAddrEx, SocketCmsg,
    general::GeneralOptions,
    options::{Configurable, GetSocketOption, SetSocketOption, UnixCredentials},
    unix::{AbstractSocketKind, Transport, TransportOps, UnixSocketAddr, with_slot},
};

/// Both directions share notification and socket policy, never a peer queue.
/// This object stays alive while a record is held by MSG_PEEK or in transit.
#[derive(Default)]
struct SocketState {
    poll: PollSet,
    sending: AtomicUsize,
    receive_timestamp: AtomicBool,
    receive_credentials: AtomicBool,
    reset: AtomicBool,
}

impl SocketState {
    fn charge(self: &Arc<Self>, len: usize, limit: usize) -> NetResult<SendCharge> {
        // Like sock_alloc_send_pskb, admit a complete record while the
        // previous allocation is below sndbuf. Empty records cost space too.
        let bytes = len + size_of::<Packet>();
        self.sending
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                (used < limit).then_some(used + bytes)
            })
            .map_err(|_| NetError::WouldBlock)?;
        Ok(SendCharge {
            sender: self.clone(),
            bytes,
        })
    }
}

struct SendCharge {
    sender: Arc<SocketState>,
    bytes: usize,
}

impl Drop for SendCharge {
    fn drop(&mut self) {
        self.sender.sending.fetch_sub(self.bytes, Ordering::AcqRel);
        // SAFETY: the credit has been returned and no endpoint lock is held.
        unsafe { self.sender.poll.wake(IoEvents::OUT) };
    }
}

struct Packet {
    _charge: SendCharge,
    /// Datagram payload.
    data: Vec<u8>,
    /// Ancillary messages carried with this datagram.
    cmsg: Vec<CMsgData>,
    /// Sender address reported by recvmsg.
    sender: UnixSocketAddr,
    /// Wall-clock time captured immediately before this packet entered the
    /// receiver queue while `SO_TIMESTAMP` was enabled.
    received_at: Option<Duration>,
}

/// A connected socket and a bound address publish the same destination.
#[derive(Clone)]
pub(super) struct Channel {
    data_tx: async_channel::Sender<Packet>,
    peer: Arc<SocketState>,
}

impl Channel {
    fn new(receiver: &Arc<SocketState>) -> (Self, async_channel::Receiver<Packet>) {
        let (data_tx, rx) = async_channel::unbounded();
        (
            Self {
                data_tx,
                peer: receiver.clone(),
            },
            rx,
        )
    }
}

struct SeqConnRequest {
    transport: DgramTransport,
    addr: UnixSocketAddr,
}

pub struct SeqBind {
    conn_tx: async_channel::Sender<SeqConnRequest>,
    poll_new_conn: Arc<PollSet>,
    listening: Arc<AtomicBool>,
    receiver: Arc<SocketState>,
}

impl SeqBind {
    fn connect(
        &self,
        client: &DgramTransport,
    ) -> NetResult<(async_channel::Receiver<Packet>, Channel, Arc<PollSet>)> {
        if !self.listening.load(Ordering::Acquire) {
            return Err(NetError::ConnectionRefused);
        }
        let mut server = DgramTransport::new_seqpacket(client.credentials.clone());
        server.network = client.network.clone();
        server.state.receive_credentials.store(
            self.receiver.receive_credentials.load(Ordering::Acquire),
            Ordering::Relaxed,
        );
        let (to_client, client_rx) = Channel::new(&client.state);
        let (to_server, server_rx) = Channel::new(&server.state);
        *server.data_rx.lock() = Some(server_rx);
        *server.connected.write() = Some(to_client);
        let addr = client.local_addr.read().clone();
        self.conn_tx
            .try_send(SeqConnRequest {
                transport: server,
                addr,
            })
            .map_err(|_| NetError::ConnectionRefused)?;
        Ok((client_rx, to_server, self.poll_new_conn.clone()))
    }
}

pub struct DgramTransport {
    pub(super) network: super::NetworkScope,
    /// Receiver installed when the socket is bound or paired.
    data_rx: RawSpinLock<Option<async_channel::Receiver<Packet>>>,
    /// Direct peer channel for connected datagram sockets.
    connected: RawSpinRwLock<Option<Channel>>,
    /// Address reported as sender on outgoing datagrams.
    local_addr: RawSpinRwLock<UnixSocketAddr>,
    /// Packet retained by a non-consuming observation, consumed by the next recv.
    ///
    /// The async channel has no peek primitive, so a peeking receiver pops one
    /// packet and parks it here; the next recv drains this slot
    /// before touching the channel, preserving record boundaries and order.
    peeked: RawSpinLock<Option<Packet>>,
    /// True for `SOCK_SEQPACKET`, which is connection-oriented (bind/listen/
    /// accept/connect) unlike connectionless `SOCK_DGRAM`.
    is_seqpacket: bool,
    /// Connection-request queue installed by a seqpacket listener's bind.
    conn_rx: RawSpinLock<Option<(async_channel::Receiver<SeqConnRequest>, Arc<PollSet>)>>,
    /// True after a bound seqpacket socket enters listening state.
    listening: Arc<AtomicBool>,
    state: Arc<SocketState>,
    general: GeneralOptions,
    /// Creator identity used for SO_PEERCRED-style reporting.
    credentials: UnixCredentials,
}
impl DgramTransport {
    /// Create a new unconnected `SOCK_DGRAM` transport.
    pub fn new(credentials: impl Into<UnixCredentials>) -> Self {
        Self::new_typed(credentials.into(), 2) // SOCK_DGRAM
    }

    pub(super) fn is_seqpacket(&self) -> bool {
        self.is_seqpacket
    }

    pub(super) fn wake_connected(&self) {
        // Connected peer state is published before waking local pollers.
        unsafe { self.state.poll.wake(IoEvents::IN | IoEvents::OUT) };
    }

    /// Create a new unconnected `SOCK_SEQPACKET` transport.
    ///
    /// SEQPACKET reuses the datagram delivery path (message boundaries), but
    /// reports its own `SO_TYPE` and is connection-oriented at the syscall
    /// layer, matching `net/unix/af_unix.c` `unix_seqpacket_ops`.
    pub fn new_seqpacket(credentials: impl Into<UnixCredentials>) -> Self {
        Self::new_typed(credentials.into(), 5) // SOCK_SEQPACKET
    }

    fn new_typed(credentials: UnixCredentials, socket_type: i32) -> Self {
        DgramTransport {
            network: super::NetworkScope::default(),
            data_rx: RawSpinLock::new_initialized(None),
            connected: RawSpinRwLock::new_initialized(None),
            local_addr: RawSpinRwLock::new_initialized(UnixSocketAddr::Unnamed),
            peeked: RawSpinLock::new_initialized(None),
            is_seqpacket: socket_type == 5,
            conn_rx: RawSpinLock::new_initialized(None),
            listening: Arc::new(AtomicBool::new(false)),
            state: Arc::default(),
            general: GeneralOptions::new(socket_type, 1, 0),
            credentials,
        }
    }

    /// Create a connected pair of `SOCK_DGRAM` transports.
    pub fn new_pair(credentials: impl Into<UnixCredentials>) -> (Self, Self) {
        Self::new_pair_typed(credentials.into(), 2) // SOCK_DGRAM
    }

    /// Create a connected pair of `SOCK_SEQPACKET` transports.
    pub fn new_pair_seqpacket(credentials: impl Into<UnixCredentials>) -> (Self, Self) {
        Self::new_pair_typed(credentials.into(), 5) // SOCK_SEQPACKET
    }

    fn new_pair_typed(credentials: UnixCredentials, socket_type: i32) -> (Self, Self) {
        let a = Self::new_typed(credentials.clone(), socket_type);
        let b = Self::new_typed(credentials, socket_type);
        let (to_a, rx_a) = Channel::new(&a.state);
        let (to_b, rx_b) = Channel::new(&b.state);
        *a.data_rx.lock() = Some(rx_a);
        *b.data_rx.lock() = Some(rx_b);
        *a.connected.write() = Some(to_b);
        *b.connected.write() = Some(to_a);
        (a, b)
    }
}

impl Configurable for DgramTransport {
    fn get_option_inner(&self, opt: &mut GetSocketOption) -> NetResult<bool> {
        use GetSocketOption as O;

        if self.general.get_option_inner(opt)? {
            return Ok(true);
        }

        match opt {
            O::Error(error) => {
                **error = if self.state.reset.swap(false, Ordering::AcqRel) {
                    104
                } else {
                    0
                };
            }
            O::PassCredentials(enabled) => {
                **enabled = self.state.receive_credentials.load(Ordering::Acquire);
            }
            O::ReceiveTimestamp(enabled) => {
                **enabled = self.state.receive_timestamp.load(Ordering::Acquire);
            }
            O::PeerCredentials(cred) => {
                // Datagram sockets are stateless and do not have a peer, so we
                // return the credentials of the process that created the
                // socket.
                **cred = self.credentials.clone();
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn set_option_inner(&self, opt: SetSocketOption) -> NetResult<bool> {
        use SetSocketOption as O;

        if self.general.set_option_inner(opt)? {
            if matches!(opt, O::SendBuffer(_) | O::SendBufferForce(_)) {
                // SAFETY: senders will observe the updated socket budget.
                unsafe { self.state.poll.wake(IoEvents::OUT) };
            }
            return Ok(true);
        }

        match opt {
            O::PassCredentials(enabled) => {
                self.state
                    .receive_credentials
                    .store(*enabled, Ordering::Release);
            }
            O::ReceiveTimestamp(enabled) => {
                self.state
                    .receive_timestamp
                    .store(*enabled, Ordering::Release);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
impl TransportOps for DgramTransport {
    fn bind(&self, slot: &super::BindSlot, local_addr: &UnixSocketAddr) -> NetResult {
        if self.is_seqpacket {
            // Seqpacket bind installs a connection-request queue (like stream).
            let mut slot = slot.seqpacket.lock();
            if slot.is_some() {
                return Err(NetError::AddrInUse);
            }
            let mut guard = self.conn_rx.lock();
            if guard.is_some() {
                return Err(NetError::InvalidInput);
            }
            let (tx, rx) = async_channel::unbounded();
            let poll = Arc::new(PollSet::new());
            *slot = Some(SeqBind {
                conn_tx: tx,
                poll_new_conn: poll.clone(),
                listening: self.listening.clone(),
                receiver: self.state.clone(),
            });
            *guard = Some((rx, poll));
            self.local_addr.write().clone_from(local_addr);
            drop(guard);
            drop(slot);
            unsafe { self.state.poll.wake(IoEvents::IN | IoEvents::OUT) };
            return Ok(());
        }
        let mut slot = slot.dgram.lock();
        if slot.is_some() {
            return Err(NetError::AddrInUse);
        }
        let mut guard = self.data_rx.lock();
        if guard.is_some() {
            return Err(NetError::InvalidInput);
        }
        let (channel, rx) = Channel::new(&self.state);
        *slot = Some(channel);
        *guard = Some(rx);
        self.local_addr.write().clone_from(local_addr);
        drop(guard);
        drop(slot);
        // Datagram bind state is published before waking pollers.
        unsafe { self.state.poll.wake(IoEvents::IN | IoEvents::OUT) };
        Ok(())
    }

    fn listen(&self) -> NetResult {
        if !self.is_seqpacket {
            return Err(NetError::OperationNotSupported);
        }
        if self.conn_rx.lock().is_none() {
            return Err(NetError::InvalidInput);
        }
        self.listening.store(true, Ordering::Release);
        Ok(())
    }

    fn is_listening(&self) -> bool {
        self.is_seqpacket && self.listening.load(Ordering::Acquire)
    }

    fn connect(
        &self,
        slot: &super::BindSlot,
        _local_addr: &UnixSocketAddr,
    ) -> NetResult<Option<Arc<PollSet>>> {
        if self.is_seqpacket {
            // Seqpacket connect performs the stream-style handshake: exchange a
            // packet channel pair with the listener, keep the client half.
            if self.connected.read().is_some() {
                return Err(NetError::AlreadyConnected);
            }
            let (client_rx, client_chan, accept_poll) = {
                let slot = slot.seqpacket.lock();
                slot.as_ref()
                    .ok_or(NetError::ConnectionRefused)?
                    .connect(self)?
            };
            *self.data_rx.lock() = Some(client_rx);
            *self.connected.write() = Some(client_chan);
            return Ok(Some(accept_poll));
        }
        if self.connected.read().is_some() {
            return Err(NetError::AlreadyConnected);
        }
        let connected = {
            slot.dgram
                .lock()
                .as_ref()
                .ok_or(NetError::NotConnected)?
                .clone()
        };
        let mut guard = self.connected.write();
        if guard.is_some() {
            return Err(NetError::AlreadyConnected);
        }
        *guard = Some(connected);
        Ok(None)
    }

    fn try_accept(&self) -> NetResult<(Transport, UnixSocketAddr)> {
        if !self.is_seqpacket {
            // Connectionless SOCK_DGRAM has no accept: Linux net/unix/af_unix.c
            // `unix_dgram_ops.accept = sock_no_accept` returns -EOPNOTSUPP.
            // Must not return WouldBlock, or the accept poll loop hangs forever.
            return Err(NetError::OperationNotSupported);
        }
        if !self.is_listening() {
            return Err(NetError::InvalidInput);
        }
        let Some((rx, _)) = self.conn_rx.lock().clone() else {
            // Not a listening seqpacket socket: accept requires listen(). Linux
            // returns EINVAL for accept on a non-listening socket.
            return Err(NetError::InvalidInput);
        };
        match rx.try_recv() {
            Ok(req) => Ok((Transport::Dgram(req.transport), req.addr)),
            Err(TryRecvError::Empty) => Err(NetError::WouldBlock),
            Err(TryRecvError::Closed) => Err(NetError::ConnectionReset),
        }
    }

    fn try_send(&self, mut src: impl Read + IoBuf, options: &mut SendOptions) -> NetResult<usize> {
        if options.flags.contains(crate::SendFlags::OOB) {
            return Err(NetError::OperationNotSupported);
        }
        if self.is_seqpacket && self.state.reset.swap(false, Ordering::AcqRel) {
            return Err(NetError::ConnectionReset);
        }
        let len = src.remaining();
        let limit = self.general.send_buffer();
        // Linux unix_dgram_sendmsg reserves 32 bytes in each send buffer.
        if len > limit - 32 {
            return Err(NetError::MessageTooLong);
        }
        // Clone only the channel handle while locked. User copies, wakeups
        // and any final SCM_RIGHTS drops must run outside namespace locks.
        let channel = if let Some(addr) = options.to.as_ref().filter(|_| !self.is_seqpacket) {
            let addr = addr.clone().into_unix()?;
            with_slot(&self.network, &addr, AbstractSocketKind::Datagram, |slot| {
                slot.dgram.lock().clone().ok_or(NetError::NotConnected)
            })?
        } else {
            self.connected
                .read()
                .clone()
                .ok_or(NetError::NotConnected)?
        };
        let charge = self.state.charge(len, limit)?;
        let mut data = Vec::new();
        data.try_reserve_exact(len)
            .map_err(|_| NetError::NoMemory)?;
        data.resize(len, 0);
        src.read_exact(&mut data)?;
        let peer = &channel.peer;
        let mut cmsg = core::mem::take(&mut options.cmsg);
        if let Some(credentials) = options
            .sender_credentials
            .as_ref()
            .and_then(|sender| sender.for_peer(peer.receive_credentials.load(Ordering::Acquire)))
        {
            cmsg.push(Box::new(SocketCmsg::Credentials(credentials.clone())));
        }
        let packet = Packet {
            _charge: charge,
            data,
            cmsg,
            sender: self.local_addr.read().clone(),
            received_at: peer
                .receive_timestamp
                .load(Ordering::Acquire)
                .then(wall_time),
        };
        channel
            .data_tx
            .try_send(packet)
            .map_err(|_| NetError::BrokenPipe)?;
        // SAFETY: the record has been published, and the queue lock is free.
        unsafe { peer.poll.wake(IoEvents::IN) };
        Ok(len)
    }

    fn recv_available(&self) -> NetResult<usize> {
        if self.is_listening() {
            return Err(NetError::InvalidInput);
        }
        if self.is_seqpacket {
            // Linux sums every queued seqpacket record. The channel cannot
            // inspect that sum without new queue-owned byte accounting.
            return Err(NetError::OperationNotSupported);
        }
        let mut peeked = self.peeked.lock();
        if peeked.is_none()
            && let Some(receiver) = self.data_rx.lock().as_ref()
        {
            match receiver.try_recv() {
                Ok(packet) => *peeked = Some(packet),
                Err(TryRecvError::Empty | TryRecvError::Closed) => {}
            }
        }
        Ok(peeked.as_ref().map_or(0, |packet| packet.data.len()))
    }

    fn try_recv(&self, mut dst: impl Write, options: &mut RecvOptions) -> NetResult<usize> {
        // Unix datagram/seqpacket sockets do not carry out-of-band data.
        // Linux `unix_dgram_recvmsg` rejects MSG_OOB with EOPNOTSUPP.
        if options.flags.contains(RecvFlags::OOB) {
            return Err(NetError::OperationNotSupported);
        }
        if self.state.reset.swap(false, Ordering::AcqRel) {
            return Err(NetError::ConnectionReset);
        }
        let peek = options.flags.contains(RecvFlags::PEEK);
        // Drain a packet retained by an earlier observation before the channel,
        // preserving record order.
        let mut peeked = self.peeked.lock();
        let mut packet = if let Some(p) = peeked.take() {
            p
        } else {
            let mut guard = self.data_rx.lock();
            let Some(rx) = guard.as_mut() else {
                return Err(NetError::NotConnected);
            };
            match rx.try_recv() {
                Ok(packet) => packet,
                Err(TryRecvError::Empty) => return Err(NetError::WouldBlock),
                Err(TryRecvError::Closed) if self.is_seqpacket => return Ok(0),
                Err(TryRecvError::Closed) => return Err(NetError::WouldBlock),
            }
        };

        let count = match dst.write(&packet.data) {
            Ok(count) => count,
            Err(error) => {
                // Release the parked-packet lock before the packet is dropped:
                // its control messages may hold the last references to files
                // passed with SCM_RIGHTS, and releasing those files can block.
                drop(peeked);
                return Err(error.into());
            }
        };
        let full_len = packet.data.len();
        // Surface truncation in the returned `msg_flags` (MSG_TRUNC).
        if count < full_len
            && let Some(t) = options.truncated.as_mut()
        {
            **t = true;
        }
        if let Some(from) = options.from.as_mut() {
            **from = SocketAddrEx::Unix(packet.sender.clone());
        }
        let receive_timestamp = self.state.receive_timestamp.load(Ordering::Acquire);
        if receive_timestamp && packet.received_at.is_none() {
            // Linux fills the current time when SO_TIMESTAMP was enabled
            // after this datagram entered the receive queue. Persist the
            // fallback on the packet so MSG_PEEK and the consuming recv
            // observe the same timestamp.
            packet.received_at = Some(wall_time());
        }
        if peek {
            // MSG_PEEK does not consume the record: deliver a duplicate of
            // the ancillary data (SCM_RIGHTS fds are cloned via Arc, sharing
            // the open file description like Linux `unix_peek_fds` /
            // `scm_fp_dup`) and re-park the packet so the next recv delivers
            // the rights again.
            if let Some(dst) = options.cmsg.as_mut() {
                dst.extend(packet.cmsg.iter().map(|c| c.clone_box()));
                if receive_timestamp && let Some(timestamp) = packet.received_at {
                    dst.push(Box::new(SocketCmsg::Timestamp(timestamp)));
                }
            }
            *peeked = Some(packet);
        } else {
            // The record has been consumed: release the parked-packet lock
            // before any leftover control messages are dropped, since they may
            // hold the last references to files passed with SCM_RIGHTS.
            drop(peeked);
            if let Some(dst) = options.cmsg.as_mut() {
                dst.extend(packet.cmsg);
                if receive_timestamp && let Some(timestamp) = packet.received_at {
                    dst.push(Box::new(SocketCmsg::Timestamp(timestamp)));
                }
            }
        }

        Ok(if options.flags.contains(RecvFlags::TRUNCATE) {
            full_len
        } else {
            count
        })
    }
}

impl Pollable for DgramTransport {
    fn poll(&self) -> IoEvents {
        let mut events = IoEvents::empty();
        // unix_writable uses one quarter of the send budget as its low mark.
        events.set(
            IoEvents::OUT,
            !self.is_listening()
                && self.state.sending.load(Ordering::Acquire) <= self.general.send_buffer() / 4,
        );
        events.set(IoEvents::ERR, self.state.reset.load(Ordering::Acquire));
        if let Some(rx) = self.data_rx.lock().as_ref() {
            events.set(IoEvents::IN, !rx.is_empty());
            if self.is_seqpacket && rx.is_closed() {
                events.insert(IoEvents::IN | IoEvents::RDHUP | IoEvents::HUP);
            }
        }
        // A packet parked by MSG_PEEK is immediately readable.
        if self.peeked.lock().is_some() {
            events.insert(IoEvents::IN);
        }
        // Seqpacket listener: readable when a connection is pending.
        if let Some((rx, _)) = self.conn_rx.lock().as_ref()
            && !rx.is_empty()
        {
            events.insert(IoEvents::IN);
        }
        events
    }

    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        self.register_poll_sources(events, |poll, interests| unsafe {
            sink.register_shared(poll, interests)
        });
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        self.register_poll_sources(events, |poll, interests| unsafe {
            sink.register_exclusive(poll, interests)
        });
    }
}

impl DgramTransport {
    fn register_poll_sources(
        &self,
        events: IoEvents,
        mut register: impl FnMut(&PollSet, IoEvents),
    ) {
        register(&self.state.poll, events);
        // Seqpacket listener waits for incoming connections.
        if events.contains(IoEvents::IN)
            && let Some((_, poll)) = self.conn_rx.lock().as_ref()
        {
            register(poll, IoEvents::IN);
        }
    }
}

impl Drop for DgramTransport {
    fn drop(&mut self) {
        let Some(channel) = self.connected.write().take() else {
            return;
        };
        if !self.is_seqpacket {
            return;
        }
        let unread = self.data_rx.lock().as_ref().is_some_and(|rx| {
            rx.close();
            !rx.is_empty()
        }) || self.peeked.lock().is_some();
        let peer = channel.peer;
        let mut events = IoEvents::IN | IoEvents::OUT | IoEvents::RDHUP | IoEvents::HUP;
        if unread {
            peer.reset.store(true, Ordering::Release);
            events.insert(IoEvents::ERR);
        }
        drop(channel.data_tx);
        // SAFETY: receivers observe a closed channel and the pending reset.
        unsafe { peer.poll.wake(events) };
    }
}
