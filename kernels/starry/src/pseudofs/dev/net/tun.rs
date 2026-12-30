//! `/dev/net/tun` files, following Linux `drivers/net/tun.c`.
//!
//! `TUNSETIFF` binds a file to a TUN or TAP interface, creating the interface
//! when the name is unused. The interface outlives its last file only with
//! `IFF_PERSIST`. Reads and writes move one frame per call through the
//! interface's [`ax_net_runtime::TunShared`] queues.

use alloc::sync::{Arc, Weak};

use ax_net_runtime::{InterfaceKind, TunEndpoint};
use axfs_ng_vfs::{NodeFlags, VfsError, VfsResult};
use axpoll::{IoEvents, Pollable, SharedRegistrationSink};
use axpoll_set::PollSet;
use bytemuck::{Pod, Zeroable};
use linux_raw_sys::general::{CAP_NET_ADMIN, O_EXCL};

use crate::{
    Errno, StarryError, StarryResult,
    device::{DeviceDriver, DeviceOpen, DeviceOpenAction},
    file::{File, IoDst, IoSrc},
    mm::UserPtr,
    namespace::NetNamespaceView,
    sync::RawSpinLock,
    task::{
        UserTaskRef, current_user_task,
        future::{block_on_user, poll_io},
    },
};

const IFF_TUN: u16 = 0x0001;
const IFF_TAP: u16 = 0x0002;
const IFF_NAPI: u16 = 0x0010;
const IFF_NAPI_FRAGS: u16 = 0x0020;
const IFF_MULTI_QUEUE: u16 = 0x0100;
const IFF_ATTACH_QUEUE: u16 = 0x0200;
const IFF_DETACH_QUEUE: u16 = 0x0400;
const IFF_PERSIST: u16 = 0x0800;
const IFF_NO_PI: u16 = 0x1000;
/// Shares its bit with `IFF_NO_PI`; `TUNGETIFF` sets it while no socket filter
/// is attached, which is always the case here.
const IFF_NOFILTER: u16 = 0x1000;
const IFF_ONE_QUEUE: u16 = 0x2000;
const IFF_VNET_HDR: u16 = 0x4000;
const IFF_TUN_EXCL: u16 = 0x8000;
/// `TUN_FEATURES` this driver implements; `IFF_ONE_QUEUE` is a no-op in Linux.
const TUN_FEATURES: u16 = IFF_NO_PI | IFF_ONE_QUEUE | IFF_MULTI_QUEUE;
const TUN_NODE_FLAGS: NodeFlags = NodeFlags::NON_CACHEABLE
    .union(NodeFlags::STREAM)
    .union(NodeFlags::PACKET);
/// `TUN_FEATURES` Linux offers that are not implemented. Refusing them keeps a
/// caller from assuming virtio headers or NAPI.
const UNSUPPORTED_FEATURES: u16 = IFF_VNET_HDR | IFF_NAPI | IFF_NAPI_FRAGS;

const TUN_PKT_STRIP: u16 = 0x0001;
const TUN_PI_LEN: usize = 4;
const ETH_HLEN: usize = 14;
const ETH_P_IP: u16 = 0x0800;
const ETH_P_IPV6: u16 = 0x86dd;

const IFNAMSIZ: usize = 16;

// `linux-raw-sys` leaves its `if_tun` bindings disabled; these match every
// supported architecture.
const TUNSETIFF: u32 = 0x4004_54ca;
const TUNSETPERSIST: u32 = 0x4004_54cb;
const TUNGETFEATURES: u32 = 0x8004_54cf;
const TUNSETQUEUE: u32 = 0x4004_54d9;
const TUNGETIFF: u32 = 0x8004_54d2;

/// `struct ifreq` on the supported 64-bit targets: the name, then a 24-byte
/// union whose first two bytes are `ifr_flags`.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Ifreq {
    name: [u8; IFNAMSIZ],
    data: [u8; 24],
}

pub(super) struct TunFile {
    network: NetNamespaceView,
    endpoint: RawSpinLock<Weak<TunEndpoint>>,
    readers: Arc<PollSet>,
}

/// The inode names a clone device; attachments belong to its open descriptions.
pub(super) struct TunDevice;

impl DeviceDriver for TunDevice {
    fn open_file(
        &self,
        _current: &UserTaskRef,
        file: ax_fs_ng::File,
        flags: u32,
    ) -> crate::StarryResult<DeviceOpenAction> {
        let session = DeviceOpen::new(Arc::new(TunFile::new()), flags & O_EXCL != 0)?;
        let file = crate::file::File::new_device(file, flags, session)?;
        Ok(DeviceOpenAction::Session(Arc::new(file)))
    }

    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::BadFileDescriptor)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::BadFileDescriptor)
    }

    fn flags(&self) -> NodeFlags {
        TUN_NODE_FLAGS
    }
}

