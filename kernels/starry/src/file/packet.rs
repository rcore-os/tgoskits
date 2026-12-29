use alloc::{borrow::Cow, collections::VecDeque, format, sync::Arc, vec, vec::Vec};
use core::{
    ffi::c_int,
    mem::size_of,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_io::prelude::*;
use ax_net_runtime::{InterfaceId, InterfaceInfo, InterfaceKind};
use axpoll::{IoEvents, Pollable};
use axpoll_set::PollSet;
use linux_raw_sys::{
    general::{O_RDWR, S_IFSOCK, SOCKFS_MAGIC},
    net::{AF_PACKET, sockaddr},
};

use super::{FileLike, InodeKey, Kstat, StatfsIdentity, allocate_socket_inode, link::ARPHRD_ETHER};
use crate::{
    Errno, StarryError, StarryResult,
    file::{IoDst, IoSrc, get_file_like},
    mm::{vm_read_slice, vm_write_slice},
    namespace::NetNamespaceView,
    sync::RawSpinLock,
    task::{
        current_user_task,
        future::{block_on_user, poll_io},
    },
};

const PACKET_HOST: u8 = 0;
const ETH_P_ALL: u16 = 3;
const ETH_HEADER: usize = 14;
const MAX_QUEUED: usize = 64;
const MAX_FRAME: usize = 65535 + ETH_HEADER;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SockAddrLl {
    pub sll_family: u16,
    pub sll_protocol: u16,
    pub sll_ifindex: i32,
    pub sll_hatype: u16,
    pub sll_pkttype: u8,
    pub sll_halen: u8,
    pub sll_addr: [u8; 8],
}

impl SockAddrLl {
    fn from_interface(info: &InterfaceInfo, protocol: u16) -> StarryResult<Self> {
        if !matches!(info.kind, InterfaceKind::Ethernet | InterfaceKind::Tap) {
            return Err(StarryError::NoSuchDevice);
        }
        let mac = info.mac.ok_or(StarryError::NoSuchDevice)?;
        let mut sll_addr = [0; 8];
        sll_addr[..mac.0.len()].copy_from_slice(&mac.0);
        Ok(Self {
            sll_family: AF_PACKET as u16,
            sll_protocol: protocol,
            sll_ifindex: info.id.to_linux_ifindex(),
            sll_hatype: ARPHRD_ETHER,
            sll_pkttype: PACKET_HOST,
            sll_halen: mac.0.len() as u8,
            sll_addr,
        })
    }

    pub fn read_from_user(
        current: &crate::task::UserTaskRef,
        addr: *const sockaddr,
        addrlen: u32,
    ) -> crate::StarryResult<Self> {
        if addrlen < size_of::<Self>() as u32 {
            return Err(StarryError::InvalidInput);
        }
        let data = read_user_bytes::<{ size_of::<Self>() }>(current, addr as *const u8)?;
        let addr = Self {
            sll_family: u16::from_ne_bytes(data[0..2].try_into().unwrap()),
            sll_protocol: u16::from_ne_bytes(data[2..4].try_into().unwrap()),
            sll_ifindex: i32::from_ne_bytes(data[4..8].try_into().unwrap()),
            sll_hatype: u16::from_ne_bytes(data[8..10].try_into().unwrap()),
            sll_pkttype: data[10],
            sll_halen: data[11],
            sll_addr: data[12..20].try_into().unwrap(),
        };
        if addr.sll_family as u32 != AF_PACKET {
            return Err(StarryError::from(Errno::EAFNOSUPPORT));
        }
        Ok(addr)
    }

    pub fn write_to_user(
        &self,
        current: &crate::task::UserTaskRef,
        addr: *mut sockaddr,
        addrlen: &mut u32,
    ) -> crate::StarryResult<()> {
        let len = (*addrlen as usize).min(size_of::<Self>());
        let data = unsafe { core::slice::from_raw_parts(self as *const Self as *const u8, len) };
        vm_write_slice(current, addr as *mut u8, data)?;
        *addrlen = size_of::<Self>() as u32;
        Ok(())
    }
}

struct PacketSocketState {
    bound: SockAddrLl,
    pending: VecDeque<(Vec<u8>, SockAddrLl)>,
    broadcast: bool,
}

pub struct PacketSocket {
    network: NetNamespaceView,
    inode: u64,
    state: Arc<RawSpinLock<PacketSocketState>>,
    raw: bool,
    _subscription: ax_net_runtime::FrameSubscription,
    non_blocking: AtomicBool,
    poll_rx: Arc<PollSet>,
}

impl PacketSocket {
    pub(crate) fn network(&self) -> &NetNamespaceView {
        &self.network
    }

    pub fn new(network: NetNamespaceView, protocol: u16, raw: bool) -> StarryResult<Self> {
        let state = Arc::new(RawSpinLock::new(PacketSocketState {
            bound: SockAddrLl {
                sll_family: AF_PACKET as u16,
                sll_protocol: protocol,
                sll_ifindex: 0,
                sll_hatype: 0,
                sll_pkttype: 0,
                sll_halen: 0,
                sll_addr: [0; 8],
            },
            pending: VecDeque::with_capacity(MAX_QUEUED),
            broadcast: false,
        }));
        let poll_rx = Arc::new(PollSet::new());
        let queue = state.clone();
        let readers = poll_rx.clone();
        let subscription = network
            .runtime()
            .subscribe_frames(Arc::new(move |id, frame| {
                if !(ETH_HEADER..=MAX_FRAME).contains(&frame.len()) {
                    return;
                }
                let protocol = u16::from_ne_bytes([frame[12], frame[13]]);
                let mut state = queue.lock_irqsave();
                let mut from = state.bound;
                if (from.sll_ifindex != 0 && from.sll_ifindex != id.to_linux_ifindex())
                    || (from.sll_protocol != ETH_P_ALL.to_be() && from.sll_protocol != protocol)
                    || from.sll_protocol == 0
                    || state.pending.len() == MAX_QUEUED
                {
                    return;
                }
                from.sll_ifindex = id.to_linux_ifindex();
                from.sll_protocol = protocol;
                from.sll_hatype = ARPHRD_ETHER;
                from.sll_halen = 6;
                from.sll_addr[..6].copy_from_slice(&frame[6..12]);
                let payload = if raw { frame } else { &frame[ETH_HEADER..] };
                let mut bytes = Vec::new();
                if bytes.try_reserve_exact(payload.len()).is_err() {
                    return;
                }
                bytes.extend_from_slice(payload);
                state.pending.push_back((bytes, from));
                drop(state);
                ax_net_runtime::defer_poll_wake(readers.clone(), IoEvents::IN);
            }));
        Ok(Self {
            network,
            raw,
            state,
            poll_rx,
            _subscription: subscription,
            inode: allocate_socket_inode(),
            non_blocking: AtomicBool::new(false),
        })
    }

    pub fn bind_ll(&self, addr: SockAddrLl) -> StarryResult<()> {
        let protocol = if addr.sll_protocol == 0 {
            self.local_addr().sll_protocol
        } else {
            addr.sll_protocol
        };
        if addr.sll_ifindex == 0 {
            self.state.lock_irqsave().bound = SockAddrLl {
                sll_protocol: protocol,
                ..addr
            };
            return Ok(());
        }
        let info = {
            let id = InterfaceId::from_linux_ifindex(addr.sll_ifindex)
                .ok_or(StarryError::InvalidInput)?;
            self.network
                .interface_by_id(id)
                .ok_or(StarryError::NoSuchDevice)?
        };
        // from_interface checks kind, no need to check again
        let mut state = self.state.lock_irqsave();
        state.bound = SockAddrLl::from_interface(&info, protocol)?;
        Ok(())
    }

    pub fn socket_type(&self) -> u32 {
        if self.raw {
            linux_raw_sys::net::SOCK_RAW
        } else {
            linux_raw_sys::net::SOCK_DGRAM
        }
    }

    pub fn local_addr(&self) -> SockAddrLl {
        self.state.lock_irqsave().bound
    }

    /// Returns the generic socket policy; raw link-layer sends do not use it.
    pub fn broadcast(&self) -> bool {
        self.state.lock_irqsave().broadcast
    }

    /// Stores SO_BROADCAST without changing packet socket transmission rules.
    pub fn set_broadcast(&self, enabled: bool) {
        self.state.lock_irqsave().broadcast = enabled;
    }

    pub fn send_packet(
        &self,
        src: &mut IoSrc,
        destination: Option<SockAddrLl>,
    ) -> StarryResult<usize> {
        let len = src.remaining();
        let dest = destination.unwrap_or_else(|| self.local_addr());
        let id = InterfaceId::from_linux_ifindex(dest.sll_ifindex).ok_or(Errno::ENXIO)?;
        let info = self
            .network
            .interface_by_id(id)
            .ok_or(StarryError::NoSuchDevice)?;
        let prefix = if self.raw { 0 } else { ETH_HEADER };
        if len > info.mtu.saturating_add(ETH_HEADER - prefix) || len > MAX_FRAME - prefix {
            return Err(Errno::EMSGSIZE.into());
        }
        if self.raw && len < ETH_HEADER {
            return Err(StarryError::InvalidInput);
        }
        let mut frame = vec![0; prefix + len];
        if !self.raw {
            let mac = info.mac.ok_or(StarryError::NoSuchDevice)?;
            frame[..6].copy_from_slice(&dest.sll_addr[..6]);
            frame[6..12].copy_from_slice(&mac.0);
            frame[12..14].copy_from_slice(&dest.sll_protocol.to_ne_bytes());
        }
        src.read_exact(&mut frame[prefix..])?;
        self.network.runtime().send_frame(id, &frame)?;
        Ok(len)
    }

    /// Receives one datagram into `dst`.
    ///
    /// `call_nonblocking` carries the per-call `MSG_DONTWAIT` request. Recv
    /// flags apply to the call, so the poll gate is the fd's `O_NONBLOCK`
    /// **or** the call's `MSG_DONTWAIT` — the same split Linux applies in
    /// `___sys_recvmsg`, which passes the call's flags straight to the family
    /// `recvmsg` (`net/socket.c`).
    pub fn recv_packet(
        &self,
        dst: &mut IoDst,
        flags: u32,
    ) -> crate::StarryResult<(usize, SockAddrLl, bool)> {
        use linux_raw_sys::net::{MSG_DONTWAIT, MSG_PEEK, MSG_TRUNC};
        let call_nonblocking = flags & MSG_DONTWAIT != 0;
        let task = current_user_task();
        block_on_user(
            &task,
            poll_io(
                self,
                IoEvents::IN,
                self.nonblocking() || call_nonblocking,
                || {
                    let (data, from) = {
                        let mut state = self.state.lock_irqsave();
                        if flags & MSG_PEEK != 0 {
                            state.pending.front().cloned()
                        } else {
                            state.pending.pop_front()
                        }
                        .ok_or(crate::StarryError::WouldBlock)?
                    };
                    let written = dst.write(&data)?;
                    let result = if flags & MSG_TRUNC != 0 {
                        data.len()
                    } else {
                        written
                    };
                    Ok((result, from, written < data.len()))
                },
            ),
        )
        .into_result()?
    }

    pub fn from_fd(fd: c_int) -> StarryResult<Arc<Self>> {
        get_file_like(fd)?
            .downcast_arc()
            .map_err(|_| StarryError::NotASocket)
    }
}

fn read_user_bytes<const N: usize>(
    current: &crate::task::UserTaskRef,
    ptr: *const u8,
) -> crate::StarryResult<[u8; N]> {
    let mut buf = [core::mem::MaybeUninit::<u8>::uninit(); N];
    vm_read_slice(current, ptr, &mut buf)?;
    Ok(buf.map(|b| unsafe { b.assume_init() }))
}

impl FileLike for PacketSocket {
    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(SOCKFS_MAGIC))
    }

    fn validate_write_access(&self) -> StarryResult {
        Ok(())
    }

    fn read(&self, dst: &mut IoDst) -> StarryResult<usize> {
        self.recv_packet(dst, 0).map(|(n, ..)| n)
    }

    fn write(&self, src: &mut IoSrc) -> StarryResult<usize> {
        self.send_packet(src, None)
    }

    fn stat(&self) -> StarryResult<Kstat> {
        Ok(Kstat {
            ino: self.inode,
            mode: S_IFSOCK | 0o777u32,
            blksize: 4096,
            ..Default::default()
        })
    }

    fn inode_key(&self) -> Option<InodeKey> {
        Some(InodeKey::Socket(self.inode))
    }

    fn path(&self) -> Cow<'_, str> {
        format!("socket:[{}]", self.inode).into()
    }

    fn open_flags(&self) -> u32 {
        O_RDWR
    }

    fn set_nonblocking(&self, nonblocking: bool) -> StarryResult {
        self.non_blocking.store(nonblocking, Ordering::Release);
        Ok(())
    }

    fn nonblocking(&self) -> bool {
        self.non_blocking.load(Ordering::Acquire)
    }

    fn ioctl(
        &self,
        current: &crate::task::UserTaskRef,
        cmd: u32,
        arg: usize,
    ) -> crate::StarryResult<usize> {
        // The SIOCGIF* device ioctls are family-agnostic in Linux sock_ioctl ->
        // dev_ioctl, so AF_PACKET answers them through the same shared helper as
        // the other socket families. Interface visibility (and thus netns
        // scoping) is enforced by device_ioctl's own lookups.
        if let Some(result) = crate::file::net::device_ioctl(&self.network, current, cmd, arg) {
            return result;
        }
        Err(StarryError::NotATty)
    }
}

impl Pollable for PacketSocket {
    fn poll(&self) -> IoEvents {
        let mut events = IoEvents::OUT;
        events.set(IoEvents::IN, !self.state.lock_irqsave().pending.is_empty());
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
