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
//! receiver after enqueueing a packet; poll registration never touches the
//! global smoltcp socket set.

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use async_channel::TryRecvError;
use ax_hal::time::wall_time;
use ax_io::{Read, Write};
use ax_sync::{RawSpinLock, RawSpinRwLock};
use axpoll::{ExclusiveRegistrationSink, IoEvents, Pollable, SharedRegistrationSink};
use axpoll_set::PollSet;

use crate::{
    CMsgData, NetError, NetResult, RecvFlags, RecvOptions, SendOptions, Shutdown, SocketAddrEx,
    SocketCmsg,
    general::GeneralOptions,
    options::{Configurable, GetSocketOption, SetSocketOption, UnixCredentials},
    unix::{AbstractSocketKind, Transport, TransportOps, UnixSocketAddr, with_slot},
};

struct Packet {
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

/// Receiver plus its poll set: the half a socket reads incoming packets from.
type PacketRx = (async_channel::Receiver<Packet>, Arc<PollSet>);

struct Channel {
    /// Sender side of the peer's datagram queue.
    data_tx: async_channel::Sender<Packet>,
    /// Poll set woken when data is queued.
    poll_update: Arc<PollSet>,
    /// Target receiver's `SO_TIMESTAMP` state.
    receive_timestamp: Arc<AtomicBool>,
    /// Target receiver's `SO_PASSCRED` state.
    receive_credentials: Arc<AtomicBool>,
}

pub struct Bind {
    /// Sender published in the Unix namespace for this bound address.
    data_tx: async_channel::Sender<Packet>,
    /// Poll set associated with the receiver bound at this address.
    poll_update: Arc<PollSet>,
    /// Bound receiver's `SO_TIMESTAMP` state.
    receive_timestamp: Arc<AtomicBool>,
    /// Bound receiver's `SO_PASSCRED` state.
    receive_credentials: Arc<AtomicBool>,
}
impl Bind {
    fn connect(&self) -> Channel {
        let tx = self.data_tx.clone();
        Channel {
            data_tx: tx,
            poll_update: self.poll_update.clone(),
            receive_timestamp: self.receive_timestamp.clone(),
            receive_credentials: self.receive_credentials.clone(),
        }
    }
}

/// Server-side halves handed to a seqpacket listener's `accept`.
struct SeqConnRequest {
    /// Receiver + poll set the accepted socket reads incoming packets from.
    data_rx: PacketRx,
    /// Channel the accepted socket sends packets to the client through.
    connected: Channel,
    /// Client address reported to `accept`.
    addr: UnixSocketAddr,
    /// Client identity used for peer credentials.
    credentials: UnixCredentials,
    /// Timestamp state owned by the accepted server socket.
    receive_timestamp: Arc<AtomicBool>,
    /// Passcred state owned by the accepted server socket.
    receive_credentials: Arc<AtomicBool>,
}

/// Seqpacket listener published in the Unix namespace.
///
/// Seqpacket is connection-oriented like stream but preserves message
/// boundaries like dgram, so `connect`/`accept` exchange packet channels
/// through this queue (mirroring `stream::Bind`), matching Linux where
/// `unix_seqpacket_ops` reuses `unix_stream_connect` / `unix_accept`.
pub struct SeqBind {
    conn_tx: async_channel::Sender<SeqConnRequest>,
    poll_new_conn: Arc<PollSet>,
    listening: Arc<AtomicBool>,
    /// Passcred state inherited by accepted transports.
    receive_credentials: Arc<AtomicBool>,
}
impl SeqBind {
    /// Establish a connection: build a packet channel pair, hand the
    /// server side to the listener, and return the client side.
    fn connect(
        &self,
        addr: UnixSocketAddr,
        credentials: UnixCredentials,
        client_receive_timestamp: Arc<AtomicBool>,
        client_receive_credentials: Arc<AtomicBool>,
    ) -> NetResult<(PacketRx, Channel, Arc<PollSet>)> {
        if !self.listening.load(Ordering::Acquire) {
            return Err(NetError::ConnectionRefused);
        }
        let (tx1, rx1) = async_channel::unbounded();
        let (tx2, rx2) = async_channel::unbounded();
        let poll1 = Arc::new(PollSet::new());
        let poll2 = Arc::new(PollSet::new());
        let server_receive_timestamp = Arc::new(AtomicBool::new(false));
        let server_receive_credentials = Arc::new(AtomicBool::new(
            self.receive_credentials.load(Ordering::Acquire),
        ));
        self.conn_tx
            .try_send(SeqConnRequest {
                data_rx: (rx2, poll2.clone()),
                connected: Channel {
                    data_tx: tx1,
                    poll_update: poll1.clone(),
                    receive_timestamp: client_receive_timestamp,
                    receive_credentials: client_receive_credentials,
                },
                addr,
                credentials,
                receive_timestamp: server_receive_timestamp.clone(),
                receive_credentials: server_receive_credentials.clone(),
            })
            .map_err(|_| NetError::ConnectionRefused)?;
        // The caller wakes accept waiters after publishing the client endpoint
        // and releasing namespace, bind-slot, and transport locks.
        Ok((
            (rx1, poll1),
            Channel {
                data_tx: tx2,
                poll_update: poll2,
                receive_timestamp: server_receive_timestamp,
                receive_credentials: server_receive_credentials,
            },
            self.poll_new_conn.clone(),
        ))
    }
}

/// Datagram transport for Unix domain sockets.
pub struct DgramTransport {
    /// Receiver installed when the socket is bound or paired.
    data_rx: RawSpinLock<Option<(async_channel::Receiver<Packet>, Arc<PollSet>)>>,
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
    /// Poll set for local state changes.
    poll_state: Arc<PollSet>,
    /// Shared socket options.
    general: GeneralOptions,
    /// Per-receiver `SO_TIMESTAMP` state shared with channels targeting this
    /// socket.
    receive_timestamp: Arc<AtomicBool>,
    /// Per-receiver `SO_PASSCRED` state shared with channels targeting this
    /// socket.
    receive_credentials: Arc<AtomicBool>,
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
        unsafe { self.poll_state.wake(IoEvents::IN | IoEvents::OUT) };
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
            data_rx: RawSpinLock::new(None),
            connected: RawSpinRwLock::new(None),
            local_addr: RawSpinRwLock::new(UnixSocketAddr::Unnamed),
            peeked: RawSpinLock::new(None),
            is_seqpacket: socket_type == 5,
            conn_rx: RawSpinLock::new(None),
            listening: Arc::new(AtomicBool::new(false)),
            poll_state: Arc::default(),
            general: GeneralOptions::new(socket_type, 1, 0),
            receive_timestamp: Arc::new(AtomicBool::new(false)),
            receive_credentials: Arc::new(AtomicBool::new(false)),
            credentials,
        }
    }

    fn new_connected(
        data_rx: (async_channel::Receiver<Packet>, Arc<PollSet>),
        connected: Channel,
        credentials: UnixCredentials,
        socket_type: i32,
        receive_timestamp: Arc<AtomicBool>,
        receive_credentials: Arc<AtomicBool>,
    ) -> Self {
        DgramTransport {
            data_rx: RawSpinLock::new(Some(data_rx)),
            connected: RawSpinRwLock::new(Some(connected)),
            local_addr: RawSpinRwLock::new(UnixSocketAddr::Unnamed),
            peeked: RawSpinLock::new(None),
            is_seqpacket: socket_type == 5,
            conn_rx: RawSpinLock::new(None),
            listening: Arc::new(AtomicBool::new(false)),
            poll_state: Arc::default(),
            general: GeneralOptions::new(socket_type, 1, 0),
            receive_timestamp,
            receive_credentials,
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
        let (tx1, rx1) = async_channel::unbounded();
        let (tx2, rx2) = async_channel::unbounded();
        let poll1 = Arc::new(PollSet::new());
        let poll2 = Arc::new(PollSet::new());
        let timestamp1 = Arc::new(AtomicBool::new(false));
        let timestamp2 = Arc::new(AtomicBool::new(false));
        let credentials1 = Arc::new(AtomicBool::new(false));
        let credentials2 = Arc::new(AtomicBool::new(false));
        let transport1 = DgramTransport::new_connected(
            (rx1, poll1.clone()),
            Channel {
                data_tx: tx2,
                poll_update: poll2.clone(),
                receive_timestamp: timestamp2.clone(),
                receive_credentials: credentials2.clone(),
            },
            credentials.clone(),
            socket_type,
            timestamp1.clone(),
            credentials1.clone(),
        );
        let transport2 = DgramTransport::new_connected(
            (rx2, poll2.clone()),
            Channel {
                data_tx: tx1,
                poll_update: poll1.clone(),
                receive_timestamp: timestamp1,
                receive_credentials: credentials1,
            },
            credentials,
            socket_type,
            timestamp2,
            credentials2,
        );
        (transport1, transport2)
    }
}

