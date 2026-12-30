//! `epoll` implementation.

use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{ffi::c_int, mem::MaybeUninit, time::Duration};

use ax_time::monotonic_time;
use axpoll::{
    IoEvents, Notify, Query, Readiness, Receipt, Role, Subscription,
    mux::{ReadyQueue, WatchId},
};

use super::normal_events;
use crate::{
    PosixError, PosixResult, ctypes,
    imp::fd_ops::{FileDescriptor, FileLike, add_file_like, descriptor, get_file_like},
    sync::Mutex,
};

const EPOLL_READ_EVENTS: u32 =
    ctypes::EPOLLIN | ctypes::EPOLLPRI | ctypes::EPOLLRDNORM | ctypes::EPOLLRDBAND;
const EPOLL_WRITE_EVENTS: u32 = ctypes::EPOLLOUT | ctypes::EPOLLWRNORM | ctypes::EPOLLWRBAND;
const EPOLL_ERROR_EVENTS: u32 = ctypes::EPOLLERR | ctypes::EPOLLHUP | ctypes::EPOLLRDHUP;
const EPOLL_RETURN_EVENTS: u32 = EPOLL_READ_EVENTS | EPOLL_WRITE_EVENTS | EPOLL_ERROR_EVENTS;
const EPOLL_BEHAVIOR_FLAGS: u32 = ctypes::EPOLLET | ctypes::EPOLLONESHOT;
const EPOLL_SUPPORTED_EVENTS: u32 = EPOLL_RETURN_EVENTS | EPOLL_BEHAVIOR_FLAGS;
const EPOLL_CREATE1_SUPPORTED_FLAGS: u32 = ctypes::EPOLL_CLOEXEC;

pub struct EpollInstance {
    ready: Arc<ReadyQueue>,
    watches: Mutex<Watches>,
}

// A duplicated descriptor shares the file but not its descriptor number.
// The weak file reference prevents address reuse while a key exists.
type Key = (c_int, usize);

#[derive(Default)]
struct Watches {
    keys: BTreeMap<Key, WatchId>,
    entries: BTreeMap<WatchId, WatchedEvent>,
}

struct WatchedEvent {
    key: Key,
    file: Weak<dyn FileLike>,
    event: StoredEvent,
    _subscriptions: Vec<Subscription>,
    _close: Subscription,
}

struct OnClose {
    owner: Weak<EpollInstance>,
    id: WatchId,
}

struct StoredEvent(ctypes::epoll_event);

// SAFETY: Only the private watch table transfers the opaque data union. It
// copies the original union back to the caller without interpreting a pointer
// or reading uninitialized high bytes of a narrower member.
unsafe impl Send for StoredEvent {}

/// Creates a new epoll instance with creation flags.
pub fn sys_epoll_create1(flags: c_int) -> c_int {
    debug!("sys_epoll_create1 <= {flags}");
    syscall_body!(sys_epoll_create1, {
        let epoll_instance = EpollInstance::new(flags as usize)?;
        add_file_like(Arc::new(epoll_instance))
    })
}

/// Creates a new epoll instance.
///
/// It returns a file descriptor referring to the new epoll instance.
pub fn sys_epoll_create(size: c_int) -> c_int {
    debug!("sys_epoll_create <= {size}");
    syscall_body!(sys_epoll_create, {
        if size <= 0 {
            return Err(PosixError::EINVAL);
        }
        let epoll_instance = EpollInstance::new(0)?;
        add_file_like(Arc::new(epoll_instance))
    })
}

/// Control interface for an epoll file descriptor
pub unsafe fn sys_epoll_ctl(
    epfd: c_int,
    op: c_int,
    fd: c_int,
    event: *mut ctypes::epoll_event,
) -> c_int {
    debug!("sys_epoll_ctl <= epfd: {epfd} op: {op} fd: {fd}");
    syscall_body!(sys_epoll_ctl, {
        if epfd == fd {
            return Err(PosixError::EINVAL);
        }
        let event = match op as u32 {
            ctypes::EPOLL_CTL_ADD | ctypes::EPOLL_CTL_MOD => {
                if event.is_null() {
                    return Err(PosixError::EFAULT);
                }
                Some(unsafe { &*event })
            }
            ctypes::EPOLL_CTL_DEL => None,
            _ => None,
        };
        let ret = EpollInstance::from_fd(epfd)?.control(op, fd, event)? as c_int;
        Ok(ret)
    })
}

