//! Unix domain socket facade.
//!
//! This module provides the shared address namespace and transport dispatch for
//! Unix stream and datagram sockets. The concrete transports live in
//! `stream.rs` and `dgram.rs`; this layer handles bind/connect/accept plumbing
//! and exposes them through the common socket API.
//!
//! # Namespace Model
//!
//! Abstract names are stored in an in-memory map owned by ax-net. Path names are
//! delegated to an optional filesystem namespace provider so the socket layer
//! does not depend on a concrete VFS implementation.
//!
//! # Transport Split
//!
//! `UnixSocket` owns local/remote address state and a protocol-erased
//! `Transport`. Stream and datagram transports implement the actual byte-stream
//! or message semantics, including cmsg handling and poll readiness.

pub(crate) mod dgram;
pub mod namespace;
pub(crate) mod stream;

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

use ax_io::{IoBuf, Read, Write};
use ax_lazyinit::LazyLock;
use ax_sync::{Mutex, RawSpinLock};
use axpoll::{ExclusiveRegistrationSink, IoEvents, Pollable, SharedRegistrationSink};
use axpoll_set::PollSet;
use enum_dispatch::enum_dispatch;
use hashbrown::{HashMap, hash_map::Entry};

pub use self::{
    dgram::DgramTransport,
    namespace::{UnixNamespace, register_unix_namespace},
    stream::StreamTransport,
};
use crate::{
    ConnectStatus, NetError, NetResult, RecvOptions, SendOptions, Shutdown, Socket, SocketAddrEx,
    SocketCmsg, SocketOps,
    options::{Configurable, GetSocketOption, SetSocketOption},
};

/// Address for a Unix domain socket.
#[derive(Default, Clone, Debug)]
pub enum UnixSocketAddr {
    /// Unnamed (anonymous) socket.
    #[default]
    Unnamed,
    /// Abstract namespace address.
    Abstract(
        /// Raw abstract-name bytes, which are not NUL-terminated.
        Arc<[u8]>,
    ),
    /// Filesystem path address.
    Path(
        /// Filesystem path bound as the socket's namespace entry.
        Arc<str>,
    ),
}

/// Abstract transport trait for Unix sockets.
#[enum_dispatch]
pub trait TransportOps: Configurable + Pollable + Send + Sync {
    /// Bind the transport to the given address.
    fn bind(&self, slot: &BindSlot, local_addr: &UnixSocketAddr) -> NetResult;
    /// Connect the transport to a remote address and return an accept poll set
    /// that must be woken after the namespace and socket-state locks are released.
    fn connect(
        &self,
        slot: &BindSlot,
        local_addr: &UnixSocketAddr,
    ) -> NetResult<Option<Arc<PollSet>>>;

    /// Marks a bound connection-oriented transport as accepting connections.
    fn listen(&self) -> NetResult {
        Err(NetError::OperationNotSupported)
    }

    /// Returns whether this transport currently accepts connections.
    fn is_listening(&self) -> bool {
        false
    }

    /// Non-blocking accept: returns `WouldBlock` immediately when no connection is pending.
    fn try_accept(&self) -> NetResult<(Transport, UnixSocketAddr)> {
        Err(NetError::WouldBlock)
    }

    /// Send data through the transport.
    fn try_send(&self, src: impl Read + IoBuf, options: &mut SendOptions) -> NetResult<usize>;
    /// Receive data from the transport.
    fn try_recv(&self, dst: impl Write, options: &mut RecvOptions<'_>) -> NetResult<usize>;

    /// Reports queued receive bytes using this transport's message boundaries.
    fn recv_available(&self) -> NetResult<usize>;

    /// Shutdown the transport.
    fn shutdown(&self, _how: Shutdown) -> NetResult {
        Ok(())
    }
}

/// Unix domain transport type (stream or datagram).
#[enum_dispatch(Configurable, TransportOps)]
pub enum Transport {
    /// Stream-oriented transport.
    Stream(
        /// Byte-stream transport state.
        StreamTransport,
    ),
    /// Datagram-oriented transport.
    Dgram(
        /// Message-boundary-preserving datagram transport state.
        DgramTransport,
    ),
}
impl Transport {
    fn abstract_socket_kind(&self) -> AbstractSocketKind {
        match self {
            Self::Stream(_) => AbstractSocketKind::Stream,
            Self::Dgram(dgram) if dgram.is_seqpacket() => AbstractSocketKind::SeqPacket,
            Self::Dgram(_) => AbstractSocketKind::Datagram,
        }
    }