impl Configurable for DgramTransport {
    fn get_option_inner(&self, opt: &mut GetSocketOption) -> NetResult<bool> {
        use GetSocketOption as O;

        if self.general.get_option_inner(opt)? {
            return Ok(true);
        }

        match opt {
            O::PassCredentials(enabled) => {
                **enabled = self.receive_credentials.load(Ordering::Acquire);
            }
            O::ReceiveTimestamp(enabled) => {
                **enabled = self.receive_timestamp.load(Ordering::Acquire);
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
            return Ok(true);
        }

        match opt {
            O::PassCredentials(enabled) => {
                self.receive_credentials.store(*enabled, Ordering::Release);
            }
            O::ReceiveTimestamp(enabled) => {
                self.receive_timestamp.store(*enabled, Ordering::Release);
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
                receive_credentials: self.receive_credentials.clone(),
            });
            *guard = Some((rx, poll));
            self.local_addr.write().clone_from(local_addr);
            drop(guard);
            drop(slot);
            unsafe { self.poll_state.wake(IoEvents::IN | IoEvents::OUT) };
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
        let (tx, rx) = async_channel::unbounded();
        let poll_update = Arc::new(PollSet::new());
        *slot = Some(Bind {
            data_tx: tx,
            poll_update: poll_update.clone(),
            receive_timestamp: self.receive_timestamp.clone(),
            receive_credentials: self.receive_credentials.clone(),
        });
        *guard = Some((rx, poll_update));
        self.local_addr.write().clone_from(local_addr);
        drop(guard);
        drop(slot);
        // Datagram bind state is published before waking pollers.
        unsafe { self.poll_state.wake(IoEvents::IN | IoEvents::OUT) };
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
            let client_addr = self.local_addr.read().clone();
            let (client_rx, client_chan, accept_poll) = {
                let slot = slot.seqpacket.lock();
                slot.as_ref().ok_or(NetError::ConnectionRefused)?.connect(
                    client_addr,
                    self.credentials.clone(),
                    self.receive_timestamp.clone(),
                    self.receive_credentials.clone(),
                )?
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
                .connect()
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
            Ok(req) => {
                let transport = DgramTransport::new_connected(
                    req.data_rx,
                    req.connected,
                    req.credentials,
                    5,
                    req.receive_timestamp,
                    req.receive_credentials,
                );
                Ok((Transport::Dgram(transport), req.addr))
            }
            Err(TryRecvError::Empty) => Err(NetError::WouldBlock),
            Err(TryRecvError::Closed) => Err(NetError::ConnectionReset),
        }
    }

    fn shutdown(&self, _how: Shutdown) -> NetResult {
        if self.connected.read().is_none() {
            return Err(NetError::NotConnected);
        }
        Ok(())
    }

    fn try_send(&self, mut src: impl Read, options: &mut SendOptions) -> NetResult<usize> {
        // Unix datagram/seqpacket sockets do not carry out-of-band data.
        // Linux `unix_dgram_sendmsg` rejects MSG_OOB with EOPNOTSUPP.
        if options.flags.contains(crate::SendFlags::OOB) {
            return Err(NetError::OperationNotSupported);
        }
        let mut message = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match src.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => message.extend_from_slice(&buf[..n]),
                Err(error) => return Err(error.into()),
            }
        }
        let len = message.len();
        let sender = self.local_addr.read().clone();
        let mut cmsg = core::mem::take(&mut options.cmsg);
        let sender_credentials = options.sender_credentials.as_ref();
        // Declared before any socket guard: a packet rejected by a full or
        // closed queue is parked here and dropped after the guards are
        // released, because its control messages may hold the last references
        // to files passed with SCM_RIGHTS, and releasing those files can block.
        let mut rejected = Vec::new();

