use alloc::{
    borrow::Cow,
    collections::{BTreeMap, VecDeque},
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    mem::size_of,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_lazyinit::LazyLock;
use axpoll::{IoEvents, Pollable};
use axpoll_set::PollSet;
use linux_raw_sys::{
    general::{
        IN_ALL_EVENTS, IN_CLOSE_WRITE, IN_CREATE, IN_DELETE, IN_DELETE_SELF, IN_IGNORED, IN_ISDIR,
        IN_MASK_ADD, IN_MASK_CREATE, IN_MODIFY, IN_ONESHOT,
    },
    ioctl::FIONREAD,
};

use crate::{
    StarryError, StarryResult,
    file::{FileLike, IoDst, IoSrc, StatfsIdentity},
    mm::VmMutPtr,
    sync::Mutex,
    task::{
        current_user_task,
        future::{block_on_user, poll_io},
    },
};

const INOTIFY_EVENT_SIZE: usize = 16;
const MAX_QUEUED_EVENTS: usize = 1024;

#[derive(Clone)]
struct Watch {
    path: String,
    mask: u32,
}

#[derive(Default)]
struct InotifyState {
    next_wd: i32,
    watches: BTreeMap<i32, Watch>,
    queue: VecDeque<Vec<u8>>,
}

pub struct Inotify {
    non_blocking: AtomicBool,
    state: Mutex<InotifyState>,
    poll_rx: PollSet,
}

static INOTIFY_INSTANCES: LazyLock<Mutex<Vec<Weak<Inotify>>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

impl Inotify {
    pub fn new() -> Arc<Self> {
        let inotify = Arc::new(Self {
            non_blocking: AtomicBool::new(false),
            state: Mutex::new(InotifyState {
                next_wd: 1,
                ..InotifyState::default()
            }),
            poll_rx: PollSet::new(),
        });
        INOTIFY_INSTANCES.lock().push(Arc::downgrade(&inotify));
        inotify
    }

    pub fn add_watch(&self, path: String, mask: u32) -> StarryResult<i32> {
        if mask == 0 || (mask & IN_MASK_ADD != 0 && mask & IN_MASK_CREATE != 0) {
            return Err(StarryError::InvalidInput);
        }

        let stored_mask = mask & (IN_ALL_EVENTS | IN_ONESHOT);
        let mut state = self.state.lock();
        if let Some((wd, watch)) = state
            .watches
            .iter_mut()
            .find(|(_, watch)| watch.path == path)
        {
            if mask & IN_MASK_CREATE != 0 {
                return Err(StarryError::AlreadyExists);
            }
            if mask & IN_MASK_ADD != 0 {
                watch.mask |= stored_mask;
            } else {
                watch.mask = stored_mask;
            }
            return Ok(*wd);
        }

        let wd = state.next_wd;
        state.next_wd = state.next_wd.checked_add(1).ok_or(StarryError::NoMemory)?;
        state.watches.insert(
            wd,
            Watch {
                path,
                mask: stored_mask,
            },
        );
        Ok(wd)
    }

    pub fn rm_watch(&self, wd: i32) -> StarryResult {
        let mut state = self.state.lock();
        if state.watches.remove(&wd).is_none() {
            return Err(StarryError::InvalidInput);
        }
        Self::push_event(&mut state.queue, wd, IN_IGNORED, None);
        drop(state);
        // Inotify event is queued before waking readers.
        unsafe { self.poll_rx.wake(IoEvents::IN) };
        Ok(())
    }

    fn notify_path(&self, path: &str, exact_mask: u32, parent_mask: u32) {
        let mut state = self.state.lock();
        let parent = parent_and_name(path);
        let events = state
            .watches
            .iter()
            .filter_map(|(wd, watch)| {
                let oneshot = watch.mask & IN_ONESHOT != 0;
                match parent {
                    _ if exact_mask != 0
                        && watch.path == path
                        && watch.mask & (exact_mask & IN_ALL_EVENTS) != 0 =>
                    {
                        Some((*wd, exact_mask, None, oneshot))
                    }
                    Some((parent, name))
                        if parent_mask != 0
                            && watch.path == parent
                            && watch.mask & (parent_mask & IN_ALL_EVENTS) != 0 =>
                    {
                        Some((*wd, parent_mask, Some(String::from(name)), oneshot))
                    }
                    _ => None,
                }
            })
            .collect::<Vec<_>>();

        if events.is_empty() {
            return;
        }
        let mut removed = Vec::new();
        for (wd, mask, name, oneshot) in events {
            Self::push_event(&mut state.queue, wd, mask, name.as_deref());
            if oneshot {
                Self::push_event(&mut state.queue, wd, IN_IGNORED, None);
                removed.push(wd);
            }
        }
        for wd in removed {
            state.watches.remove(&wd);
        }
        drop(state);
        // Inotify events are queued before waking readers.
        unsafe { self.poll_rx.wake(IoEvents::IN) };
    }

    fn notify_delete(&self, path: &str, is_dir: bool) {
        let dir_mask = if is_dir { IN_ISDIR } else { 0 };
        let mut state = self.state.lock();
        let parent = parent_and_name(path);
        let mut events = Vec::new();
        let mut removed = Vec::new();

        for (wd, watch) in &state.watches {
            if watch.path == path {
                if watch.mask & IN_DELETE_SELF != 0 {
                    events.push((*wd, IN_DELETE_SELF, None));
                }
                events.push((*wd, IN_IGNORED, None));
                removed.push(*wd);
            } else if let Some((parent, name)) = parent
                && watch.path == parent
                && watch.mask & IN_DELETE != 0
            {
                events.push((*wd, IN_DELETE | dir_mask, Some(String::from(name))));
                if watch.mask & IN_ONESHOT != 0 {
                    events.push((*wd, IN_IGNORED, None));
                    removed.push(*wd);
                }
            }
        }

        if events.is_empty() {
            return;
        }
        for (wd, mask, name) in events {
            Self::push_event(&mut state.queue, wd, mask, name.as_deref());
        }
        for wd in removed {
            state.watches.remove(&wd);
        }
        drop(state);
        // Delete events are queued before waking readers.
        unsafe { self.poll_rx.wake(IoEvents::IN) };
    }

    fn push_event(queue: &mut VecDeque<Vec<u8>>, wd: i32, mask: u32, name: Option<&str>) {
        if queue.len() >= MAX_QUEUED_EVENTS {
            queue.pop_front();
        }

        let name = name.map(str::as_bytes);
        let name_len = name
            .map(|name| align_event_name_len(name.len() + 1))
            .unwrap_or_default();

        let mut event = Vec::with_capacity(INOTIFY_EVENT_SIZE + name_len);
        event.extend_from_slice(&wd.to_ne_bytes());
        event.extend_from_slice(&mask.to_ne_bytes());
        event.extend_from_slice(&0u32.to_ne_bytes());
        event.extend_from_slice(&(name_len as u32).to_ne_bytes());
        if let Some(name) = name {
            event.extend_from_slice(name);
            event.resize(INOTIFY_EVENT_SIZE + name_len, 0);
        }
        queue.push_back(event);
    }
}

impl FileLike for Inotify {
    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(
            linux_raw_sys::general::ANON_INODE_FS_MAGIC,
        ))
    }

    fn validate_write_access(&self) -> StarryResult {
        Err(StarryError::BadFileDescriptor)
    }

    fn read(&self, dst: &mut IoDst) -> StarryResult<usize> {
        if dst.remaining_mut() < INOTIFY_EVENT_SIZE {
            return Err(StarryError::InvalidInput);
        }

        let task = current_user_task();
        block_on_user(
            &task,
            poll_io(self, IoEvents::IN, self.nonblocking(), || {
                let mut state = self.state.lock();
                let mut written = 0;
                while let Some(event) = state.queue.front() {
                    if dst.remaining_mut() < event.len() {
                        if written == 0 {
                            return Err(StarryError::InvalidInput);
                        }
                        break;
                    }
                    written += dst.write(event)?;
                    state.queue.pop_front();
                }
                if written == 0 {
                    Err(crate::StarryError::WouldBlock)
                } else {
                    Ok(written)
                }
            }),
        )
        .into_result()?
    }

    fn write(&self, _src: &mut IoSrc) -> StarryResult<usize> {
        Err(StarryError::BadFileDescriptor)
    }

    fn nonblocking(&self) -> bool {
        self.non_blocking.load(Ordering::Acquire)
    }

    fn set_nonblocking(&self, non_blocking: bool) -> StarryResult {
        self.non_blocking.store(non_blocking, Ordering::Release);
        Ok(())
    }

    fn path(&self) -> Cow<'_, str> {
        "anon_inode:[inotify]".into()
    }

    fn ioctl(
        &self,
        current: &crate::task::UserTaskRef,
        cmd: u32,
        arg: usize,
    ) -> crate::StarryResult<usize> {
        match cmd {
            FIONREAD => {
                let pending = self
                    .state
                    .lock()
                    .queue
                    .iter()
                    .map(Vec::len)
                    .sum::<usize>()
                    .min(u32::MAX as usize) as u32;
                (arg as *mut u32).vm_write(current, pending)?;
                Ok(0)
            }
            _ => Err(StarryError::NotATty),
        }
    }
}

