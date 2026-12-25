//! Unix stream transport.
//!
//! Stream sockets are implemented as paired byte rings with a shared
//! shutdown mask and a small cmsg side channel. Listening sockets enqueue connection
//! requests in the Unix namespace, and accepted sockets receive one half of a
//! connected channel pair.
//!
//! # Channel Layout
//!
//! A connected pair is two unidirectional byte rings plus one shared shutdown mask.
//! Each endpoint writes into one ring and reads from the other. This mirrors the
//! full-duplex behavior of Unix stream sockets without involving smoltcp.
//!
//! # Ancillary Data
//!
//! cmsg data is attached to byte ranges rather than individual bytes. The
//! receiver delivers a cmsg when it reaches the first byte of the send call that
//! carried it, and recv may stop at a cmsg boundary so the next recvmsg starts
//! with the next message's ancillary data.

use alloc::{
    boxed::Box,
    collections::VecDeque,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, Ordering};

use ax_io::{IoBuf, Read, Write};
use ax_sync::RawSpinLock;
use axpoll::{ExclusiveRegistrationSink, IoEvents, Pollable, SharedRegistrationSink};
use axpoll_set::PollSet;
use ringbuf::{
    HeapCons, HeapProd, HeapRb,
    traits::{Consumer, Observer, Producer, Split},
    wrap::Wrap,
};

use crate::{
    CMsgData, NetError, NetResult, RecvOptions, SendOptions, Shutdown,
    general::GeneralOptions,
    options::{Configurable, GetSocketOption, SetSocketOption, UnixCredentials},
    unix::{Transport, TransportOps, UnixSocketAddr},
};

const BUF_SIZE: usize = 64 * 1024;

/// Side of a connection.
#[derive(Copy, Clone)]
enum Side {
    A,
    B,
}

impl Side {
    fn peer(self) -> Self {
        match self {
            Side::A => Side::B,
            Side::B => Side::A,
        }
    }

    fn rx(self) -> u8 {
        match self {
            Side::A => 1,
            Side::B => 4,
        }
    }

    fn tx(self) -> u8 {
        match self {
            Side::A => 2,
            Side::B => 8,
        }
    }

    fn reset(self) -> u8 {
        match self {
            Side::A => 16,
            Side::B => 32,
        }
    }

    fn directions(self, mask: u8) -> Directions {
        Directions {
            rx: (self.rx() | self.peer().tx()) & mask != 0,
            tx: (self.tx() | self.peer().rx()) & mask != 0,
        }
    }
}

/// Bits 0..4 are local A_RX, A_TX, B_RX, B_TX requests. Bits 4..6 signal
/// resets and bits 6..8 record their consumption. All changes are monotonic.
#[derive(Default)]
struct ConnectionShutdownState {
    mask: core::sync::atomic::AtomicU8,
}

impl ConnectionShutdownState {
    fn publish(&self, bits: u8) -> (u8, u8) {
        let before = self.mask.fetch_or(bits, Ordering::AcqRel);
        let after = before | bits;
        (before, after)
    }

    fn load(&self) -> u8 {
        self.mask.load(Ordering::Acquire)
    }
}

/// Effective closure after mirroring peer requests.
#[derive(Copy, Clone)]
struct Directions {
    rx: bool,
    tx: bool,
}

impl Side {
    // The upper two bits acknowledge the corresponding one-shot reset.
    fn reset_pending(self, mask: u8) -> bool {
        mask & self.reset() != 0 && mask & (self.reset() << 2) == 0
    }

    fn transitions(self, old: u8, new: u8) -> IoEvents {
        let before = self.directions(old);
        let after = self.directions(new);
        let mut events = IoEvents::empty();
        if !before.rx && after.rx {
            events |= IoEvents::IN | IoEvents::RDHUP;
        }
        if !before.tx && after.tx {
            // A blocked sender must retry to observe EPIPE, even on a full ring.
            events |= IoEvents::OUT;
        }
        if after.rx && after.tx && !(before.rx && before.tx) {
            events |= IoEvents::HUP;
        }
        if self.reset_pending(new) && !self.reset_pending(old) {
            events |= IoEvents::ERR;
        }
        events
    }
}

