use alloc::{
    borrow::Cow,
    collections::{BTreeMap, VecDeque},
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    mem::size_of,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};

use ax_fs_ng::vfs::RenameObservation;
use ax_lazyinit::LazyLock;
use axfs_ng_vfs::Location;
use axpoll::{IoEvents, Pollable};
use axpoll_set::PollSet;
use linux_raw_sys::{
    general::{
        IN_ACCESS, IN_ALL_EVENTS, IN_ATTRIB, IN_CLOSE_WRITE, IN_CREATE, IN_DELETE, IN_DELETE_SELF,
        IN_IGNORED, IN_ISDIR, IN_MODIFY, IN_MOVE_SELF, IN_MOVED_FROM, IN_MOVED_TO,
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

#[derive(Clone)]
struct Watch {
    inode: InodeKey,
    mask: u32,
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

struct ReplacedInotifyTarget {
    inode: InodeKey,
    is_dir: bool,
    last_link: bool,
}

/// Snapshot of a rename operation captured before namespace mutation.
pub struct RenamedInotifyTarget {
    old_parent: InodeKey,
    old_name: String,
    new_parent: InodeKey,
    new_name: String,
    source_inode: InodeKey,
    source_is_dir: bool,
    target: Option<ReplacedInotifyTarget>,
    no_op: bool,
    exchange: bool,
}

impl RenamedInotifyTarget {
    /// Captures the inode identities, parent directories, names, and link
    /// states involved in a rename prior to execution.
    pub fn from_observation(obs: RenameObservation<'_>, exchange: bool) -> Self {
        let target = obs.target.map(|loc| {
            let is_dir = loc.is_dir();
            let last_link = is_dir || loc.metadata().map_or(true, |meta| meta.nlink <= 1);
            ReplacedInotifyTarget {
                inode: InodeKey::for_location(loc),
                is_dir,
                last_link,
            }
        });
        Self {
            old_parent: InodeKey::for_location(obs.old_parent),
            old_name: String::from(obs.old_name),
            new_parent: InodeKey::for_location(obs.new_parent),
            new_name: String::from(obs.new_name),
            source_inode: InodeKey::for_location(obs.source),
            source_is_dir: obs.source.is_dir(),
            target,
            no_op: obs.no_op,
            exchange,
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
static NEXT_RENAME_COOKIE: AtomicU32 = AtomicU32::new(1);

fn next_rename_cookie() -> u32 {
    loop {
        let cookie = NEXT_RENAME_COOKIE.fetch_add(1, Ordering::Relaxed);
        if cookie != 0 {
            return cookie;
        }
    }
}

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
        if mask == 0 {
            return Err(StarryError::InvalidInput);
        }

        let mut state = self.state.lock();
        if let Some((wd, watch)) = state
            .watches
            .iter_mut()
            .find(|(_, watch)| watch.inode == inode)
        {
            watch.mask = mask;
            return Ok(*wd);
        }

        let wd = state.next_wd;
        state.next_wd = state.next_wd.checked_add(1).ok_or(StarryError::NoMemory)?;
        state.watches.insert(wd, Watch { inode, mask });
        Ok(wd)
    }

    pub fn rm_watch(&self, wd: i32) -> StarryResult {
        let mut state = self.state.lock();
        if state.watches.remove(&wd).is_none() {
            return Err(StarryError::InvalidInput);
        }
        Self::push_event(&mut state.queue, wd, IN_IGNORED, 0, None);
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
    ) {
        let mut state = self.state.lock();
        let events = state
            .watches
            .iter()
            .filter_map(|(wd, watch)| {
                if exact_mask != 0
                    && target == Some(watch.inode)
                    && watch.mask & (exact_mask & IN_ALL_EVENTS) != 0
                {
                    Some((*wd, exact_mask, None))
                } else if let Some((parent_inode, name)) = parent
                    && parent_mask != 0
                    && watch.inode == parent_inode
                    && watch.mask & (parent_mask & IN_ALL_EVENTS) != 0
                {
                    Some((*wd, parent_mask, Some(String::from(name))))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();

        if events.is_empty() {
            return;
        }
        for (wd, mask, name) in events {
            Self::push_event(&mut state.queue, wd, mask, 0, name.as_deref());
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
        let mut events: Vec<(i32, u32, Option<String>)> = Vec::new();
        for (wd, watch) in &state.watches {
            if watch.inode == removed.inode {
                if !removed.is_dir && watch.mask & IN_ATTRIB != 0 {
                    events.push((*wd, IN_ATTRIB, None));
                }
                if removed.last_link && watch.mask & IN_DELETE_SELF != 0 {
                    // Linux inotify_handle_inode_event() clears IN_ISDIR on IN_DELETE_SELF.
                    events.push((*wd, IN_DELETE_SELF, None));
                }
            } else if let Some((parent_inode, name)) = parent
                && watch.inode == parent_inode
                && watch.mask & IN_DELETE != 0
            {
                events.push((*wd, IN_DELETE | dir_mask, Some(String::from(name))));
            }
        }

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
        for (wd, mask, name) in events {
            Self::push_event(&mut state.queue, wd, mask, 0, name.as_deref());
        }
        for wd in removed_self_wds {
            if state.watches.remove(&wd).is_some() {
                Self::push_event(&mut state.queue, wd, IN_IGNORED, 0, None);
            }
        }
        drop(state);
        // Delete events are queued before waking readers.
        unsafe { self.poll_rx.wake(IoEvents::IN) };
    }

    fn notify_rename(&self, renamed: &RenamedInotifyTarget, cookie1: u32, cookie2: u32) {
        let source_dir_mask = if renamed.source_is_dir { IN_ISDIR } else { 0 };
        let mut state = self.state.lock();
        let mut events: Vec<(i32, u32, u32, Option<String>)> = Vec::new();
        let mut removed_wds = Vec::new();

        if renamed.exchange {
            let Some(target) = &renamed.target else {
                return;
            };
            let target_dir_mask = if target.is_dir { IN_ISDIR } else { 0 };

            for (wd, watch) in &state.watches {
                if watch.inode == renamed.old_parent && watch.mask & IN_MOVED_FROM != 0 {
                    events.push((
                        *wd,
                        IN_MOVED_FROM | source_dir_mask,
                        cookie1,
                        Some(renamed.old_name.clone()),
                    ));
                }
                if watch.inode == renamed.new_parent && watch.mask & IN_MOVED_TO != 0 {
                    events.push((
                        *wd,
                        IN_MOVED_TO | source_dir_mask,
                        cookie1,
                        Some(renamed.new_name.clone()),
                    ));
                }
                if watch.inode == renamed.new_parent && watch.mask & IN_MOVED_FROM != 0 {
                    events.push((
                        *wd,
                        IN_MOVED_FROM | target_dir_mask,
                        cookie2,
                        Some(renamed.new_name.clone()),
                    ));
                }
                if watch.inode == renamed.old_parent && watch.mask & IN_MOVED_TO != 0 {
                    events.push((
                        *wd,
                        IN_MOVED_TO | target_dir_mask,
                        cookie2,
                        Some(renamed.old_name.clone()),
                    ));
                }
                if watch.inode == renamed.source_inode && watch.mask & IN_MOVE_SELF != 0 {
                    // Linux fsnotify_move emits IN_MOVE_SELF without IN_ISDIR.
                    events.push((*wd, IN_MOVE_SELF, 0, None));
                }
                if watch.inode == target.inode && watch.mask & IN_MOVE_SELF != 0 {
                    events.push((*wd, IN_MOVE_SELF, 0, None));
                }
            }
        } else {
            for (wd, watch) in &state.watches {
                if watch.inode == renamed.old_parent && watch.mask & IN_MOVED_FROM != 0 {
                    events.push((
                        *wd,
                        IN_MOVED_FROM | source_dir_mask,
                        cookie1,
                        Some(renamed.old_name.clone()),
                    ));
                }
                if watch.inode == renamed.new_parent && watch.mask & IN_MOVED_TO != 0 {
                    events.push((
                        *wd,
                        IN_MOVED_TO | source_dir_mask,
                        cookie1,
                        Some(renamed.new_name.clone()),
                    ));
                }
                if let Some(target) = &renamed.target
                    && watch.inode == target.inode
                {
                    let target_dir_mask = if target.is_dir { IN_ISDIR } else { 0 };
                    if watch.mask & IN_ATTRIB != 0 {
                        events.push((*wd, IN_ATTRIB | target_dir_mask, 0, None));
                    }
                    if target.last_link {
                        if watch.mask & IN_DELETE_SELF != 0 {
                            // Linux inotify_handle_inode_event() clears IN_ISDIR on IN_DELETE_SELF.
                            events.push((*wd, IN_DELETE_SELF, 0, None));
                        }
                        removed_wds.push(*wd);
                    }
                }
                if watch.inode == renamed.source_inode && watch.mask & IN_MOVE_SELF != 0 {
                    // Linux fsnotify_move emits IN_MOVE_SELF without IN_ISDIR.
                    events.push((*wd, IN_MOVE_SELF, 0, None));
                }
            }
        }

        if events.is_empty() && removed_wds.is_empty() {
            return;
        }
        for (wd, mask, cookie, name) in events {
            Self::push_event(&mut state.queue, wd, mask, cookie, name.as_deref());
        }
        for wd in removed_wds {
            if state.watches.remove(&wd).is_some() {
                Self::push_event(&mut state.queue, wd, IN_IGNORED, 0, None);
            }
        }
        drop(state);
        // Rename events are queued before waking readers.
        unsafe { self.poll_rx.wake(IoEvents::IN) };
    }

    fn push_event(
        queue: &mut VecDeque<Vec<u8>>,
        wd: i32,
        mask: u32,
        cookie: u32,
        name: Option<&str>,
    ) {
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
        event.extend_from_slice(&cookie.to_ne_bytes());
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

fn notify_location_mask(loc: &Location, base_mask: u32, include_is_dir: bool) {
    let dir_mask = if include_is_dir && loc.is_dir() {
        IN_ISDIR
    } else {
        0
    };
    let mask = base_mask | dir_mask;
    let target = InodeKey::for_location(loc);
    let parent = location_parent_and_name(loc);
    notify_instances(|inotify| {
        inotify.notify_inode(
            Some(target),
            parent
                .as_ref()
                .map(|(inode, name)| (*inode, name.as_str())),
            mask,
            mask,
        );
    });
}

/// Dispatches an `IN_MODIFY` notification for a file write or truncation.
pub fn notify_modify_location(loc: &Location) {
    notify_location_mask(loc, IN_MODIFY, false);
}

/// Dispatches an `IN_MODIFY` notification preserving `IN_ISDIR` for directory
/// mtime updates.
pub fn notify_modify_kind_location(loc: &Location) {
    notify_location_mask(loc, IN_MODIFY, true);
}

/// Dispatches an `IN_ATTRIB` notification for metadata changes (`chmod`,
/// `chown`, or `utimensat`).
pub fn notify_attrib_location(loc: &Location) {
    notify_location_mask(loc, IN_ATTRIB, true);
}

/// Dispatches an `IN_ACCESS` notification for atime-only updates.
pub fn notify_access_location(loc: &Location) {
    notify_location_mask(loc, IN_ACCESS, true);
}

/// Dispatches an `IN_CLOSE_WRITE` notification when a writable file closes.
pub fn notify_close_write_location(loc: &Location) {
    notify_location_mask(loc, IN_CLOSE_WRITE, false);
}

/// Dispatches an `IN_CREATE` notification to watches on `loc`'s parent directory.
pub fn notify_create_location(loc: &Location, is_dir: bool) {
    let Some((parent_inode, name)) = location_parent_and_name(loc) else {
        return;
    };
    let mask = IN_CREATE | if is_dir { IN_ISDIR } else { 0 };
    notify_instances(|inotify| {
        inotify.notify_inode(None, Some((parent_inode, name.as_str())), 0, mask);
    });
}

/// Dispatches `IN_DELETE`, `IN_DELETE_SELF`, and `IN_IGNORED` notifications for
/// a removed entry.
pub fn notify_delete_target(removed: &RemovedInotifyTarget) {
    notify_instances(|inotify| {
        inotify.notify_delete(removed);
    });
}

/// Dispatches `IN_MOVED_FROM`, `IN_MOVED_TO`, `IN_MOVE_SELF`, and replacement
/// notifications for a completed rename or exchange.
pub fn notify_rename_target(renamed: &RenamedInotifyTarget) {
    if renamed.no_op {
        return;
    }
    let cookie1 = next_rename_cookie();
    let cookie2 = if renamed.exchange {
        next_rename_cookie()
    } else {
        0
    };
    notify_instances(|inotify| {
        inotify.notify_rename(renamed, cookie1, cookie2);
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
