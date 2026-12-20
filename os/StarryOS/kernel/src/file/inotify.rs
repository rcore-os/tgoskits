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
use axfs_ng_vfs::{Location, VfsError};
use axpoll::{IoEvents, Pollable};
use axpoll_set::PollSet;
use linux_raw_sys::{
    general::{
        IN_ALL_EVENTS, IN_CLOSE_WRITE, IN_CREATE, IN_DELETE, IN_DELETE_SELF, IN_DONT_FOLLOW,
        IN_EXCL_UNLINK, IN_IGNORED, IN_ISDIR, IN_MASK_ADD, IN_MASK_CREATE, IN_MODIFY, IN_ONESHOT,
        IN_ONLYDIR, IN_Q_OVERFLOW, IN_UNMOUNT,
    },
    ioctl::FIONREAD,
};

use crate::{
    StarryError, StarryResult,
    file::{FileLike, InodeKey, IoDst, IoSrc, StatfsIdentity},
    mm::VmMutPtr,
    sync::Mutex,
    task::{
        current_user_task,
        future::{block_on_user, poll_io},
    },
};

const INOTIFY_EVENT_SIZE: usize = 16;
const MAX_QUEUED_EVENTS: usize = 1024;

/// All valid `IN_*` bits accepted by Linux `inotify_add_watch`.
pub(crate) const ALL_INOTIFY_BITS: u32 = IN_ALL_EVENTS
    | IN_UNMOUNT
    | IN_Q_OVERFLOW
    | IN_IGNORED
    | IN_ONLYDIR
    | IN_DONT_FOLLOW
    | IN_EXCL_UNLINK
    | IN_MASK_ADD
    | IN_MASK_CREATE
    | IN_ISDIR
    | IN_ONESHOT;

#[derive(Clone)]
struct Watch {
    inode: InodeKey,
    mask: u32,
    oneshot: bool,
    excl_unlink: bool,
}

/// Snapshot of a removed directory entry captured before namespace unlink.
pub struct RemovedInotifyTarget {
    inode: InodeKey,
    parent: Option<(InodeKey, String)>,
    is_dir: bool,
    last_link: bool,
}

impl RemovedInotifyTarget {
    /// Captures the inode identity, parent directory entry, and final-link
    /// status of `loc` prior to unlink.
    pub fn from_location(loc: &Location, is_dir: bool) -> Self {
        let last_link = is_dir || loc.metadata().map_or(true, |meta| meta.nlink <= 1);
        Self {
            inode: InodeKey::for_location(loc),
            parent: location_parent_and_name(loc),
            is_dir,
            last_link,
        }
    }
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