/// Connection identity and registrations survive detachment of the data queues.
struct Endpoint {
    side: Side,
    state: Arc<ConnectionShutdownState>,
    channel: Option<Channel>,
    tx_ring: Weak<HeapRb<u8>>,
    poll_update: Arc<PollSet>,
    peer_poll_update: Arc<PollSet>,
    peer_credentials: UnixCredentials,
}

impl Endpoint {
    fn publish(&self, how: Shutdown, reset_peer: bool) -> ShutdownWake {
        let mut bits = 0;
        if how.has_read() {
            bits |= self.side.rx();
        }
        if how.has_write() {
            bits |= self.side.tx();
        }
        if reset_peer {
            bits |= self.side.peer().reset();
        }
        let (old, new) = self.state.publish(bits);
        ShutdownWake {
            local: (self.poll_update.clone(), self.side.transitions(old, new)),
            peer: (
                self.peer_poll_update.clone(),
                self.side.peer().transitions(old, new),
            ),
        }
    }

    fn detach_if_drained(&mut self) -> Option<Channel> {
        // Mirrored shutdown alone must never discard this endpoint's data or rights.
        let both = self.side.rx() | self.side.tx();
        if self.state.load() & both == both && self.channel.as_ref()?.rx.is_empty() {
            self.channel.take()
        } else {
            None
        }
    }

    fn recv_empty(&self, mask: u8) -> NetResult<usize> {
        if self.side.reset_pending(mask) {
            self.state.publish(self.side.reset() << 2);
            Err(NetError::ConnectionReset)
        } else if self.side.directions(mask).rx {
            Ok(0)
        } else {
            Err(NetError::WouldBlock)
        }
    }
}

struct ShutdownWake {
    local: (Arc<PollSet>, IoEvents),
    peer: (Arc<PollSet>, IoEvents),
}

impl ShutdownWake {
    fn notify(self) {
        for (poll, events) in [self.local, self.peer] {
            if !events.is_empty() {
                unsafe { poll.wake(events) };
            }
        }
    }
}

/// One pending cmsg batch carried across a Unix stream socketpair.
///
/// `start_byte` is the 1-based cumulative tx-byte offset of the first
/// byte of the send that carried this cmsg.  `end_byte` is the (1-based
/// inclusive) offset of the last byte of that same send.  These bound
/// the "message" that the cmsg belongs to.
///
/// On the recv side, `start_byte` is used to release the cmsg once the
/// consumer has read at least `start_byte` bytes (Linux's "cmsg
/// delivered with the first byte of its message").  `end_byte` caps a
/// recv at the end of the current cmsg-bearing message so the next
/// recvmsg starts cleanly at the next message.
struct PendingCmsg {
    start_byte: u64,
    end_byte: u64,
    cmsg: Vec<CMsgData>,
}

type CmsgQueue = Arc<RawSpinLock<VecDeque<PendingCmsg>>>;

fn new_uni_channel() -> (HeapProd<u8>, HeapCons<u8>) {
    let rb = HeapRb::new(BUF_SIZE);
    rb.split()
}
fn new_channels(
    credentials: UnixCredentials,
    first_receive_credentials: Arc<AtomicBool>,
    second_receive_credentials: Arc<AtomicBool>,
) -> (Endpoint, Endpoint) {
    let (client_tx, server_rx) = new_uni_channel();
    let (server_tx, client_rx) = new_uni_channel();
    // Per-endpoint wait sets, so I/O wakes only the peer, as on Linux.
    let client_poll = Arc::new(PollSet::new());
    let server_poll = Arc::new(PollSet::new());
    let c2s_cmsg = CmsgQueue::default();
    let s2c_cmsg = CmsgQueue::default();
    let state = Arc::new(ConnectionShutdownState::default());
    (
        Endpoint {
            side: Side::A,
            state: state.clone(),
            tx_ring: Arc::downgrade(client_tx.rb_ref()),
            channel: Some(Channel {
                tx: client_tx,
                rx: client_rx,
                tx_cmsg: c2s_cmsg.clone(),
                rx_cmsg: s2c_cmsg.clone(),
                tx_bytes_total: 0,
                rx_bytes_total: 0,
                peer_receive_credentials: second_receive_credentials,
            }),
            poll_update: client_poll.clone(),
            peer_poll_update: server_poll.clone(),
            peer_credentials: credentials.clone(),
        },
        Endpoint {
            side: Side::B,
            state,
            tx_ring: Arc::downgrade(server_tx.rb_ref()),
            channel: Some(Channel {
                tx: server_tx,
                rx: server_rx,
                tx_cmsg: s2c_cmsg,
                rx_cmsg: c2s_cmsg,
                tx_bytes_total: 0,
                rx_bytes_total: 0,
                peer_receive_credentials: first_receive_credentials,
            }),
            poll_update: server_poll,
            peer_poll_update: client_poll,
            peer_credentials: credentials,
        },
    )
}