impl TunFile {
    pub(super) fn new() -> Self {
        Self {
            network: NetNamespaceView::current(),
            endpoint: RawSpinLock::new(Weak::new()),
            readers: Arc::new(PollSet::new()),
        }
    }

    fn attached(&self) -> VfsResult<Arc<TunEndpoint>> {
        let endpoint = self.endpoint.lock_irqsave().upgrade();
        endpoint
            .filter(|queue| !queue.is_closed())
            .ok_or(VfsError::BadFileDescriptorState)
    }

    fn set_iff(&self, current: &UserTaskRef, arg: usize) -> VfsResult<usize> {
        let mut ifr = UserPtr::<Ifreq>::from(arg).read(current)?;
        let gate = self.network.tun_control();
        let control = gate.lock();
        if self.attached().is_ok() {
            return Err(VfsError::AlreadyExists);
        }
        let endpoint = attach(
            current,
            &self.network,
            ifreq_name(&ifr)?,
            ifreq_flags(&ifr),
            self.readers.clone(),
        )?;
        let interface = self
            .network
            .runtime()
            .tun_interface(endpoint.shared())
            .ok_or(VfsError::NoSuchDevice)?;
        set_ifreq_name(&mut ifr, &interface.name);
        *self.endpoint.lock_irqsave() = Arc::downgrade(&endpoint);
        drop(control);
        // As in Linux, a fault while copying the name back keeps the attachment.
        UserPtr::<Ifreq>::from(arg).write(current, ifr)?;
        Ok(0)
    }

    fn get_iff(&self, endpoint: &TunEndpoint) -> VfsResult<Ifreq> {
        let mut ifr = Ifreq::zeroed();
        let interface = self
            .network
            .runtime()
            .tun_interface(endpoint.shared())
            .ok_or(VfsError::NoSuchDevice)?;
        set_ifreq_name(&mut ifr, &interface.name);
        let kind = match endpoint.kind() {
            InterfaceKind::Tap => IFF_TAP,
            _ => IFF_TUN,
        };
        let persist = if endpoint.shared().is_persistent() {
            IFF_PERSIST
        } else {
            0
        };
        let disabled = if endpoint.is_enabled() {
            0
        } else {
            IFF_DETACH_QUEUE
        };
        let flags = kind | endpoint.features() | persist | IFF_NOFILTER | disabled;
        ifr.data[..2].copy_from_slice(&flags.to_ne_bytes());
        Ok(ifr)
    }
}

/// Bind one file description to an independently selectable queue.
fn attach(
    current: &UserTaskRef,
    network: &NetNamespaceView,
    name: &str,
    flags: u16,
    readers: Arc<PollSet>,
) -> VfsResult<Arc<TunEndpoint>> {
    let existing = if name.is_empty() {
        None
    } else {
        network.interface_by_name(name)
    };
    let multi = flags & IFF_MULTI_QUEUE != 0;
    let shared = match existing {
        Some(interface) => {
            if flags & IFF_TUN_EXCL != 0 {
                return Err(VfsError::ResourceBusy);
            }
            match interface.kind {
                InterfaceKind::Tun if flags & IFF_TUN != 0 => {}
                InterfaceKind::Tap if flags & IFF_TAP != 0 => {}
                _ => return Err(VfsError::InvalidInput),
            };
            if flags & UNSUPPORTED_FEATURES != 0 {
                return Err(VfsError::InvalidInput);
            }
            let shared = network
                .runtime()
                .tun_shared_by_id(interface.id)
                .ok_or(VfsError::InvalidInput)?;
            if !shared.supports_mode(multi) {
                return Err(VfsError::InvalidInput);
            }
            if !current
                .as_thread()
                .cred()
                .has_cap_in(&network.owner(), CAP_NET_ADMIN)
            {
                return Err(VfsError::OperationNotPermitted);
            }
            shared
        }
        None => {
            if !current
                .as_thread()
                .cred()
                .has_cap_in(&network.owner(), CAP_NET_ADMIN)
            {
                return Err(VfsError::OperationNotPermitted);
            }
            let kind = if flags & IFF_TUN != 0 {
                InterfaceKind::Tun
            } else if flags & IFF_TAP != 0 {
                InterfaceKind::Tap
            } else {
                return Err(VfsError::InvalidInput);
            };
            if flags & UNSUPPORTED_FEATURES != 0 {
                return Err(VfsError::InvalidInput);
            }
            network
                .runtime()
                .create_tun(name, kind)
                .map_err(StarryError::from)?
        }
    };
    shared
        .open_queue(multi, flags & TUN_FEATURES, readers)
        .ok_or(if multi {
            VfsError::ArgumentListTooLong
        } else {
            VfsError::ResourceBusy
        })
}