    fn finish_connect(&self, accept_poll: Option<Arc<PollSet>>) {
        if let Some(poll) = accept_poll {
            // The connection request and both endpoint states are visible, and
            // no namespace or transport lock is held while wakers run.
            unsafe { poll.wake(IoEvents::IN) };
        }
        match self {
            Transport::Stream(stream) => stream.wake_connected(),
            Transport::Dgram(dgram) => dgram.wake_connected(),
        }
    }
}
impl Pollable for Transport {
    fn poll(&self) -> IoEvents {
        match self {
            Transport::Stream(stream) => stream.poll(),
            Transport::Dgram(dgram) => dgram.poll(),
        }
    }

    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        match self {
            Transport::Stream(stream) => unsafe { stream.register_shared(sink, events) },
            Transport::Dgram(dgram) => unsafe { dgram.register_shared(sink, events) },
        }
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        match self {
            Transport::Stream(stream) => unsafe { stream.register_exclusive(sink, events) },
            Transport::Dgram(dgram) => unsafe { dgram.register_exclusive(sink, events) },
        }
    }
}

/// Holds binding state for stream and datagram transports at a Unix address.
#[derive(Default)]
pub struct BindSlot {
    /// Stream listener bound at this address.
    stream: RawSpinLock<Option<stream::Bind>>,
    /// Datagram endpoint bound at this address.
    dgram: RawSpinLock<Option<dgram::Channel>>,
    /// Seqpacket listener bound at this address. Seqpacket is connection
    /// oriented (like stream) but preserves message boundaries (like dgram),
    /// so it carries its own connection-request queue.
    seqpacket: RawSpinLock<Option<dgram::SeqBind>>,
}

#[derive(Clone, Copy)]
enum AbstractSocketKind {
    Stream,
    Datagram,
    SeqPacket,
}

impl AbstractSocketKind {
    const COUNT: usize = Self::SeqPacket as usize + 1;
}

/// An opaque reference to the host network namespace. A queued connection
/// keeps the connecting namespace alive until accept or request teardown.
#[derive(Clone, Default)]
struct NetworkScope(Option<Arc<dyn core::any::Any + Send + Sync>>);

impl NetworkScope {
    fn key(&self, name: &Arc<[u8]>) -> (usize, Arc<[u8]>) {
        // The bound socket retains this allocation until after removing its
        // entry, so its address cannot be reused while a name is published.
        let id = self.0.as_ref().map_or(0, |owner| Arc::as_ptr(owner).addr());
        (id, name.clone())
    }
}

type AbstractBindMap = HashMap<(usize, Arc<[u8]>), BindSlot>;

// Unlike filesystem paths, each abstract name can be bound once per socket kind.
static ABSTRACT_BINDS: LazyLock<RawSpinLock<[AbstractBindMap; AbstractSocketKind::COUNT]>> =
    LazyLock::new(|| RawSpinLock::new_initialized(Default::default()));

/// Resolves an existing bind slot and runs `f` with it.
fn with_slot<R>(
    network: &NetworkScope,
    addr: &UnixSocketAddr,
    kind: AbstractSocketKind,
    f: impl FnOnce(&BindSlot) -> NetResult<R>,
) -> NetResult<R> {
    match addr {
        UnixSocketAddr::Unnamed => Err(NetError::InvalidInput),
        UnixSocketAddr::Abstract(name) => {
            let binds = ABSTRACT_BINDS.lock();
            let slot = binds[kind as usize]
                .get(&network.key(name))
                .ok_or(NetError::ConnectionRefused)?;
            f(slot)
        }
        UnixSocketAddr::Path(path) => namespace::with_namespace(|ns| {
            let slot = ns.resolve(path.as_ref())?;
            f(slot.as_ref())
        }),
    }
}