struct Channel {
    tx: HeapProd<u8>,
    rx: HeapCons<u8>,
    /// Cmsg queue for the outgoing direction. On sendmsg we push a
    /// `PendingCmsg` covering the byte range of the call. The peer's
    /// recvmsg drains entries whose `start_byte` has been consumed.
    tx_cmsg: CmsgQueue,
    /// Cmsg queue for the incoming direction. Entries with
    /// `start_byte <= rx_bytes_total` are ready to deliver.
    rx_cmsg: CmsgQueue,
    /// Cumulative byte counter for the tx direction.
    tx_bytes_total: u64,
    /// Cumulative byte counter for the rx direction.
    rx_bytes_total: u64,
    /// Peer receiver's `SO_PASSCRED` state.
    peer_receive_credentials: Arc<AtomicBool>,
}

pub struct Bind {
    /// New connections are sent to this channel.
    conn_tx: async_channel::Sender<ConnRequest>,
    poll_new_conn: Arc<PollSet>,
    /// Shared listener state published by `listen`.
    listening: Arc<AtomicBool>,
    /// Credentials of the process that created the listening transport.
    credentials: UnixCredentials,
    /// Receiver passcred state inherited by accepted transports.
    receive_credentials: Arc<AtomicBool>,
}
impl Bind {
    fn connect(
        &self,
        local_addr: UnixSocketAddr,
        credentials: UnixCredentials,
        client_receive_credentials: Arc<AtomicBool>,
    ) -> NetResult<(Endpoint, Arc<PollSet>)> {
        if !self.listening.load(Ordering::Acquire) {
            return Err(NetError::ConnectionRefused);
        }
        let server_receive_credentials = Arc::new(AtomicBool::new(
            self.receive_credentials.load(Ordering::Acquire),
        ));
        let (mut client_chan, mut server_chan) = new_channels(
            UnixCredentials::new(0),
            client_receive_credentials,
            server_receive_credentials.clone(),
        );
        client_chan.peer_credentials = self.credentials.clone();
        server_chan.peer_credentials = credentials.clone();
        self.conn_tx
            .try_send(ConnRequest {
                endpoint: server_chan,
                addr: local_addr,
                credentials,
                receive_credentials: server_receive_credentials,
            })
            .map_err(|_| NetError::ConnectionRefused)?;
        // The caller wakes accept waiters after publishing the client endpoint
        // and releasing namespace, bind-slot, and transport locks.
        Ok((client_chan, self.poll_new_conn.clone()))
    }
}

struct ConnRequest {
    /// Server-side channel half created for accept().
    endpoint: Endpoint,
    /// Client address reported to accept().
    addr: UnixSocketAddr,
    /// Client identity used for peer credentials.
    credentials: UnixCredentials,
    /// Passcred state owned by the accepted server socket.
    receive_credentials: Arc<AtomicBool>,
}

