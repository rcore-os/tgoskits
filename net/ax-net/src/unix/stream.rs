//! Unix stream transport.
//!
//! Stream sockets are implemented as paired byte rings with explicit close
//! flags and a small cmsg side channel. Listening sockets enqueue connection
//! requests in the Unix namespace, and accepted sockets receive one half of a
//! connected channel pair.
//!
//! # Channel Layout
//!
//! A connected pair is two unidirectional byte rings plus shared close flags.
//! Each endpoint writes into one ring and reads from the other. This mirrors the
//! full-duplex behavior of Unix stream sockets without involving smoltcp.
//!
//! # Ancillary Data
//!
//! cmsg data is attached to byte ranges rather than individual bytes. The
//! receiver delivers a cmsg when it reaches the first byte of the send call that
//! carried it, and recv may stop at a cmsg boundary so the next recvmsg starts
//! with the next message's ancillary data.

use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use ax_io::{IoBuf, Read, Write};
use ax_sync::RawSpinLock;
use axpoll::{ExclusiveRegistrationSink, IoEvents, Pollable, SharedRegistrationSink};
use axpoll_set::PollSet;
use ringbuf::{
    HeapCons, HeapProd, HeapRb,
    traits::{Consumer, Observer, Producer, Split},
};

use crate::{
    CMsgData, NetError, NetResult, RecvOptions, SendOptions, Shutdown,
    general::GeneralOptions,
    options::{Configurable, GetSocketOption, SetSocketOption, UnixCredentials},
    unix::{Transport, TransportOps, UnixSocketAddr},
};