/// Publishes the abstract slot only after the transport has bound successfully.
fn bind_with_slot(
    network: &NetworkScope,
    addr: &UnixSocketAddr,
    kind: AbstractSocketKind,
    f: impl FnOnce(&BindSlot) -> NetResult,
) -> NetResult {
    match addr {
        UnixSocketAddr::Unnamed => Err(NetError::InvalidInput),
        UnixSocketAddr::Abstract(name) => {
            let mut binds = ABSTRACT_BINDS.lock();
            let Entry::Vacant(entry) = binds[kind as usize].entry(network.key(name)) else {
                return Err(NetError::AddrInUse);
            };
            let slot = BindSlot::default();
            f(&slot)?;
            entry.insert(slot);
            Ok(())
        }
        UnixSocketAddr::Path(path) => namespace::with_namespace(|ns| {
            let slot = ns.bind(path.as_ref())?;
            f(slot.as_ref())
        }),
    }
}

/// A Unix domain socket.
pub struct UnixSocket {
    /// Concrete stream or datagram transport.
    transport: Transport,
    /// Serializes bind, including filesystem namespace creation which may sleep.
    local_addr: Mutex<UnixSocketAddr>,
    /// Serializes connect, including filesystem path resolution which may sleep.
    remote_addr: Mutex<Option<UnixSocketAddr>>,
    /// Whether this socket owns the namespace binding in `local_addr`.
    ///
    /// Accepted sockets inherit the listener's local address but not ownership
    /// of its namespace entry, while duplicated descriptors share this whole
    /// socket object and therefore release the entry only on the final close.
    owns_bind: AtomicBool,
}
impl UnixSocket {
    /// Attaches an OS network namespace before the socket is published.
    /// Accepted sockets already carry the connecting endpoint's scope.
    /// Returns an error for a mismatched host type or an already published
    /// binding. Changing the key of a live abstract binding would leak it.
    pub fn network_or_init<T: core::any::Any + Send + Sync>(
        &mut self,
        owner: Arc<T>,
    ) -> NetResult<Arc<T>> {
        if *self.owns_bind.get_mut() {
            return Err(NetError::InvalidInput);
        }
        let scope = match &mut self.transport {
            Transport::Stream(stream) => &mut stream.network,
            Transport::Dgram(dgram) => &mut dgram.network,
        };
        if let Some(existing) = &scope.0 {
            return existing
                .clone()
                .downcast::<T>()
                .map_err(|_| NetError::InvalidInput);
        }
        scope.0 = Some(owner.clone());
        Ok(owner)
    }

    fn network(&self) -> &NetworkScope {
        match &self.transport {
            Transport::Stream(stream) => &stream.network,
            Transport::Dgram(dgram) => &dgram.network,
        }
    }

    /// Create a new Unix socket with the given transport.
    pub fn new(transport: impl Into<Transport>) -> Self {
        Self {
            transport: transport.into(),
            local_addr: Mutex::new_initialized(UnixSocketAddr::Unnamed),
            remote_addr: Mutex::new_initialized(None),
            owns_bind: AtomicBool::new(false),
        }
    }

    /// Create one endpoint of an already-connected anonymous socket pair.
    pub fn new_connected(transport: impl Into<Transport>) -> Self {
        Self {
            transport: transport.into(),
            local_addr: Mutex::new_initialized(UnixSocketAddr::Unnamed),
            remote_addr: Mutex::new_initialized(Some(UnixSocketAddr::Unnamed)),
            owns_bind: AtomicBool::new(false),
        }
    }

    fn write_connected_peer_address(&self, from: Option<&mut SocketAddrEx>) {
        if let Some(from) = from
            && let Some(peer) = self.remote_addr.lock().clone()
        {
            *from = SocketAddrEx::Unix(peer);
        }
    }
}
impl Configurable for UnixSocket {
    fn get_option_inner(&self, opt: &mut GetSocketOption) -> NetResult<bool> {
        self.transport.get_option_inner(opt)
    }

    fn set_option_inner(&self, opt: SetSocketOption) -> NetResult<bool> {
        self.transport.set_option_inner(opt)
    }
}
impl SocketOps for UnixSocket {
    fn bind(&self, local_addr: SocketAddrEx) -> NetResult {
        let local_addr = local_addr.into_unix()?;
        let mut guard = self.local_addr.lock();
        if matches!(&*guard, UnixSocketAddr::Unnamed) {
            bind_with_slot(
                self.network(),
                &local_addr,
                self.transport.abstract_socket_kind(),
                |slot| self.transport.bind(slot, &local_addr),
            )?;
            *guard = local_addr;
            self.owns_bind.store(true, Ordering::Release);
        } else {
            return Err(NetError::InvalidInput);
        }
        Ok(())
    }