/// Stream transport for Unix domain sockets.
pub struct StreamTransport {
    /// Connected endpoint, if this endpoint is connected or accepted.
    endpoint: RawSpinLock<Option<Endpoint>>,
    /// Listener receive queue installed by bind/listen.
    conn_rx: RawSpinLock<Option<(async_channel::Receiver<ConnRequest>, Arc<PollSet>)>>,
    /// True after `listen` publishes the bound endpoint for connection attempts.
    listening: Arc<AtomicBool>,
    /// Poll set for local stream state.
    poll_state: PollSet,
    /// Shared socket options.
    general: GeneralOptions,
    /// Per-receiver `SO_PASSCRED` state.
    receive_credentials: Arc<AtomicBool>,
    /// Creator identity used for credentials.
    credentials: UnixCredentials,
}
impl StreamTransport {
    /// Create a new unconnected stream transport.
    pub fn new(credentials: impl Into<UnixCredentials>) -> Self {
        StreamTransport::new_endpoint(None, credentials.into(), Arc::new(AtomicBool::new(false)))
    }

    fn new_endpoint(
        endpoint: Option<Endpoint>,
        credentials: UnixCredentials,
        receive_credentials: Arc<AtomicBool>,
    ) -> Self {
        StreamTransport {
            endpoint: RawSpinLock::new(endpoint),
            conn_rx: RawSpinLock::new(None),
            listening: Arc::new(AtomicBool::new(false)),
            poll_state: PollSet::new(),
            general: GeneralOptions::new(1, 1, 0), // SOCK_STREAM
            receive_credentials,
            credentials,
        }
    }

    /// Create a connected pair of stream transports.
    pub fn new_pair(credentials: impl Into<UnixCredentials>) -> (Self, Self) {
        let credentials = credentials.into();
        let credentials1 = Arc::new(AtomicBool::new(false));
        let credentials2 = Arc::new(AtomicBool::new(false));
        let (chan1, chan2) = new_channels(
            credentials.clone(),
            credentials1.clone(),
            credentials2.clone(),
        );
        let transport1 =
            StreamTransport::new_endpoint(Some(chan1), credentials.clone(), credentials1);
        let transport2 = StreamTransport::new_endpoint(Some(chan2), credentials, credentials2);
        (transport1, transport2)
    }

    pub(super) fn wake_connected(&self) {
        // Connection state is published before waking local poll waiters.
        unsafe { self.poll_state.wake(IoEvents::IN | IoEvents::OUT) };
    }
}

impl Configurable for StreamTransport {
    fn get_option_inner(&self, opt: &mut GetSocketOption) -> NetResult<bool> {
        use GetSocketOption as O;

        if self.general.get_option_inner(opt)? {
            return Ok(true);
        }

        match opt {
            O::SendBuffer(size) => {
                **size = BUF_SIZE;
            }
            O::PassCredentials(enabled) => {
                **enabled = self.receive_credentials.load(Ordering::Acquire);
            }
            O::PeerCredentials(cred) => {
                let peer_credentials = self.endpoint.lock().as_ref().map_or_else(
                    || self.credentials.clone(),
                    |chan| chan.peer_credentials.clone(),
                );
                **cred = peer_credentials;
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
            _ => return Ok(false),
        }
        Ok(true)
    }
}
impl TransportOps for StreamTransport {
    fn bind(&self, slot: &super::BindSlot, _local_addr: &UnixSocketAddr) -> NetResult<()> {
        let mut slot = slot.stream.lock();
        if slot.is_some() {
            return Err(NetError::AddrInUse);
        }
        let mut guard = self.conn_rx.lock();
        if guard.is_some() {
            return Err(NetError::InvalidInput);
        }
        let (tx, rx) = async_channel::unbounded();
        let poll = Arc::new(PollSet::new());
        *slot = Some(Bind {
            conn_tx: tx,
            poll_new_conn: poll.clone(),
            listening: self.listening.clone(),
            credentials: self.credentials.clone(),
            receive_credentials: self.receive_credentials.clone(),
        });
        *guard = Some((rx, poll));
        drop(guard);
        drop(slot);
        // Bind state is published before waking poll waiters.
        unsafe { self.poll_state.wake(IoEvents::IN | IoEvents::OUT) };
        Ok(())
    }

    fn listen(&self) -> NetResult<()> {
        if self.conn_rx.lock().is_none() {
            return Err(NetError::InvalidInput);
        }
        self.listening.store(true, Ordering::Release);
        Ok(())
    }