    pub fn add_watch(&self, inode: InodeKey, mask: u32) -> StarryResult<i32> {
        if mask == 0 || (mask & !ALL_INOTIFY_BITS) != 0 {
            return Err(StarryError::InvalidInput);
        }
        if (mask & IN_MASK_ADD != 0) && (mask & IN_MASK_CREATE != 0) {
            return Err(StarryError::InvalidInput);
        }

        let event_mask = mask & IN_ALL_EVENTS;
        let oneshot = mask & IN_ONESHOT != 0;
        let excl_unlink = mask & IN_EXCL_UNLINK != 0;
        let replace = mask & IN_MASK_ADD == 0;
        let create_only = mask & IN_MASK_CREATE != 0;

        let mut state = self.state.lock();
        if let Some((wd, watch)) = state
            .watches
            .iter_mut()
            .find(|(_, watch)| watch.inode == inode)
        {
            if create_only {
                return Err(StarryError::AlreadyExists);
            }
            if replace {
                watch.mask = event_mask;
                watch.oneshot = oneshot;
                watch.excl_unlink = excl_unlink;
            } else {
                watch.mask |= event_mask;
                watch.oneshot |= oneshot;
                watch.excl_unlink |= excl_unlink;
            }
            return Ok(*wd);
        }

        let wd = state.next_wd;
        state.next_wd = state.next_wd.checked_add(1).ok_or(StarryError::NoMemory)?;
        state.watches.insert(
            wd,
            Watch {
                inode,
                mask: event_mask,
                oneshot,
                excl_unlink,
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

    fn notify_inode(
        &self,
        target: Option<InodeKey>,
        parent: Option<(InodeKey, &str)>,
        exact_mask: u32,
        parent_mask: u32,
        unlinked: bool,
    ) {
        let mut state = self.state.lock();
        let events = state
            .watches
            .iter()
            .filter_map(|(wd, watch)| {
                if unlinked && watch.excl_unlink {
                    return None;
                }
                if exact_mask != 0
                    && target == Some(watch.inode)
                    && watch.mask & (exact_mask & IN_ALL_EVENTS) != 0
                {
                    Some((*wd, exact_mask, None, watch.oneshot))
                } else if let Some((parent_inode, name)) = parent
                    && parent_mask != 0
                    && watch.inode == parent_inode
                    && watch.mask & (parent_mask & IN_ALL_EVENTS) != 0
                {
                    Some((*wd, parent_mask, Some(String::from(name)), watch.oneshot))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();

        if events.is_empty() {
            return;
        }
        for (wd, mask, name, oneshot) in events {
            Self::push_event(&mut state.queue, wd, mask, name.as_deref());
            if oneshot && state.watches.remove(&wd).is_some() {
                Self::push_event(&mut state.queue, wd, IN_IGNORED, None);
            }
        }
        drop(state);
        // Inotify events are queued before waking readers.
        unsafe { self.poll_rx.wake(IoEvents::IN) };
    }

    fn notify_delete(&self, removed: &RemovedInotifyTarget) {
        let dir_mask = if removed.is_dir { IN_ISDIR } else { 0 };
        let parent = removed
            .parent
            .as_ref()
            .map(|(inode, name)| (*inode, name.as_str()));
        let mut state = self.state.lock();
        let events = state
            .watches
            .iter()
            .filter_map(|(wd, watch)| {
                if removed.last_link
                    && watch.inode == removed.inode
                    && watch.mask & IN_DELETE_SELF != 0
                {
                    // Linux inotify_handle_inode_event() clears IN_ISDIR on IN_DELETE_SELF.
                    Some((*wd, IN_DELETE_SELF, None, watch.oneshot))
                } else if let Some((parent_inode, name)) = parent
                    && watch.inode == parent_inode
                    && watch.mask & IN_DELETE != 0
                {
                    Some((
                        *wd,
                        IN_DELETE | dir_mask,
                        Some(String::from(name)),
                        watch.oneshot,
                    ))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();

        let mut removed_self_wds = Vec::new();
        if removed.last_link {
            for (wd, watch) in &state.watches {
                if watch.inode == removed.inode {
                    removed_self_wds.push(*wd);
                }
            }
        }

        if events.is_empty() && removed_self_wds.is_empty() {
            return;
        }
        for (wd, mask, name, oneshot) in events {
            Self::push_event(&mut state.queue, wd, mask, name.as_deref());
            if oneshot && state.watches.remove(&wd).is_some() {
                Self::push_event(&mut state.queue, wd, IN_IGNORED, None);
            }
        }
        for wd in removed_self_wds {
            if state.watches.remove(&wd).is_some() {
                Self::push_event(&mut state.queue, wd, IN_IGNORED, None);
            }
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

fn location_parent_and_name(loc: &Location) -> Option<(InodeKey, String)> {
    if loc.is_root() {
        return None;
    }
    let parent = loc.parent()?;
    let name = loc.name();
    if name.is_empty() {
        return None;
    }
    Some((InodeKey::for_location(&parent), name.into_owned()))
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

fn notify_instances(notify: impl Fn(&Inotify)) {
    let instances = {
        let mut registry = INOTIFY_INSTANCES.lock();
        snapshot_live_instances(&mut registry)
    };
    for inotify in instances {
        notify(&inotify);
    }
}

fn is_location_unlinked(loc: &Location) -> bool {
    if loc.is_root() || loc.is_root_of_mount() {
        return false;
    }
    let Some(parent) = loc.parent() else {
        return false;
    };
    let name = loc.name();
    match parent.lookup_no_follow(name.as_ref()) {
        Ok(current) => !current.ptr_eq(loc),
        Err(VfsError::NotFound) => true,
        Err(_) => false,
    }
}

pub fn notify_modify_location(loc: &Location) {
    let target = InodeKey::for_location(loc);
    let parent = location_parent_and_name(loc);
    let unlinked = is_location_unlinked(loc);
    notify_instances(|inotify| {
        inotify.notify_inode(
            Some(target),
            parent
                .as_ref()
                .map(|(inode, name)| (*inode, name.as_str())),
            IN_MODIFY,
            IN_MODIFY,
            unlinked,
        );
    });
}

pub fn notify_close_write_location(loc: &Location) {
    let target = InodeKey::for_location(loc);
    let parent = location_parent_and_name(loc);
    let unlinked = is_location_unlinked(loc);
    notify_instances(|inotify| {
        inotify.notify_inode(
            Some(target),
            parent
                .as_ref()
                .map(|(inode, name)| (*inode, name.as_str())),
            IN_CLOSE_WRITE,
            IN_CLOSE_WRITE,
            unlinked,
        );
    });
}

/// Dispatches an `IN_CREATE` notification to watches on `loc`'s parent directory.
pub fn notify_create_location(loc: &Location, is_dir: bool) {
    let Some((parent_inode, name)) = location_parent_and_name(loc) else {
        return;
    };
    let mask = IN_CREATE | if is_dir { IN_ISDIR } else { 0 };
    notify_instances(|inotify| {
        inotify.notify_inode(None, Some((parent_inode, name.as_str())), 0, mask, false);
    });
}

/// Dispatches `IN_DELETE`, `IN_DELETE_SELF`, and `IN_IGNORED` notifications for
/// a removed entry.
pub fn notify_delete_target(removed: &RemovedInotifyTarget) {
    notify_instances(|inotify| {
        inotify.notify_delete(removed);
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