impl Pollable for Inotify {
    fn poll(&self) -> IoEvents {
        let mut events = IoEvents::empty();
        events.set(IoEvents::IN, !self.state.lock().queue.is_empty());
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

fn parent_and_name(path: &str) -> Option<(&str, &str)> {
    let (parent, name) = path.rsplit_once('/')?;
    if name.is_empty() {
        None
    } else if parent.is_empty() {
        Some(("/", name))
    } else {
        Some((parent, name))
    }
}

fn align_event_name_len(len: usize) -> usize {
    let align = size_of::<usize>();
    (len + align - 1) & !(align - 1)
}

fn snapshot_live_instances<T>(instances: &mut Vec<Weak<T>>) -> Vec<Arc<T>> {
    let mut live = Vec::with_capacity(instances.len());
    instances.retain(|instance| {
        if let Some(instance) = instance.upgrade() {
            live.push(instance);
            true
        } else {
            false
        }
    });
    live
}

fn notify_instances(path: &str, notify: impl Fn(&Inotify, &str)) {
    if path == "<error>" {
        return;
    }

    let instances = {
        let mut registry = INOTIFY_INSTANCES.lock();
        snapshot_live_instances(&mut registry)
    };
    for inotify in instances {
        notify(&inotify, path);
    }
}

pub fn notify_modify_path(path: &str) {
    notify_instances(path, |inotify, path| {
        inotify.notify_path(path, IN_MODIFY, IN_MODIFY);
    });
}

pub fn notify_close_write_path(path: &str) {
    notify_instances(path, |inotify, path| {
        inotify.notify_path(path, IN_CLOSE_WRITE, IN_CLOSE_WRITE);
    });
}

pub fn notify_create_path(path: &str, is_dir: bool) {
    let mask = IN_CREATE | if is_dir { IN_ISDIR } else { 0 };
    notify_instances(path, |inotify, path| {
        inotify.notify_path(path, 0, mask);
    });
}

pub fn notify_delete_path(path: &str, is_dir: bool) {
    notify_instances(path, |inotify, path| {
        inotify.notify_delete(path, is_dir);
    });
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use alloc::vec;

    use super::*;

    #[test]
    fn live_instance_snapshot_is_owned_and_prunes_stale_entries() {
        let live = Arc::new(7_u8);
        let stale = Arc::new(9_u8);
        let mut instances = vec![Arc::downgrade(&live), Arc::downgrade(&stale)];
        drop(stale);

        let snapshot = snapshot_live_instances(&mut instances);
        instances.push(Arc::downgrade(&live));

        assert_eq!(snapshot.len(), 1);
        assert_eq!(*snapshot[0], 7);
        assert_eq!(instances.len(), 2);
    }
}