        // Only SOCK_DGRAM can select a destination per message. Linux
        // SOCK_SEQPACKET ignores it and sends through the connected channel.
        let target = options.to.as_ref().filter(|_| !self.is_seqpacket);
        let wake_poll = if let Some(addr) = target {
            let addr = addr.clone().into_unix()?;
            with_slot(&addr, AbstractSocketKind::Datagram, |slot| {
                if let Some(bind) = slot.dgram.lock().as_ref() {
                    if let Some(credentials) = sender_credentials.and_then(|sender| {
                        sender.for_peer(bind.receive_credentials.load(Ordering::Acquire))
                    }) {
                        cmsg.push(Box::new(SocketCmsg::Credentials(credentials.clone())));
                    }
                    let packet = Packet {
                        data: message,
                        cmsg: core::mem::take(&mut cmsg),
                        sender,
                        received_at: bind
                            .receive_timestamp
                            .load(Ordering::Acquire)
                            .then(wall_time),
                    };
                    if let Err(error) = bind.data_tx.try_send(packet) {
                        rejected.push(error.into_inner());
                        return Err(NetError::BrokenPipe);
                    }
                    Ok(bind.poll_update.clone())
                } else {
                    Err(NetError::NotConnected)
                }
            })?
        } else if let Some(chan) = self.connected.read().as_ref() {
            if let Some(credentials) = sender_credentials.and_then(|sender| {
                sender.for_peer(chan.receive_credentials.load(Ordering::Acquire))
            }) {
                cmsg.push(Box::new(SocketCmsg::Credentials(credentials.clone())));
            }
            let packet = Packet {
                data: message,
                cmsg: core::mem::take(&mut cmsg),
                sender,
                received_at: chan
                    .receive_timestamp
                    .load(Ordering::Acquire)
                    .then(wall_time),
            };
            if let Err(error) = chan.data_tx.try_send(packet) {
                rejected.push(error.into_inner());
                return Err(NetError::BrokenPipe);
            }
            chan.poll_update.clone()
        } else {
            return Err(NetError::NotConnected);
        };
        // Datagram packet is queued before waking the receiver.
        unsafe { wake_poll.wake(IoEvents::IN) };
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
            && let Some((receiver, _)) = self.data_rx.lock().as_ref()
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
        let peek = options.flags.contains(RecvFlags::PEEK);
        // Drain a packet retained by an earlier observation before the channel,
        // preserving record order.
        let mut peeked = self.peeked.lock();
        let mut packet = if let Some(p) = peeked.take() {
            p
        } else {
            let mut guard = self.data_rx.lock();
            let Some((rx, _)) = guard.as_mut() else {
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
        let receive_timestamp = self.receive_timestamp.load(Ordering::Acquire);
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
        let mut events = IoEvents::OUT;
        if let Some((rx, _)) = self.data_rx.lock().as_ref() {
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
        let receive_events = if self.is_seqpacket {
            IoEvents::IN | IoEvents::RDHUP | IoEvents::HUP
        } else {
            IoEvents::IN
        };
        let interests = events & receive_events;
        if interests.is_empty() {
            return;
        }
        if let Some((_, poll)) = self.data_rx.lock().as_ref() {
            register(poll, interests);
        }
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
        // The write lock is released before `chan` is dropped below: dropping
        // the channel releases any queued datagrams, which may hold the last
        // references to files passed with SCM_RIGHTS, and releasing those files
        // can block.
        let chan = self.connected.write().take();
        if let Some(chan) = chan {
            let peer_poll = chan.poll_update.clone();

            // Publish channel closure before a woken reader can retry. On SMP,
            // waking first lets the reader observe `Empty`, park again, and
            // miss the sender's subsequent terminal drop forever.
            drop(chan);
            if self.is_seqpacket {
                // Only connection-oriented sockets publish peer shutdown.
                unsafe {
                    peer_poll.wake(IoEvents::IN | IoEvents::OUT | IoEvents::RDHUP | IoEvents::HUP)
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::task::Wake;
    use core::{
        sync::atomic::{AtomicBool, Ordering},
        task::Waker,
    };

    use axpoll::{PollRegistrar, SharedObserver};

    use super::*;
    use crate::unix::BindSlot;

    struct PeerCloseProbe {
        receiver: async_channel::Receiver<Packet>,
        saw_closed_channel: AtomicBool,
    }

    impl Wake for PeerCloseProbe {
        fn wake(self: Arc<Self>) {
            self.saw_closed_channel
                .store(self.receiver.is_closed(), Ordering::Release);
        }
    }

    #[test]
    fn datagram_connect_does_not_lock_a_mutex_with_preemption_disabled() {
        let slot = BindSlot::default();
        let server = DgramTransport::new(1);
        server.bind(&slot, &UnixSocketAddr::Unnamed).unwrap();

        let client = DgramTransport::new(2);
        client.connect(&slot, &UnixSocketAddr::Unnamed).unwrap();
    }

    #[test]
    fn peer_channel_is_closed_before_reader_is_notified() {
        let (closing, receiver) = DgramTransport::new_pair_seqpacket(1);
        let receiver = Arc::new(receiver);
        let channel_rx = receiver.data_rx.lock().as_ref().unwrap().0.clone();
        let probe = Arc::new(PeerCloseProbe {
            receiver: channel_rx,
            saw_closed_channel: AtomicBool::new(false),
        });
        let waker = Waker::from(probe.clone());
        let mut registrar = PollRegistrar::<SharedObserver>::new(&waker);
        // SAFETY: this task-context observer remains registered until after
        // peer close; its owned channel probe does not borrow the transport.
        unsafe { receiver.register_shared(&mut registrar, IoEvents::IN) };
        drop(closing);

        assert!(probe.saw_closed_channel.load(Ordering::Acquire));
        assert!(receiver.poll().contains(IoEvents::IN));
    }

    #[test]
    fn datagram_peer_close_is_not_readable_eof() {
        let (closing, receiver) = DgramTransport::new_pair(1);
        drop(closing);

        assert!(
            !receiver
                .poll()
                .intersects(IoEvents::IN | IoEvents::RDHUP | IoEvents::HUP)
        );
    }

    #[test]
    fn seqpacket_close_wakes_terminal_only_waiters() {
        for interest in [IoEvents::RDHUP, IoEvents::HUP] {
            let (closing, receiver) = DgramTransport::new_pair_seqpacket(1);
            let probe = Arc::new(PeerCloseProbe {
                receiver: receiver.data_rx.lock().as_ref().unwrap().0.clone(),
                saw_closed_channel: AtomicBool::new(false),
            });
            let waker = Waker::from(probe.clone());
            let mut registrar = PollRegistrar::<SharedObserver>::new(&waker);
            // SAFETY: the local registrar owns cancellation and is dropped
            // before the receiver; notification only inspects the channel.
            unsafe { receiver.register_shared(&mut registrar, interest) };
            drop(closing);

            assert!(
                probe.saw_closed_channel.load(Ordering::Acquire),
                "{interest:?}"
            );
            for _ in 0..2 {
                assert!(
                    receiver
                        .poll()
                        .contains(IoEvents::IN | IoEvents::RDHUP | IoEvents::HUP)
                );
            }
        }
    }
}