    fn is_listening(&self) -> bool {
        self.listening.load(Ordering::Acquire)
    }

    fn connect(
        &self,
        slot: &super::BindSlot,
        local_addr: &UnixSocketAddr,
    ) -> NetResult<Option<Arc<PollSet>>> {
        let mut guard = self.endpoint.lock();
        if guard.is_some() {
            return Err(NetError::AlreadyConnected);
        }
        let (endpoint, accept_poll) = {
            let slot = slot.stream.lock();
            slot.as_ref().ok_or(NetError::NotConnected)?.connect(
                local_addr.clone(),
                self.credentials.clone(),
                self.receive_credentials.clone(),
            )?
        };
        *guard = Some(endpoint);
        Ok(Some(accept_poll))
    }

    fn try_accept(&self) -> NetResult<(Transport, UnixSocketAddr)> {
        if !self.is_listening() {
            return Err(NetError::InvalidInput);
        }
        let Some((rx, _)) = self.conn_rx.lock().clone() else {
            // Not a listening socket: accept requires a prior listen(). Linux
            // returns EINVAL for accept on a non-listening socket.
            return Err(NetError::InvalidInput);
        };
        match rx.try_recv() {
            Ok(ConnRequest {
                endpoint,
                addr: peer_addr,
                credentials,
                receive_credentials,
            }) => Ok((
                Transport::Stream(StreamTransport::new_endpoint(
                    Some(endpoint),
                    credentials,
                    receive_credentials,
                )),
                peer_addr,
            )),
            Err(async_channel::TryRecvError::Empty) => Err(NetError::WouldBlock),
            Err(async_channel::TryRecvError::Closed) => Err(NetError::ConnectionReset),
        }
    }

    fn try_send(&self, mut src: impl Read + IoBuf, options: &mut SendOptions) -> NetResult<usize> {
        if options.to.is_some() {
            return Err(NetError::InvalidInput);
        }
        let size = src.remaining();
        if size == 0 {
            return Ok(0);
        }

        let mut wake_poll = None;
        let mut guard = self.endpoint.lock();
        let result = {
            let ep = guard.as_mut().ok_or(NetError::NotConnected)?;
            if ep.side.directions(ep.state.load()).tx {
                return Err(NetError::BrokenPipe);
            }
            let chan = ep.channel.as_mut().ok_or(NetError::BrokenPipe)?;

            let count = {
                let (left, right) = chan.tx.vacant_slices_mut();
                let mut count = src.read(unsafe { left.assume_init_mut() })?;
                if count >= left.len() {
                    count += src.read(unsafe { right.assume_init_mut() })?;
                }
                count
            };
            if count == 0 {
                Err(NetError::WouldBlock)
            } else {
                if let Some(credentials) = options.sender_credentials.as_ref().and_then(|sender| {
                    sender.for_peer(chan.peer_receive_credentials.load(Ordering::Acquire))
                }) {
                    options.cmsg.push(Box::new(crate::SocketCmsg::Credentials(
                        credentials.clone(),
                    )));
                }
                let cmsg = core::mem::take(&mut options.cmsg);
                if !cmsg.is_empty() {
                    chan.tx_cmsg.lock().push_back(PendingCmsg {
                        start_byte: chan.tx_bytes_total.saturating_add(1),
                        end_byte: chan.tx_bytes_total.saturating_add(count as u64),
                        cmsg,
                    });
                }
                chan.tx_bytes_total = chan.tx_bytes_total.saturating_add(count as u64);
                // Publish bytes only after their ancillary records are visible.
                unsafe { chan.tx.advance_write_index(count) };
                wake_poll = Some(ep.peer_poll_update.clone());
                Ok(count)
            }
        };
        drop(guard);
        if let Some(poll) = wake_poll {
            // Peer-visible bytes and cmsg state are published before wake.
            unsafe { poll.wake(IoEvents::IN) };
        }
        result
    }