    fn start_connect(&self, remote_addr: SocketAddrEx) -> NetResult<ConnectStatus> {
        let remote_addr = remote_addr.into_unix()?;
        let local_addr = self.local_addr.lock().clone();
        let accept_poll = {
            let mut guard = self.remote_addr.lock();
            if guard.is_some() {
                return Err(NetError::InvalidInput);
            }
            let accept_poll = with_slot(
                self.network(),
                &remote_addr,
                self.transport.abstract_socket_kind(),
                |slot| self.transport.connect(slot, &local_addr),
            )?;
            *guard = Some(remote_addr);
            accept_poll
        };
        self.transport.finish_connect(accept_poll);
        Ok(ConnectStatus::Connected)
    }

    fn listen(&self, _backlog: usize) -> NetResult {
        self.transport.listen()
    }

    fn is_listening(&self) -> bool {
        self.transport.is_listening()
    }

    fn try_accept(&self) -> NetResult<Socket> {
        let (transport, peer_addr) = self.transport.try_accept()?;
        Ok(Self {
            transport,
            local_addr: Mutex::new_initialized(self.local_addr.lock().clone()),
            remote_addr: Mutex::new_initialized(Some(peer_addr)),
            owns_bind: AtomicBool::new(false),
        }
        .into())
    }

    fn try_send(&self, src: impl Read + IoBuf, options: &mut SendOptions) -> NetResult<usize> {
        self.transport.try_send(src, options)
    }

    fn try_recv(&self, dst: impl Write, options: &mut RecvOptions<'_>) -> NetResult<usize> {
        let mut pass_credentials = false;
        let previous_cmsgs = options.cmsg.as_deref().map_or(0, |messages| messages.len());
        if options.cmsg.is_some() {
            self.transport
                .get_option(GetSocketOption::PassCredentials(&mut pass_credentials))?;
        }
        let received = self.transport.try_recv(dst, options)?;
        if !pass_credentials && let Some(messages) = options.cmsg.as_deref_mut() {
            let mut index = 0;
            messages.retain(|message| {
                let keep = index < previous_cmsgs
                    || !matches!(
                        message.as_ref().as_any().downcast_ref::<SocketCmsg>(),
                        Some(SocketCmsg::Credentials(_))
                    );
                index += 1;
                keep
            });
        }
        // Linux reports the connected peer in recvfrom/recvmsg for Unix
        // stream sockets.  StreamTransport only moves bytes and ancillary
        // data, so populate the address at the facade where the connection's
        // logical peer identity is tracked.  Datagram-like transports keep
        // filling this from each packet's sender below.
        if matches!(&self.transport, Transport::Stream(_)) {
            self.write_connected_peer_address(options.from.as_deref_mut());
        }
        Ok(received)
    }

    fn recv_available(&self) -> NetResult<usize> {
        self.transport.recv_available()
    }

    fn local_addr(&self) -> NetResult<SocketAddrEx> {
        Ok(SocketAddrEx::Unix(self.local_addr.lock().clone()))
    }

    fn peer_addr(&self) -> NetResult<SocketAddrEx> {
        self.remote_addr
            .lock()
            .clone()
            .map(SocketAddrEx::Unix)
            .ok_or(NetError::NotConnected)
    }

    fn shutdown(&self, how: Shutdown) -> NetResult {
        self.transport.shutdown(how)
    }
}

impl Drop for UnixSocket {
    fn drop(&mut self) {
        if !self.owns_bind.load(Ordering::Acquire) {
            return;
        }
        let UnixSocketAddr::Abstract(name) = self.local_addr.get_mut().clone() else {
            // Pathname socket nodes persist after close and are removed only by
            // an explicit filesystem unlink, matching Linux.
            return;
        };
        let kind = self.transport.abstract_socket_kind();
        let key = self.network().key(&name);
        let removed = ABSTRACT_BINDS.lock()[kind as usize].remove(&key);
        drop(removed);
    }
}

impl Pollable for UnixSocket {
    fn poll(&self) -> IoEvents {
        self.transport.poll()
    }

    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        unsafe { self.transport.register_shared(sink, events) };
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        unsafe { self.transport.register_exclusive(sink, events) };
    }
}