/// Waits for events on the epoll instance referred to by the file descriptor epfd.
pub unsafe fn sys_epoll_wait(
    epfd: c_int,
    events: *mut ctypes::epoll_event,
    maxevents: c_int,
    timeout: c_int,
) -> c_int {
    debug!("sys_epoll_wait <= epfd: {epfd}, maxevents: {maxevents}, timeout: {timeout}");

    syscall_body!(sys_epoll_wait, {
        if maxevents <= 0 {
            return Err(PosixError::EINVAL);
        }
        if events.is_null() {
            return Err(PosixError::EFAULT);
        }
        // SAFETY: the caller provides writable storage, not initialized events.
        let events = unsafe {
            core::slice::from_raw_parts_mut(events.cast::<MaybeUninit<_>>(), maxevents as usize)
        };
        let deadline = (!timeout.is_negative())
            .then(|| monotonic_time() + Duration::from_millis(timeout as u64));
        let epoll_instance = EpollInstance::from_fd(epfd)?;
        crate::imp::wait::candidates(&epoll_instance.ready, deadline, || {
            epoll_instance.scan(Some(events))
        })
    })
}

impl EpollInstance {
    fn new(flags: usize) -> PosixResult<Self> {
        if flags as u32 & !EPOLL_CREATE1_SUPPORTED_FLAGS != 0 {
            return Err(PosixError::EINVAL);
        }
        Ok(Self {
            ready: ReadyQueue::new(),
            watches: Mutex::new(Watches::default()),
        })
    }

    fn from_fd(fd: c_int) -> PosixResult<Arc<Self>> {
        get_file_like(fd)?
            .into_any()
            .downcast::<Self>()
            .map_err(|_| PosixError::EINVAL)
    }

    fn control(
        self: &Arc<Self>,
        op: c_int,
        fd: c_int,
        event: Option<&ctypes::epoll_event>,
    ) -> PosixResult<usize> {
        let op = op as u32;
        if !matches!(
            op,
            ctypes::EPOLL_CTL_ADD | ctypes::EPOLL_CTL_MOD | ctypes::EPOLL_CTL_DEL
        ) {
            return Err(PosixError::EINVAL);
        }
        let entry = descriptor(fd)?;
        let key = (fd, Arc::as_ptr(&entry.file) as *const () as usize);
        if op == ctypes::EPOLL_CTL_DEL {
            let mut watches = self.watches.lock();
            let id = *watches.keys.get(&key).ok_or(PosixError::ENOENT)?;
            let removed = self.unlink(&mut watches, id);
            drop(watches);
            drop(removed);
            return Ok(0);
        }
        let event = *event.ok_or(PosixError::EFAULT)?;
        if event.events & !EPOLL_SUPPORTED_EVENTS != 0 {
            return Err(PosixError::EINVAL);
        }
        // Nested instances remain unsupported by the ArceOS ABI.
        if entry.file.clone().into_any().is::<Self>() {
            return Err(PosixError::ELOOP);
        }

        let mask = normal_events(event_mask(event.events));
        let edge = event.events & ctypes::EPOLLET != 0;
        let oneshot = event.events & ctypes::EPOLLONESHOT != 0;
        let mut subscriptions = Vec::new();
        let mut watches = self.watches.lock();
        let (id, ready) = if op == ctypes::EPOLL_CTL_ADD {
            if watches.keys.contains_key(&key) {
                return Err(PosixError::EEXIST);
            }
            let id = self
                .ready
                .insert(mask, edge, oneshot)
                .map_err(|_| syscalls::Errno::ENOMEM)?;
            let armed = self.arm(&entry, id, &mut subscriptions, mask);
            let Ok((ready, close)) = armed else {
                self.ready.remove(id);
                return Err(syscalls::Errno::ENOMEM.into());
            };
            watches.keys.insert(key, id);
            watches.entries.insert(
                id,
                WatchedEvent {
                    key,
                    file: Arc::downgrade(&entry.file),
                    event: StoredEvent(event),
                    _subscriptions: subscriptions,
                    _close: close,
                },
            );
            (id, ready)
        } else {
            let id = *watches.keys.get(&key).ok_or(PosixError::ENOENT)?;
            let ready = self
                .ready
                .modify(id, mask, edge, oneshot, || {
                    let mut query = Query::probe(mask);
                    let ready = entry.file.poll_ready(&mut query);
                    query.finish().map(|()| ready)
                })
                .map_err(|_| syscalls::Errno::ENOMEM)?;
            watches.entries.get_mut(&id).unwrap().event = StoredEvent(event);
            (id, ready)
        };
        // Publish this snapshot under the same control lock as its mask.
        // A concurrent MOD cannot consume it, and wakeups run after unlock.
        self.ready.activate_with(id, ready, || drop(watches));
        Ok(0)
    }