    fn recv_available(&self) -> NetResult<usize> {
        if self.is_listening() {
            return Err(NetError::InvalidInput);
        }
        Ok(self
            .endpoint
            .lock()
            .as_ref()
            .and_then(|endpoint| endpoint.channel.as_ref())
            .map_or(0, |channel| channel.rx.occupied_len()))
    }

    fn try_recv(&self, mut dst: impl Write, options: &mut RecvOptions) -> NetResult<usize> {
        let peek = options.flags.contains(crate::RecvFlags::PEEK);
        let mut guard = self.endpoint.lock();
        let ep = guard.as_mut().ok_or(NetError::NotConnected)?;
        let mask = ep.state.load();
        let Some(chan) = ep.channel.as_mut() else {
            return ep.recv_empty(mask);
        };
        let available = chan.rx.occupied_len();
        if available == 0 {
            return ep.recv_empty(mask);
        }
        // Snapshot the published bytes before inspecting the cmsg queue. A
        // concurrent send must not extend this read past a new cmsg boundary.
        let cap = chan.rx_cmsg.lock().front().map_or(available, |front| {
            available.min(front.end_byte.saturating_sub(chan.rx_bytes_total) as usize)
        });
        let count = {
            let (left, right) = chan.rx.as_slices();
            let left_cap = cap.min(left.len());
            let mut count = dst.write(&left[..left_cap])?;
            if count == left_cap && count < cap {
                count += dst.write(&right[..cap - count])?;
            }
            if !peek {
                unsafe { chan.rx.advance_read_index(count) };
            }
            count
        };
        if count == 0 {
            return Ok(0);
        }
        let ready_upto = chan.rx_bytes_total.saturating_add(count as u64);
        let mut discarded = Vec::new();
        {
            let mut q = chan.rx_cmsg.lock();
            if peek {
                if let Some(dst) = options.cmsg.as_deref_mut() {
                    for entry in q.iter().take_while(|e| e.start_byte <= ready_upto) {
                        dst.extend(entry.cmsg.iter().map(|c| c.clone_box()));
                    }
                }
                return Ok(count);
            }
            chan.rx_bytes_total = ready_upto;
            while q.front().is_some_and(|e| e.start_byte <= ready_upto) {
                let entry = q.pop_front().unwrap();
                if let Some(dst) = options.cmsg.as_deref_mut() {
                    dst.extend(entry.cmsg);
                } else {
                    discarded.push(entry);
                }
            }
        }
        let poll = ep.peer_poll_update.clone();
        let taken = ep.detach_if_drained();
        drop(guard);
        unsafe { poll.wake(IoEvents::OUT) };
        drop(taken);
        drop(discarded);
        Ok(count)
    }