/// The name `__tun_chr_ioctl` sees after terminating it at `IFNAMSIZ - 1`.
fn ifreq_name(ifr: &Ifreq) -> VfsResult<&str> {
    let name = &ifr.name[..IFNAMSIZ - 1];
    let len = name
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(name.len());
    core::str::from_utf8(&name[..len]).map_err(|_| VfsError::InvalidInput)
}

fn ifreq_flags(ifr: &Ifreq) -> u16 {
    u16::from_ne_bytes([ifr.data[0], ifr.data[1]])
}

fn set_ifreq_name(ifr: &mut Ifreq, name: &str) {
    ifr.name.fill(0);
    ifr.name[..name.len()].copy_from_slice(name.as_bytes());
}

/// `skb->protocol` of a routed frame, reported to readers in `tun_pi`.
fn frame_protocol(kind: InterfaceKind, frame: &[u8]) -> u16 {
    match kind {
        InterfaceKind::Tap => frame.get(12..14).map_or(0, |ethertype| {
            u16::from_be_bytes([ethertype[0], ethertype[1]])
        }),
        _ => match frame.first().map(|byte| byte >> 4) {
            Some(6) => ETH_P_IPV6,
            _ => ETH_P_IP,
        },
    }
}

impl TunFile {
    fn read_frame(&self, dst: &mut IoDst<'_>, nonblocking: bool) -> StarryResult<usize> {
        // Like tun_chr_read_iter, pin one queue across all retries. TUNSETIFF
        // can rebind the file before a reader runs after tun_detach_all.
        let endpoint = self.attached()?;
        let capacity = dst.remaining_mut();
        if capacity == 0 {
            return Ok(0);
        }
        let frame = if nonblocking {
            endpoint.pop_tx().ok_or(StarryError::WouldBlock)?
        } else {
            block_on_user(
                &current_user_task(),
                poll_io(self, IoEvents::IN, false, || {
                    if let Some(frame) = endpoint.pop_tx() {
                        return Ok(frame);
                    }
                    if endpoint.is_closed() {
                        return Err(Errno::EFAULT.into());
                    }
                    Err(StarryError::WouldBlock)
                }),
            )
            .into_result()??
        };
        // tun_put_user checks the packet header space after dequeue.
        if endpoint.features() & IFF_NO_PI == 0 {
            let payload = capacity
                .checked_sub(TUN_PI_LEN)
                .ok_or(StarryError::InvalidInput)?;
            let flags = if payload < frame.len() {
                TUN_PKT_STRIP
            } else {
                0
            };
            let mut pi = [0; TUN_PI_LEN];
            pi[..2].copy_from_slice(&flags.to_ne_bytes());
            pi[2..].copy_from_slice(&frame_protocol(endpoint.kind(), &frame).to_be_bytes());
            dst.write_all(&pi)?;
        }
        let len = frame.len().min(dst.remaining_mut());
        dst.write_all(&frame[..len])?;
        Ok(capacity - dst.remaining_mut())
    }

    fn write_frame(&self, src: &mut IoSrc<'_>) -> StarryResult<usize> {
        // tun_chr_write_iter acquires the binding before tun_get_user reads
        // any data. A concurrent rebind cannot redirect this write.
        let endpoint = self.attached()?;
        let total = src.remaining();
        let no_pi = endpoint.features() & IFF_NO_PI != 0;
        if !no_pi {
            if !(TUN_PI_LEN..=ax_fs_ng::file::MAX_PACKET_RECORD).contains(&total) {
                return Err(StarryError::InvalidInput);
            }
            src.read_exact(&mut [0; TUN_PI_LEN])?;
        }
        let tap = endpoint.kind() == InterfaceKind::Tap;
        if tap && src.remaining() < ETH_HLEN {
            return Err(StarryError::InvalidInput);
        }
        let frame = File::stage_packet_record(src)?;
        if !tap && no_pi && !matches!(frame.first().map(|byte| byte >> 4), Some(4 | 6)) {
            return Err(StarryError::InvalidInput);
        }
        if endpoint.is_closed() || !endpoint.shared().is_up() {
            return Err(Errno::EIO.into());
        }
        endpoint.push_rx(frame.into_boxed_slice());
        Ok(total)
    }
}