    fn unlink(&self, watches: &mut Watches, id: WatchId) -> Option<WatchedEvent> {
        let removed = watches.entries.remove(&id)?;
        watches.keys.remove(&removed.key);
        self.ready.remove(id);
        Some(removed)
    }
}

fn event_mask(events: u32) -> IoEvents {
    IoEvents::from_bits_truncate(events & EPOLL_RETURN_EVENTS) | IoEvents::ALWAYS_POLL
}

impl EpollInstance {
    fn arm(
        self: &Arc<Self>,
        entry: &FileDescriptor,
        id: WatchId,
        subscriptions: &mut Vec<Subscription>,
        mask: IoEvents,
    ) -> Result<(IoEvents, Subscription), axpoll::ArmError> {
        let mut q = Query::observe(
            mask,
            Role::Shared,
            true,
            self.ready.target(id),
            subscriptions,
        );
        let ready = entry.file.poll_ready(&mut q);
        q.finish()?;
        let close = entry.close.0.subscribe(
            IoEvents::HUP,
            Role::Shared,
            Arc::new(OnClose {
                owner: Arc::downgrade(self),
                id,
            }),
        )?;
        Ok((ready, close))
    }

    fn scan(&self, mut output: Option<&mut [MaybeUninit<ctypes::epoll_event>]>) -> usize {
        let mut held = Vec::new();
        let watches = self.watches.lock();
        let mut count = 0;
        for _ in 0..self.ready.len() {
            let Some(delivery) = self.ready.claim() else {
                break;
            };
            let watch = &watches.entries[&delivery.id()];
            let Some(file) = watch.file.upgrade() else {
                delivery.discard();
                continue;
            };
            let mask = event_mask(watch.event.0.events);
            let ready =
                normal_events(file.poll_ready(&mut Query::probe(normal_events(mask)))) & mask;
            // File destruction may signal other endpoints. Defer it until unlock.
            held.push(file);
            if ready.is_empty() {
                delivery.discard();
                continue;
            }
            let Some(events) = output.as_deref_mut() else {
                // Non-consuming probes restore the guard at the head.
                count = 1;
                break;
            };
            events[count].write(ctypes::epoll_event {
                events: ready.bits(),
                data: watch.event.0.data,
            });
            delivery.commit();
            count += 1;
            if count == events.len() {
                break;
            }
        }
        drop(watches);
        drop(held);
        count
    }
}

impl Notify for OnClose {
    fn notify(&self, _: IoEvents, _: bool) -> Receipt {
        if let Some(owner) = self.owner.upgrade() {
            let removed = owner.unlink(&mut owner.watches.lock(), self.id);
            drop(removed);
        }
        Receipt::Stale
    }
}

impl Readiness for EpollInstance {
    fn poll_ready(&self, q: &mut Query<'_>) -> IoEvents {
        self.ready.watch(q);
        if self.scan(None) > 0 {
            IoEvents::IN | IoEvents::RDNORM
        } else {
            IoEvents::empty()
        }
    }
}

impl FileLike for EpollInstance {
    fn read(&self, _buf: &mut [u8]) -> PosixResult<usize> {
        Err(PosixError::EINVAL)
    }

    fn write(&self, _buf: &[u8]) -> PosixResult<usize> {
        Err(PosixError::EINVAL)
    }

    fn stat(&self) -> PosixResult<ctypes::stat> {
        let st_mode = 0o600u32; // rw-------
        Ok(ctypes::stat {
            st_ino: 1,
            st_nlink: 1,
            st_mode,
            ..Default::default()
        })
    }

    fn into_any(self: Arc<Self>) -> alloc::sync::Arc<dyn core::any::Any + Send + Sync> {
        self
    }

    fn set_nonblocking(&self, _nonblocking: bool) -> PosixResult {
        Ok(())
    }
}