const BUF_SIZE: usize = 64 * 1024;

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
) -> (Channel, Channel) {
    let (client_tx, server_rx) = new_uni_channel();
    let (server_tx, client_rx) = new_uni_channel();
    // Per-endpoint wait sets, so I/O wakes only the peer, as on Linux.
    let client_poll = Arc::new(PollSet::new());
    let server_poll = Arc::new(PollSet::new());
    let c2s_cmsg = CmsgQueue::default();
    let s2c_cmsg = CmsgQueue::default();
    // Cross-wired close flags: each side's my_tx_closed is the other's peer_tx_closed.
    let client_tx_closed = Arc::new(AtomicBool::new(false));
    let server_tx_closed = Arc::new(AtomicBool::new(false));
    (
        Channel {
            tx: client_tx,
            rx: client_rx,
            tx_cmsg: c2s_cmsg.clone(),
            rx_cmsg: s2c_cmsg.clone(),
            tx_bytes_total: 0,
            rx_bytes_total: 0,
            my_tx_closed: client_tx_closed.clone(),
            peer_tx_closed: server_tx_closed.clone(),
            poll_update: client_poll.clone(),
            peer_poll_update: server_poll.clone(),
            peer_credentials: credentials.clone(),
            peer_receive_credentials: second_receive_credentials,
        },
        Channel {
            tx: server_tx,
            rx: server_rx,
            tx_cmsg: s2c_cmsg,
            rx_cmsg: c2s_cmsg,
            tx_bytes_total: 0,
            rx_bytes_total: 0,
            my_tx_closed: server_tx_closed,
            peer_tx_closed: client_tx_closed,
            poll_update: server_poll,
            peer_poll_update: client_poll,
            peer_credentials: credentials,
            peer_receive_credentials: first_receive_credentials,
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
    /// Set to true by our Drop before waking the peer.
    my_tx_closed: Arc<AtomicBool>,
    /// Set to true by the peer's Drop before it wakes us.
    peer_tx_closed: Arc<AtomicBool>,
    poll_update: Arc<PollSet>,
    /// The peer endpoint's `poll_update`.
    peer_poll_update: Arc<PollSet>,
    peer_credentials: UnixCredentials,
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
    ) -> NetResult<(Channel, Arc<PollSet>)> {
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
                channel: server_chan,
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
    channel: Channel,
    /// Client address reported to accept().
    addr: UnixSocketAddr,
    /// Client identity used for peer credentials.
    credentials: UnixCredentials,
    /// Passcred state owned by the accepted server socket.
    receive_credentials: Arc<AtomicBool>,
}

/// Stream transport for Unix domain sockets.
pub struct StreamTransport {
    /// Connected channel, if this endpoint is connected or accepted.
    channel: RawSpinLock<Option<Channel>>,
    /// Listener receive queue installed by bind/listen.
    conn_rx: RawSpinLock<Option<(async_channel::Receiver<ConnRequest>, Arc<PollSet>)>>,
    /// True after `listen` publishes the bound endpoint for connection attempts.
    listening: Arc<AtomicBool>,
    /// Serializes the `rx_closed`/`listening` transitions of `listen` and
    /// read-side `shutdown`. Without a shared boundary a `listen()` that sampled
    /// `rx_closed == false` could re-publish the listener after `shutdown()`
    /// returned (Linux orders both under `unix_state_lock`).
    listen_gate: RawSpinLock<()>,
    /// Poll set for local stream state.
    poll_state: PollSet,
    /// Shared socket options.
    general: GeneralOptions,
    /// Per-receiver `SO_PASSCRED` state.
    receive_credentials: Arc<AtomicBool>,
    /// Creator identity used for credentials.
    credentials: UnixCredentials,
    /// Public receive-half shutdown flag.
    rx_closed: AtomicBool,
    /// Public transmit-half shutdown flag.
    tx_closed: AtomicBool,
}
impl StreamTransport {
    /// Create a new unconnected stream transport.
    pub fn new(credentials: impl Into<UnixCredentials>) -> Self {
        StreamTransport::new_channel(None, credentials.into(), Arc::new(AtomicBool::new(false)))
    }

    fn new_channel(
        channel: Option<Channel>,
        credentials: UnixCredentials,
        receive_credentials: Arc<AtomicBool>,
    ) -> Self {
        StreamTransport {
            channel: RawSpinLock::new(channel),
            conn_rx: RawSpinLock::new(None),
            listening: Arc::new(AtomicBool::new(false)),
            listen_gate: RawSpinLock::new(()),
            poll_state: PollSet::new(),
            general: GeneralOptions::new(1, 1, 0), // SOCK_STREAM
            receive_credentials,
            credentials,
            rx_closed: AtomicBool::new(false),
            tx_closed: AtomicBool::new(false),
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
            StreamTransport::new_channel(Some(chan1), credentials.clone(), credentials1);
        let transport2 = StreamTransport::new_channel(Some(chan2), credentials, credentials2);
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
                let peer_credentials = self.channel.lock().as_ref().map_or_else(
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
        let _gate = self.listen_gate.lock();
        if !self.rx_closed.load(Ordering::Acquire) {
            self.listening.store(true, Ordering::Release);
        }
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
        let mut guard = self.channel.lock();
        if guard.is_some() {
            return Err(NetError::AlreadyConnected);
        }
        let (channel, accept_poll) = {
            let slot = slot.stream.lock();
            slot.as_ref().ok_or(NetError::NotConnected)?.connect(
                local_addr.clone(),
                self.credentials.clone(),
                self.receive_credentials.clone(),
            )?
        };
        *guard = Some(channel);
        Ok(Some(accept_poll))
    }

    fn try_accept(&self) -> NetResult<(Transport, UnixSocketAddr)> {
        let Some((rx, _)) = self.conn_rx.lock().clone() else {
            // Not a listening socket: accept requires a prior listen(). Linux
            // returns EINVAL for accept on a non-listening socket.
            return Err(NetError::InvalidInput);
        };
        let (listening, rx_closed) = {
            let _gate = self.listen_gate.lock();
            (
                self.listening.load(Ordering::Acquire),
                self.rx_closed.load(Ordering::Acquire),
            )
        };
        if !listening && !rx_closed {
            return Err(NetError::InvalidInput);
        }
        match rx.try_recv() {
            Ok(ConnRequest {
                channel,
                addr: peer_addr,
                credentials,
                receive_credentials,
            }) => Ok((
                Transport::Stream(StreamTransport::new_channel(
                    Some(channel),
                    credentials,
                    receive_credentials,
                )),
                peer_addr,
            )),
            Err(async_channel::TryRecvError::Empty) => {
                if listening {
                    Err(NetError::WouldBlock)
                } else {
                    Err(NetError::InvalidInput)
                }
            }
            Err(async_channel::TryRecvError::Closed) => {
                if listening {
                    Err(NetError::ConnectionReset)
                } else {
                    Err(NetError::InvalidInput)
                }
            }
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
        let mut guard = self.channel.lock();
        let result = {
            let Some(chan) = guard.as_mut() else {
                return Err(NetError::NotConnected);
            };
            if !chan.tx.read_is_held() {
                return Err(NetError::BrokenPipe);
            }

            let count = {
                let (left, right) = chan.tx.vacant_slices_mut();
                let mut count = src.read(unsafe { left.assume_init_mut() })?;
                if count >= left.len() {
                    count += src.read(unsafe { right.assume_init_mut() })?;
                }
                unsafe { chan.tx.advance_write_index(count) };
                count
            };
            if count == 0 {
                Err(NetError::WouldBlock)
            } else {
                if chan.peer_receive_credentials.load(Ordering::Acquire)
                    && let Some(credentials) = options.sender_credentials.clone()
                {
                    options
                        .cmsg
                        .push(Box::new(crate::SocketCmsg::Credentials(credentials)));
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
                wake_poll = Some(chan.peer_poll_update.clone());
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

    fn try_recv(&self, mut dst: impl Write, options: &mut RecvOptions) -> NetResult<usize> {
        let peek = options.flags.contains(crate::RecvFlags::PEEK);
        let recv_count = {
            let mut wake_poll = None;
            let mut guard = self.channel.lock();
            let result = {
                let Some(chan) = guard.as_mut() else {
                    return Err(NetError::NotConnected);
                };

                // Cap the read at the end of the first pending cmsg-bearing
                // message so the next recv starts cleanly at the next message.
                let cap_bytes: Option<usize> = {
                    let q = chan.rx_cmsg.lock();
                    q.front().and_then(|front| {
                        if front.end_byte > chan.rx_bytes_total {
                            let cap = front.end_byte.saturating_sub(chan.rx_bytes_total);
                            Some(cap as usize)
                        } else {
                            None
                        }
                    })
                };

                let count = {
                    let (left, right) = chan.rx.as_slices();
                    let left_cap = cap_bytes.map_or(left.len(), |c| c.min(left.len()));
                    let mut count = dst.write(&left[..left_cap])?;
                    let remaining_cap = cap_bytes.map_or(usize::MAX, |c| c.saturating_sub(count));
                    if count >= left_cap && remaining_cap > 0 {
                        let right_cap = right.len().min(remaining_cap);
                        count += dst.write(&right[..right_cap])?;
                    }
                    if !peek {
                        unsafe { chan.rx.advance_read_index(count) };
                    }
                    count
                };
                if count > 0 {
                    if !peek {
                        chan.rx_bytes_total = chan.rx_bytes_total.saturating_add(count as u64);
                        wake_poll = Some(chan.peer_poll_update.clone());
                    }
                    Ok(count)
                } else if !chan.rx.write_is_held() || chan.peer_tx_closed.load(Ordering::Acquire) {
                    // Peer closed (HeapProd dropped or tx_closed flag set): EOF.
                    Ok(0)
                } else {
                    Err(NetError::WouldBlock)
                }
            };
            drop(guard);
            if let Some(poll) = wake_poll {
                // Freed TX capacity is visible before waking writers.
                unsafe { poll.wake(IoEvents::OUT) };
            }
            result
        }?;

        if peek {
            // MSG_PEEK delivers ancillary data without consuming the record.
            // Linux `unix_stream_read_generic` calls `scm_fp_dup` on peek, so a
            // peek that reaches the first byte of a cmsg-bearing message returns
            // duplicated SCM_RIGHTS fds (sharing the open file description); the
            // byte-mark queue is left intact so the consuming recv delivers them
            // again. Clone the ready entries without advancing or popping.
            if let Some(dst) = options.cmsg.as_deref_mut() {
                let mut guard = self.channel.lock();
                if let Some(chan) = guard.as_mut() {
                    let ready_upto = chan.rx_bytes_total.saturating_add(recv_count as u64);
                    let q = chan.rx_cmsg.lock();
                    for entry in q.iter() {
                        if entry.start_byte > ready_upto {
                            break;
                        }
                        dst.extend(entry.cmsg.iter().map(|c| c.clone_box()));
                    }
                }
            }
            return Ok(recv_count);
        }

        // Drain every cmsg whose attached message's first byte has been
        // consumed by this recv. Linux's man recvmsg(2) is explicit:
        // ancillary data is delivered to the receiver only on the call
        // that reads the first byte. A recv that consumes the first
        // byte without an msg_control buffer must still discard the
        // pending cmsg, otherwise a later recvmsg that does pass a
        // control buffer would silently inherit stale ancillary data.
        // The read cap above stops at the boundary of the *next*
        // cmsg-bearing message, so at most one entry becomes ready
        // per call.
        let mut dst_cmsg = options.cmsg.as_deref_mut();
        // Entries whose control messages are not delivered are collected here
        // and dropped only after both socket locks are released: they may hold
        // the last references to files passed with SCM_RIGHTS, and releasing
        // those files can block.
        let mut discarded = Vec::new();
        let mut guard = self.channel.lock();
        if let Some(chan) = guard.as_mut() {
            let mut q = chan.rx_cmsg.lock();
            while let Some(front) = q.front()
                && front.start_byte <= chan.rx_bytes_total
            {
                let entry = q.pop_front().unwrap();
                match dst_cmsg.as_deref_mut() {
                    Some(dst) => dst.extend(entry.cmsg),
                    None => discarded.push(entry),
                }
            }
        }
        drop(guard);
        drop(discarded);

        Ok(recv_count)
    }

    fn shutdown(&self, how: Shutdown) -> NetResult<()> {
        let mut accept_poll = None;
        let mut was_listening = false;
        if how.has_read() {
            let _gate = self.listen_gate.lock();
            self.rx_closed.store(true, Ordering::Release);
            if self.listening.swap(false, Ordering::AcqRel) {
                was_listening = true;
                if let Some((rx, poll)) = self.conn_rx.lock().as_ref() {
                    rx.close();
                    accept_poll = Some(poll.clone());
                }
            }
        }
        let mut peer_poll = None;
        if how.has_write() {
            self.tx_closed.store(true, Ordering::Release);
            if let Some(chan) = self.channel.lock().as_ref() {
                chan.my_tx_closed.store(true, Ordering::Release);
                peer_poll = Some(chan.peer_poll_update.clone());
            }
        }
        let taken =
            if self.rx_closed.load(Ordering::Acquire) && self.tx_closed.load(Ordering::Acquire) {
                self.channel.lock().take()
            } else {
                None
            };
        // Drop the taken channel after the lock is released: its queues may
        // hold the last references to files passed with SCM_RIGHTS, and
        // releasing those files can block.
        if let Some(chan) = taken {
            peer_poll.get_or_insert(chan.peer_poll_update);
        }
        if let Some(poll) = accept_poll {
            // The listener is terminal: every blocked accept() must observe it,
            // not just one exclusive consumer. Teardown and rx_closed are
            // published before waking.
            unsafe { poll.wake_all(IoEvents::IN | IoEvents::RDHUP | IoEvents::HUP) };
        }
        if let Some(poll) = peer_poll {
            // The peer-visible write closure is published before waking readers.
            unsafe { poll.wake(IoEvents::IN | IoEvents::OUT | IoEvents::RDHUP) };
        }
        if how.has_read() || how.has_write() {
            // Local shutdown flags are visible before waking local pollers.
            let events = IoEvents::IN | IoEvents::OUT | IoEvents::RDHUP | IoEvents::HUP;
            if was_listening {
                // A terminal listener must release every local waiter.
                unsafe { self.poll_state.wake_all(events) };
            } else {
                unsafe { self.poll_state.wake(events) };
            }
        }
        Ok(())
    }
}

impl Pollable for StreamTransport {
    fn poll(&self) -> IoEvents {
        let mut events = IoEvents::empty();
        let rx_closed = self.rx_closed.load(Ordering::Acquire);
        let tx_closed = self.tx_closed.load(Ordering::Acquire);
        let mut peer_eof = false;
        if let Some(chan) = self.channel.lock().as_ref() {
            peer_eof = chan.peer_tx_closed.load(Ordering::Acquire);
            // Report IN when data is available OR when peer has closed (EOF to drain).
            events.set(
                IoEvents::IN,
                !rx_closed && (chan.rx.occupied_len() > 0 || peer_eof),
            );
            events.set(IoEvents::OUT, !tx_closed && chan.tx.vacant_len() > 0);
        } else if let Some((conn_rx, _)) = self.conn_rx.lock().as_ref() {
            events.set(IoEvents::IN, !conn_rx.is_empty() || rx_closed);
            events.set(IoEvents::HUP, rx_closed && tx_closed);
        }
        events.set(IoEvents::RDHUP, peer_eof || rx_closed);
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
        let chan_poll = if events.intersects(IoEvents::IN | IoEvents::OUT | IoEvents::RDHUP) {
            self.channel
                .lock()
                .as_ref()
                .map(|chan| chan.poll_update.clone())
        } else {
            None
        };
        if let Some(poll) = chan_poll {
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
        let was_listening = {
            let _gate = self.listen_gate.lock();
            self.listening.swap(false, Ordering::AcqRel)
        };
        let accept_poll = self.conn_rx.lock().as_ref().map(|(rx, poll)| {
            rx.close();
            poll.clone()
        });
        let peer_poll = if let Some(chan) = self.channel.lock().as_ref() {
            // Set the flag BEFORE waking the peer so poll() sees peer_eof=true
            // when it runs in the wake handler — even though our HeapProd hasn't
            // dropped yet.  Without this, the peer's poll() sees write_is_held()=true
            // and no data, reports no events, and parks forever waiting for data
            // that will never arrive.
            chan.my_tx_closed.store(true, Ordering::Release);
            Some(chan.peer_poll_update.clone())
        } else {
            None
        };
        if let Some(poll) = accept_poll {
            // Listening teardown is published before waking accept/poll waiters.
            // Release every registered waiter on a dying listener.
            unsafe { poll.wake_all(IoEvents::IN | IoEvents::RDHUP | IoEvents::HUP) };
        }
        if let Some(poll) = peer_poll {
            // Peer close flag is published before waking readers.
            unsafe { poll.wake(IoEvents::IN | IoEvents::RDHUP) };
        }
        // Local state changed because this endpoint is being dropped.
        let events = IoEvents::IN | IoEvents::OUT | IoEvents::RDHUP | IoEvents::HUP;
        if was_listening {
            unsafe { self.poll_state.wake_all(events) };
        } else {
            unsafe { self.poll_state.wake(events) };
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
        writer.shutdown(Shutdown::Write).unwrap();
        assert_eq!(reader_hup.woke(), 1);

        let (closing, peer) = StreamTransport::new_pair(1);
        let peer_hup = observe(&peer, IoEvents::IN | IoEvents::RDHUP);
        drop(closing);
        assert_eq!(peer_hup.woke(), 1);
    }

    #[test]
    fn concurrent_listen_and_shutdown_never_resurrect_a_closed_listener() {
        use std::sync::Barrier;

        let addr = UnixSocketAddr::Abstract(b"ax-net-unit-listen-shutdown-race".to_vec().into());
        for _ in 0..512 {
            let slot = super::super::BindSlot::default();
            let transport = StreamTransport::new(1);
            transport.bind(&slot, &addr).unwrap();
            let start = Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    start.wait();
                    transport.listen().unwrap();
                });
                start.wait();
                transport.shutdown(Shutdown::Read).unwrap();
            });
            // Whatever the interleaving, once shutdown(SHUT_RD) and listen() have
            // both completed the socket must not accept new connections.
            assert_listener_closed(&slot, &transport, &addr);
        }
    }

    fn assert_listener_closed(
        slot: &super::super::BindSlot,
        transport: &StreamTransport,
        addr: &UnixSocketAddr,
    ) {
        assert!(!transport.is_listening());
        let err = slot
            .stream
            .lock()
            .as_ref()
            .unwrap()
            .connect(
                addr.clone(),
                UnixCredentials::new(2),
                Arc::new(AtomicBool::new(false)),
            )
            .err();
        assert!(matches!(err, Some(NetError::ConnectionRefused)));
    }

    #[test]
    fn listen_after_read_shutdown_never_resurrects_listener() {
        let addr = UnixSocketAddr::Abstract(b"ax-net-unit-listen-after-shut-rd".to_vec().into());
        let slot = super::super::BindSlot::default();
        let transport = StreamTransport::new(1);
        transport.bind(&slot, &addr).unwrap();

        transport.shutdown(Shutdown::Read).unwrap();
        transport.listen().unwrap();

        assert_listener_closed(&slot, &transport, &addr);
    }

    #[test]
    fn listen_gate_serializes_listen_and_read_shutdown() {
        use std::time::Duration;

        let addr = UnixSocketAddr::Abstract(b"ax-net-unit-listen-gate-lock".to_vec().into());
        let slot = super::super::BindSlot::default();
        let transport = StreamTransport::new(1);
        transport.bind(&slot, &addr).unwrap();

        let listen_done = AtomicBool::new(false);
        let shutdown_done = AtomicBool::new(false);
        let transport_ref = &transport;
        let listen_done_ref = &listen_done;
        let shutdown_done_ref = &shutdown_done;

        let gate = transport.listen_gate.lock();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                transport_ref.listen().unwrap();
                listen_done_ref.store(true, Ordering::Release);
            });
            scope.spawn(move || {
                transport_ref.shutdown(Shutdown::Read).unwrap();
                shutdown_done_ref.store(true, Ordering::Release);
            });

            std::thread::sleep(Duration::from_millis(20));
            assert!(!listen_done.load(Ordering::Acquire));
            assert!(!shutdown_done.load(Ordering::Acquire));

            drop(gate);
        });

        assert!(listen_done.load(Ordering::Acquire));
        assert!(shutdown_done.load(Ordering::Acquire));
        assert_listener_closed(&slot, &transport, &addr);
    }

    #[test]
    fn listener_shutdown_wakes_all_registered_exclusive_and_shared_observers() {
        use axpoll::ExclusiveConsumer;

        let addr = UnixSocketAddr::Abstract(b"ax-net-unit-listen-wake-all".to_vec().into());
        let slot = super::super::BindSlot::default();
        let transport = StreamTransport::new(1);
        transport.bind(&slot, &addr).unwrap();
        transport.listen().unwrap();

        let mut exclusives = Vec::new();
        for _ in 0..3 {
            let count = Arc::new(WakeCount(AtomicUsize::new(0)));
            let waker = Waker::from(count.clone());
            let mut reg = PollRegistrar::<ExclusiveConsumer>::new(&waker);
            unsafe { transport.register_exclusive(&mut reg, IoEvents::IN | IoEvents::RDHUP) };
            exclusives.push((count, reg));
        }

        let shared = [
            observe(&transport, IoEvents::IN | IoEvents::RDHUP),
            observe(&transport, IoEvents::IN | IoEvents::RDHUP),
        ];

        assert!(
            exclusives
                .iter()
                .all(|(c, _)| c.0.load(Ordering::Acquire) == 0)
        );
        assert!(shared.iter().all(|obs| obs.woke() == 0));

        transport.shutdown(Shutdown::Read).unwrap();

        assert!(
            exclusives
                .iter()
                .all(|(c, _)| c.0.load(Ordering::Acquire) >= 1)
        );
        assert!(shared.iter().all(|obs| obs.woke() >= 1));

        drop(exclusives);
        drop(shared);
    }

    #[test]
    fn listener_drop_wakes_all_registered_exclusive_observers() {
        use axpoll::ExclusiveConsumer;

        let addr = UnixSocketAddr::Abstract(b"ax-net-unit-listen-drop-wake".to_vec().into());
        let slot = super::super::BindSlot::default();
        let transport = StreamTransport::new(1);
        transport.bind(&slot, &addr).unwrap();
        transport.listen().unwrap();

        let accept_poll = transport.conn_rx.lock().as_ref().unwrap().1.clone();
        let mut exclusives = Vec::new();
        for _ in 0..3 {
            let count = Arc::new(WakeCount(AtomicUsize::new(0)));
            let waker = Waker::from(count.clone());
            let mut reg = PollRegistrar::<ExclusiveConsumer>::new(&waker);
            unsafe { reg.register_exclusive(&*accept_poll, IoEvents::IN) };
            exclusives.push((count, reg));
        }

        assert!(
            exclusives
                .iter()
                .all(|(c, _)| c.0.load(Ordering::Acquire) == 0)
        );

        drop(transport);

        assert!(
            exclusives
                .iter()
                .all(|(c, _)| c.0.load(Ordering::Acquire) >= 1)
        );
        assert!(
            exclusives
                .iter()
                .all(|(_, reg)| reg.was_exclusively_notified())
        );

        drop(exclusives);
        drop(accept_poll);
    }

    #[test]
    fn listener_shutdown_stops_listening_on_read_and_preserves_on_write() {
        let addr = UnixSocketAddr::Abstract(b"ax-net-unit-listener-shutdown".to_vec().into());

        // SHUT_WR must keep a listening socket active and allow subsequent connects.
        let slot_wr = super::super::BindSlot::default();
        let listener_wr = StreamTransport::new(1);
        listener_wr.bind(&slot_wr, &addr).unwrap();
        listener_wr.listen().unwrap();
        listener_wr.shutdown(Shutdown::Write).unwrap();
        assert!(listener_wr.is_listening());
        assert_eq!(listener_wr.poll(), IoEvents::empty());
        assert!(matches!(
            listener_wr.try_accept(),
            Err(NetError::WouldBlock)
        ));
        let (wr_client, _) = slot_wr
            .stream
            .lock()
            .as_ref()
            .unwrap()
            .connect(
                addr.clone(),
                UnixCredentials::new(2),
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap();
        drop(wr_client);
        assert!(listener_wr.try_accept().is_ok());

        // Fresh listener for SHUT_RD: drains queued connection, reports IN|RDHUP without HUP,
        // stops listening, wakes observers, and rejects new connects.
        let slot_rd = super::super::BindSlot::default();
        let listener_rd = StreamTransport::new(1);
        listener_rd.bind(&slot_rd, &addr).unwrap();
        listener_rd.listen().unwrap();
        let (rd_client, _) = slot_rd
            .stream
            .lock()
            .as_ref()
            .unwrap()
            .connect(
                addr.clone(),
                UnixCredentials::new(2),
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap();
        drop(rd_client);

        let observer = observe(&listener_rd, IoEvents::IN);
        listener_rd.shutdown(Shutdown::Read).unwrap();
        assert!(!listener_rd.is_listening());
        assert!(observer.woke() >= 1);
        assert!(listener_rd.poll().contains(IoEvents::IN | IoEvents::RDHUP));
        assert!(!listener_rd.poll().contains(IoEvents::HUP));
        assert!(listener_rd.try_accept().is_ok());
        assert!(matches!(
            listener_rd.try_accept(),
            Err(NetError::InvalidInput)
        ));
        let err = slot_rd
            .stream
            .lock()
            .as_ref()
            .unwrap()
            .connect(
                addr.clone(),
                UnixCredentials::new(3),
                Arc::new(AtomicBool::new(false)),
            )
            .err();
        assert!(matches!(err, Some(NetError::ConnectionRefused)));

        // SHUT_RDWR sets IN, RDHUP, and HUP on listener poll().
        let slot_rdwr = super::super::BindSlot::default();
        let listener_rdwr = StreamTransport::new(1);
        listener_rdwr.bind(&slot_rdwr, &addr).unwrap();
        listener_rdwr.listen().unwrap();
        let obs2 = observe(&listener_rdwr, IoEvents::IN);
        listener_rdwr.shutdown(Shutdown::Both).unwrap();
        assert!(!listener_rdwr.is_listening());
        assert!(obs2.woke() >= 1);
        assert!(
            listener_rdwr
                .poll()
                .contains(IoEvents::IN | IoEvents::RDHUP | IoEvents::HUP)
        );
        assert!(matches!(
            listener_rdwr.try_accept(),
            Err(NetError::InvalidInput)
        ));
    }
}