    fn shutdown(&self, how: Shutdown) -> NetResult<()> {
        let mut guard = self.endpoint.lock();
        let Some(ep) = guard.as_mut() else {
            return Err(NetError::NotConnected);
        };
        let wake = ep.publish(how, false);
        let taken = ep.detach_if_drained();
        drop(guard);
        wake.notify();
        // SCM_RIGHTS destructors can block or re-enter socket code.
        drop(taken);
        Ok(())
    }
}

impl Pollable for StreamTransport {
    fn poll(&self) -> IoEvents {
        let mut events = IoEvents::empty();
        let guard = self.endpoint.lock();
        if let Some(ep) = guard.as_ref() {
            let mask = ep.state.load();
            let closed = ep.side.directions(mask);
            let data = ep.channel.as_ref().is_some_and(|c| !c.rx.is_empty());
            events.set(IoEvents::IN, data || closed.rx);
            events.set(IoEvents::RDHUP, closed.rx);
            events.set(IoEvents::HUP, closed.rx && closed.tx);
            events.set(IoEvents::ERR, ep.side.reset_pending(mask));
            // A detached sender can still have outstanding data at the peer.
            let writable = ep
                .tx_ring
                .upgrade()
                .is_none_or(|tx| !tx.read_is_held() || !tx.is_full());
            events.set(IoEvents::OUT, writable);
        } else if let Some((rx, _)) = self.conn_rx.lock().as_ref() {
            events.set(IoEvents::IN, !rx.is_empty());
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

impl StreamTransport {
    fn register_poll_sources(
        &self,
        events: IoEvents,
        mut register: impl FnMut(&PollSet, IoEvents),
    ) {
        let endpoint_poll = if events.intersects(
            IoEvents::IN | IoEvents::OUT | IoEvents::RDHUP | IoEvents::HUP | IoEvents::ERR,
        ) {
            self.endpoint
                .lock()
                .as_ref()
                .map(|chan| chan.poll_update.clone())
        } else {
            None
        };
        if let Some(poll) = endpoint_poll {
            register(&poll, events);
        } else if let Some((_, poll_new_conn)) = self.conn_rx.lock().as_ref()
            && events.contains(IoEvents::IN)
        {
            register(poll_new_conn, IoEvents::IN);
        }
        register(&self.poll_state, events);
    }
}

impl Drop for StreamTransport {
    fn drop(&mut self) {
        let mut guard = self.endpoint.lock();
        let closing = guard.take().map(|ep| {
            let unread = ep.channel.as_ref().is_some_and(|c| !c.rx.is_empty());
            let wake = ep.publish(Shutdown::Both, unread);
            (ep, wake)
        });
        drop(guard);
        if let Some((ep, wake)) = closing {
            drop(ep);
            wake.notify();
        }
        // Queued endpoints have no StreamTransport yet. Close the queue first
        // so racing connects either fail or are included in this drain.
        let listener = self.conn_rx.lock().take();
        if let Some((rx, _)) = listener {
            self.listening.store(false, Ordering::Release);
            rx.close();
            while let Ok(req) = rx.try_recv() {
                let wake = req.endpoint.publish(Shutdown::Both, true);
                drop(req);
                wake.notify();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::task::Wake;
    use core::{
        sync::atomic::{AtomicUsize, Ordering},
        task::Waker,
    };

    use axpoll::{PollRegistrar, SharedObserver};

    use super::*;

    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    struct Observer {
        count: Arc<WakeCount>,
        _registrar: PollRegistrar<SharedObserver>,
    }

    impl Observer {
        fn woke(&self) -> usize {
            self.count.0.load(Ordering::Acquire)
        }
    }

    fn observe(transport: &StreamTransport, events: IoEvents) -> Observer {
        let count = Arc::new(WakeCount(AtomicUsize::new(0)));
        let waker = Waker::from(count.clone());
        let mut registrar = PollRegistrar::<SharedObserver>::new(&waker);
        // SAFETY: the registrar is owned by the returned observer, which every
        // test drops before the transport it watches.
        unsafe { transport.register_shared(&mut registrar, events) };
        Observer {
            count,
            _registrar: registrar,
        }
    }

    #[test]
    fn send_wakes_only_the_peer_reader() {
        let (writer, reader) = StreamTransport::new_pair(1);
        let writer_out = observe(&writer, IoEvents::OUT);
        let reader_in = observe(&reader, IoEvents::IN);
        let reader_out = observe(&reader, IoEvents::OUT);

        let sent = writer
            .try_send(&b"ping"[..], &mut SendOptions::default())
            .unwrap();
        assert_eq!(sent, 4);

        assert_eq!(reader_in.woke(), 1);
        assert_eq!(writer_out.woke(), 0, "send re-armed the writer's own OUT");
        assert_eq!(
            reader_out.woke(),
            0,
            "incoming data re-armed the reader's OUT"
        );
    }

    #[test]
    fn recv_wakes_only_the_peer_writer() {
        let (writer, reader) = StreamTransport::new_pair(1);
        writer
            .try_send(&b"ping"[..], &mut SendOptions::default())
            .unwrap();
        let writer_out = observe(&writer, IoEvents::OUT);
        let reader_out = observe(&reader, IoEvents::OUT);

        let mut buf = [0u8; 4];
        let received = reader
            .try_recv(&mut buf[..], &mut RecvOptions::default())
            .unwrap();
        assert_eq!(received, 4);

        assert_eq!(writer_out.woke(), 1);
        assert_eq!(reader_out.woke(), 0, "recv re-armed the reader's own OUT");
    }

    #[test]
    fn write_shutdown_and_drop_wake_the_peer() {
        let (writer, reader) = StreamTransport::new_pair(1);
        let reader_hup = observe(&reader, IoEvents::IN | IoEvents::RDHUP);
        let full_hup = observe(&reader, IoEvents::HUP);
        writer.shutdown(Shutdown::Write).unwrap();
        assert_eq!(reader_hup.woke(), 1);
        assert_eq!(full_hup.woke(), 0);
        writer.shutdown(Shutdown::Read).unwrap();
        assert_eq!(full_hup.woke(), 1);

        let (closing, peer) = StreamTransport::new_pair(1);
        let peer_hup = observe(&peer, IoEvents::IN | IoEvents::RDHUP);
        drop(closing);
        assert_eq!(peer_hup.woke(), 1);
    }

    #[test]
    fn hup_only_observers_wake_once_on_second_write_shutdown() {
        let (writer, reader) = StreamTransport::new_pair(1);
        let writer_hup = observe(&writer, IoEvents::HUP);
        let reader_hup = observe(&reader, IoEvents::HUP);

        writer.shutdown(Shutdown::Write).unwrap();
        assert_eq!(writer_hup.woke(), 0);
        assert_eq!(reader_hup.woke(), 0);

        reader.shutdown(Shutdown::Write).unwrap();
        assert_eq!(writer_hup.woke(), 1);
        assert_eq!(reader_hup.woke(), 1);

        assert!(writer.poll().contains(IoEvents::HUP));
        assert!(reader.poll().contains(IoEvents::HUP));

        writer.shutdown(Shutdown::Write).unwrap();
        reader.shutdown(Shutdown::Write).unwrap();
        assert_eq!(writer_hup.woke(), 1);
        assert_eq!(reader_hup.woke(), 1);
    }

    #[test]
    fn concurrent_shutdown_write_from_both_sides() {
        let (writer, reader) = StreamTransport::new_pair(1);
        let writer_hup = observe(&writer, IoEvents::HUP);
        let reader_hup = observe(&reader, IoEvents::HUP);

        let start = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            s.spawn(|| {
                start.wait();
                writer.shutdown(Shutdown::Write).unwrap();
            });
            s.spawn(|| {
                start.wait();
                reader.shutdown(Shutdown::Write).unwrap();
            });
        });

        assert_eq!(writer_hup.woke(), 1);
        assert_eq!(reader_hup.woke(), 1);
        assert!(writer.poll().contains(IoEvents::HUP));
        assert!(reader.poll().contains(IoEvents::HUP));
    }

    #[test]
    fn listener_drop_resets_queued_client() {
        let slot = crate::unix::BindSlot::default();
        let listener = StreamTransport::new(1);
        listener.bind(&slot, &UnixSocketAddr::Unnamed).unwrap();
        listener.listen().unwrap();
        let client = StreamTransport::new(1);
        client.connect(&slot, &UnixSocketAddr::Unnamed).unwrap();
        let hup = observe(&client, IoEvents::HUP);
        drop(listener);
        assert_eq!(hup.woke(), 1);
        assert!(client.poll().contains(IoEvents::HUP | IoEvents::ERR));
    }

    #[test]
    fn queued_control_message_survives_mirrored_shutdown() {
        let (writer, reader) = StreamTransport::new_pair(1);
        let mut send = SendOptions::default();
        send.cmsg.push(Box::new(crate::SocketCmsg::Credentials(
            UnixCredentials::new(1),
        )));
        writer.try_send(&b"x"[..], &mut send).unwrap();
        writer.shutdown(Shutdown::Write).unwrap();
        reader.shutdown(Shutdown::Write).unwrap();
        let mut data = [0];
        let mut control = Vec::new();
        let mut recv = RecvOptions {
            cmsg: Some(&mut control),
            ..Default::default()
        };
        assert_eq!(reader.try_recv(&mut data[..], &mut recv).unwrap(), 1);
        assert_eq!(data, *b"x");
        assert_eq!(reader.try_recv(&mut data[..], &mut recv).unwrap(), 0);
        assert_eq!(control.len(), 1);
    }
}