impl DeviceDriver for TunFile {
    fn read_packet(&self, dst: &mut IoDst<'_>, nonblocking: bool) -> Option<StarryResult<usize>> {
        Some(self.read_frame(dst, nonblocking))
    }

    fn read_at(&self, mut buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        self.read_frame(&mut buf, true).map_err(Into::into)
    }

    fn write_packet(&self, src: &mut IoSrc<'_>) -> Option<StarryResult<usize>> {
        Some(self.write_frame(src))
    }

    fn write_at(&self, mut buf: &[u8], _offset: u64) -> VfsResult<usize> {
        self.write_frame(&mut buf).map_err(Into::into)
    }

    fn ioctl(&self, current: &UserTaskRef, cmd: u32, arg: usize) -> VfsResult<usize> {
        match cmd {
            TUNGETFEATURES => {
                UserPtr::<u32>::from(arg)
                    .write(current, u32::from(IFF_TUN | IFF_TAP | TUN_FEATURES))?;
                Ok(0)
            }
            TUNSETIFF => self.set_iff(current, arg),
            TUNSETQUEUE => {
                let ifr = UserPtr::<Ifreq>::from(arg).read(current)?;
                let flags = ifreq_flags(&ifr);
                let gate = self.network.tun_control();
                let _control = gate.lock();
                let endpoint = self.attached().map_err(|_| VfsError::InvalidInput)?;
                if flags & (IFF_ATTACH_QUEUE | IFF_DETACH_QUEUE) == 0
                    || !endpoint.set_queue_enabled(flags & IFF_ATTACH_QUEUE != 0)
                {
                    return Err(VfsError::InvalidInput);
                }
                Ok(0)
            }
            _ => {
                let gate = self.network.tun_control();
                let control = gate.lock();
                let endpoint = self.attached()?;
                match cmd {
                    TUNGETIFF => {
                        let ifr = self.get_iff(&endpoint)?;
                        drop(control);
                        UserPtr::<Ifreq>::from(arg).write(current, ifr)?;
                        Ok(0)
                    }
                    TUNSETPERSIST => {
                        endpoint.shared().set_persist(arg != 0);
                        Ok(0)
                    }
                    _ => Err(VfsError::InvalidInput),
                }
            }
        }
    }

    fn as_pollable(&self) -> Option<&dyn Pollable> {
        Some(self)
    }

    fn flags(&self) -> NodeFlags {
        TUN_NODE_FLAGS
    }

    fn close(&self, _exclusive: bool) {
        let gate = self.network.tun_control();
        let _control = gate.lock();
        let Ok(endpoint) = self.attached() else {
            return;
        };
        *self.endpoint.lock_irqsave() = Weak::new();
        let shared = endpoint.shared();
        if endpoint.close_queue() {
            let _ = self.network.runtime().destroy_tun(shared);
        }
    }
}

impl Pollable for TunFile {
    fn poll(&self) -> IoEvents {
        let Ok(endpoint) = self.attached() else {
            return IoEvents::ERR;
        };
        let mut events = IoEvents::empty();
        events.set(IoEvents::IN | IoEvents::RDNORM, endpoint.has_tx());
        events.set(IoEvents::OUT | IoEvents::WRNORM, endpoint.shared().is_up());
        events
    }

    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        // Keep registrations on the open file across deletion and rebind.
        // SAFETY: the file pins this wait set for the registration lifetime.
        unsafe { sink.register_shared(&*self.readers, events | IoEvents::ERR) };
        let ready = self.poll() & (events | IoEvents::ERR);
        if !ready.is_empty() {
            // SAFETY: readiness was sampled after registration without locks.
            unsafe { self.readers.wake(ready) };
        }
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    #[test]
    fn names_stop_before_ifnamsiz() {
        let mut ifr = Ifreq {
            name: [b'a'; IFNAMSIZ],
            data: [0; 24],
        };
        assert_eq!(ifreq_name(&ifr), Ok("aaaaaaaaaaaaaaa"));
        ifr.name[3] = 0;
        assert_eq!(ifreq_name(&ifr), Ok("aaa"));
    }

    #[test]
    fn packet_info_names_the_frame_protocol() {
        assert_eq!(frame_protocol(InterfaceKind::Tun, &[0x45]), ETH_P_IP);
        assert_eq!(frame_protocol(InterfaceKind::Tun, &[0x60]), ETH_P_IPV6);
        let mut frame = [0u8; ETH_HLEN];
        frame[12..].copy_from_slice(&0x0806u16.to_be_bytes());
        assert_eq!(frame_protocol(InterfaceKind::Tap, &frame), 0x0806);
    }
}
