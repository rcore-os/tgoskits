use alloc::{
    borrow::Cow,
    collections::{BTreeMap, VecDeque},
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    mem::size_of,
    sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
};

use ax_lazyinit::LazyLock;
use axfs_ng_vfs::{DentryPosition, Location, RenameObservation};
use axpoll::{IoEvents, Pollable};
use axpoll_set::PollSet;
use linux_raw_sys::{
    general::{
        IN_ALL_EVENTS, IN_ATTRIB, IN_CLOSE_WRITE, IN_CREATE, IN_DELETE, IN_DELETE_SELF,
        IN_EXCL_UNLINK, IN_IGNORED, IN_ISDIR, IN_MASK_ADD, IN_MASK_CREATE, IN_MODIFY,
        IN_MOVE_SELF, IN_MOVED_FROM, IN_MOVED_TO, IN_ONESHOT,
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

#[derive(Clone, Copy)]
struct Watch {
    inode: InodeKey,
    mask: u32,
}

#[derive(Clone, Copy)]
struct InodeEvent<'a> {
    target_inode: InodeKey,
    parent_inode: Option<InodeKey>,
    name: Option<&'a str>,
    exact_mask: u32,
    parent_mask: u32,
    unlinked: bool,
}

/// Snapshot of a removed directory entry captured inside the VFS write transaction.
pub(crate) struct RemovedInotifyTarget {
    inode: InodeKey,
    parent_inode: Option<InodeKey>,
    name: Option<String>,
    is_dir: bool,
    target_destroyed: bool,
}

impl RemovedInotifyTarget {
    pub(crate) fn from_location(loc: &Location, is_dir: bool) -> Self {
        let inode = InodeKey::for_location(loc);
        let parent_inode = loc.parent().map(|parent| InodeKey::for_location(&parent));
        let name = location_name(loc);
        let target_destroyed =
            is_dir || loc.metadata().map(|meta| meta.nlink <= 1).unwrap_or(true);
        Self {
            inode,
            parent_inode,
            name,
            is_dir,
            target_destroyed,
        }
    }
}

#[derive(Clone, Copy)]
struct ReplacedTarget {
    inode: InodeKey,
    is_dir: bool,
    destroyed: bool,
}

#[derive(Clone, Copy)]
struct RenameMove<'a> {
    old_inode: InodeKey,
    old_dir_inode: InodeKey,
    old_name: &'a str,
    new_dir_inode: InodeKey,
    new_name: &'a str,
    is_dir: bool,
}

/// Snapshot of a rename/exchange operation captured inside the VFS write transaction.
pub(crate) struct RenamedInotifyTarget {
    old_inode: InodeKey,
    old_dir_inode: InodeKey,
    old_name: String,
    old_is_dir: bool,
    new_dir_inode: InodeKey,
    new_name: String,
    replaced: Option<ReplacedTarget>,
    exchange: bool,
}

impl RenamedInotifyTarget {
    pub(crate) fn from_observation(obs: RenameObservation<'_>) -> Option<Self> {
        if obs.no_op || !has_live_instances() {
            return None;
        }
        let old_inode = InodeKey::for_location(obs.source);
        let exchange = obs.options.exchange();
        let replaced = match obs.target {
            Some(target_loc) => {
                let target_inode = InodeKey::for_location(target_loc);
                if old_inode == target_inode {
                    return None;
                }
                let is_dir = target_loc.is_dir();
                let destroyed = if exchange {
                    false
                } else {
                    is_dir
                        || target_loc
                            .metadata()
                            .map(|meta| meta.nlink <= 1)
                            .unwrap_or(true)
                };
                Some(ReplacedTarget {
                    inode: target_inode,
                    is_dir,
                    destroyed,
                })
            }
            None => {
                if exchange {
                    return None;
                }
                None
            }
        };
        Some(Self {
            old_inode,
            old_dir_inode: InodeKey::for_location(obs.source_dir),
            old_name: String::from(obs.source_name),
            old_is_dir: obs.source.is_dir(),
            new_dir_inode: InodeKey::for_location(obs.target_dir),
            new_name: String::from(obs.target_name),
            replaced,
            exchange,
        })
    }

    pub(crate) fn is_exchange(&self) -> bool {
        self.exchange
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
static LIVE_INOTIFY_COUNT: AtomicUsize = AtomicUsize::new(0);
static NEXT_RENAME_COOKIE: AtomicU32 = AtomicU32::new(1);

fn next_rename_cookie() -> u32 {
    loop {
        let cookie = NEXT_RENAME_COOKIE.fetch_add(1, Ordering::Relaxed);
        if cookie != 0 {
            return cookie;
        }
    }
}

impl Drop for Inotify {
    fn drop(&mut self) {
        LIVE_INOTIFY_COUNT.fetch_sub(1, Ordering::Release);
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
        // Publish the live count after registering the instance and before
        // returning it to callers that can add watches.
        LIVE_INOTIFY_COUNT.fetch_add(1, Ordering::Release);
        inotify
    }

    pub fn add_watch(&self, inode: InodeKey, mask: u32) -> StarryResult<i32> {
        if mask == 0 || (mask & IN_MASK_ADD != 0 && mask & IN_MASK_CREATE != 0) {
            return Err(StarryError::InvalidInput);
        }

        let stored_mask = mask & (IN_ALL_EVENTS | IN_ONESHOT | IN_EXCL_UNLINK);
        let mut state = self.state.lock();
        if let Some((wd, watch)) = state
            .watches
            .iter_mut()
            .find(|(_, watch)| watch.inode == inode)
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
                inode,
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
        Self::push_event(&mut state.queue, wd, IN_IGNORED, 0, None);
        drop(state);
        // Inotify event is queued before waking readers.
        unsafe { self.poll_rx.wake(IoEvents::IN) };
        Ok(())
    }

    fn enqueue_inode_event(&self, event: &InodeEvent<'_>) -> bool {
        let InodeEvent {
            target_inode,
            parent_inode,
            name,
            exact_mask,
            parent_mask,
            unlinked,
        } = *event;
        let mut state = self.state.lock();
        let events = state
            .watches
            .iter()
            .filter_map(|(wd, watch)| {
                if unlinked && watch.mask & IN_EXCL_UNLINK != 0 {
                    return None;
                }
                let oneshot = watch.mask & IN_ONESHOT != 0;
                if exact_mask != 0
                    && watch.inode == target_inode
                    && watch.mask & (exact_mask & IN_ALL_EVENTS) != 0
                {
                    return Some((*wd, exact_mask, None, oneshot));
                }
                if parent_mask == 0 || watch.mask & (parent_mask & IN_ALL_EVENTS) == 0 {
                    return None;
                }
                let (Some(pino), Some(entry_name)) = (parent_inode, name) else {
                    return None;
                };
                if entry_name.is_empty() || watch.inode != pino {
                    return None;
                }
                Some((*wd, parent_mask, Some(String::from(entry_name)), oneshot))
            })
            .collect::<Vec<_>>();

        if events.is_empty() {
            return false;
        }
        let mut removed = Vec::new();
        for (wd, mask, name, oneshot) in events {
            Self::push_event(&mut state.queue, wd, mask, 0, name.as_deref());
            if oneshot {
                Self::push_event(&mut state.queue, wd, IN_IGNORED, 0, None);
                removed.push(wd);
            }
        }
        for wd in removed {
            state.watches.remove(&wd);
        }
        true
    }

    fn enqueue_delete(&self, target: &RemovedInotifyTarget) -> bool {
        let dir_mask = if target.is_dir { IN_ISDIR } else { 0 };
        let mut state = self.state.lock();
        let mut target_events = Vec::new();
        let mut parent_events = Vec::new();
        let mut removed = Vec::new();

        for (wd, watch) in &state.watches {
            if watch.inode == target.inode {
                if !target.is_dir && watch.mask & IN_ATTRIB != 0 {
                    target_events.push((*wd, IN_ATTRIB, None));
                    if watch.mask & IN_ONESHOT != 0 {
                        target_events.push((*wd, IN_IGNORED, None));
                        removed.push(*wd);
                        continue;
                    }
                }
                if target.target_destroyed {
                    if watch.mask & IN_DELETE_SELF != 0 {
                        // Linux strips IN_ISDIR from self-referencing delete events.
                        target_events.push((*wd, IN_DELETE_SELF, None));
                    }
                    target_events.push((*wd, IN_IGNORED, None));
                    removed.push(*wd);
                }
                continue;
            }
            if watch.mask & IN_DELETE == 0 {
                continue;
            }
            let (Some(pino), Some(entry_name)) = (target.parent_inode, target.name.as_deref())
            else {
                continue;
            };
            if !entry_name.is_empty() && watch.inode == pino {
                parent_events.push((*wd, IN_DELETE | dir_mask, Some(String::from(entry_name))));
                if watch.mask & IN_ONESHOT != 0 {
                    parent_events.push((*wd, IN_IGNORED, None));
                    removed.push(*wd);
                }
            }
        }

        if target_events.is_empty() && parent_events.is_empty() {
            return false;
        }
        for (wd, mask, name) in target_events.into_iter().chain(parent_events) {
            Self::push_event(&mut state.queue, wd, mask, 0, name.as_deref());
        }
        for wd in removed {
            state.watches.remove(&wd);
        }
        true
    }

    fn emit_to_watches(
        state: &mut InotifyState,
        removed: &mut Vec<i32>,
        inode: InodeKey,
        event_bit: u32,
        emitted_mask: u32,
        cookie: u32,
        name: Option<&str>,
    ) -> bool {
        let matches: Vec<(i32, bool)> = state
            .watches
            .iter()
            .filter_map(|(wd, watch)| {
                (!removed.contains(wd) && watch.inode == inode && watch.mask & event_bit != 0)
                    .then_some((*wd, watch.mask & IN_ONESHOT != 0))
            })
            .collect();
        if matches.is_empty() {
            return false;
        }
        for (wd, oneshot) in matches {
            Self::push_event(&mut state.queue, wd, emitted_mask, cookie, name);
            if oneshot {
                Self::push_event(&mut state.queue, wd, IN_IGNORED, 0, None);
                removed.push(wd);
            }
        }
        true
    }

    fn enqueue_rename(
        &self,
        event: &RenameMove<'_>,
        cookie: u32,
        replaced: Option<ReplacedTarget>,
    ) -> bool {
        let dir_mask = if event.is_dir { IN_ISDIR } else { 0 };
        let mut state = self.state.lock();
        let mut removed = Vec::new();
        let mut emitted = false;

        emitted |= Self::emit_to_watches(
            &mut state,
            &mut removed,
            event.old_dir_inode,
            IN_MOVED_FROM,
            IN_MOVED_FROM | dir_mask,
            cookie,
            Some(event.old_name),
        );
        emitted |= Self::emit_to_watches(
            &mut state,
            &mut removed,
            event.new_dir_inode,
            IN_MOVED_TO,
            IN_MOVED_TO | dir_mask,
            cookie,
            Some(event.new_name),
        );
        if let Some(target) = replaced {
            let target_dir_mask = if target.is_dir { IN_ISDIR } else { 0 };
            emitted |= Self::emit_to_watches(
                &mut state,
                &mut removed,
                target.inode,
                IN_ATTRIB,
                IN_ATTRIB | target_dir_mask,
                0,
                None,
            );
        }
        emitted |= Self::emit_to_watches(
            &mut state,
            &mut removed,
            event.old_inode,
            IN_MOVE_SELF,
            IN_MOVE_SELF,
            0,
            None,
        );
        if let Some(target) = replaced
            && target.destroyed
        {
            let matches: Vec<(i32, bool)> = state
                .watches
                .iter()
                .filter_map(|(wd, watch)| {
                    (!removed.contains(wd) && watch.inode == target.inode)
                        .then_some((*wd, watch.mask & IN_DELETE_SELF != 0))
                })
                .collect();
            for (wd, delete_self) in matches {
                if delete_self {
                    // Linux strips IN_ISDIR from self-referencing delete events.
                    Self::push_event(&mut state.queue, wd, IN_DELETE_SELF, 0, None);
                }
                Self::push_event(&mut state.queue, wd, IN_IGNORED, 0, None);
                removed.push(wd);
                emitted = true;
            }
        }

        for wd in removed {
            state.watches.remove(&wd);
        }
        emitted
    }

    fn enqueue_exchange(
        &self,
        first: &RenameMove<'_>,
        second: &RenameMove<'_>,
        cookie_ab: u32,
        cookie_ba: u32,
    ) -> bool {
        let mut state = self.state.lock();
        let mut removed = Vec::new();
        let mut emitted = false;
        for (event, cookie) in [(first, cookie_ab), (second, cookie_ba)] {
            let dir_mask = if event.is_dir { IN_ISDIR } else { 0 };
            emitted |= Self::emit_to_watches(
                &mut state,
                &mut removed,
                event.old_dir_inode,
                IN_MOVED_FROM,
                IN_MOVED_FROM | dir_mask,
                cookie,
                Some(event.old_name),
            );
            emitted |= Self::emit_to_watches(
                &mut state,
                &mut removed,
                event.new_dir_inode,
                IN_MOVED_TO,
                IN_MOVED_TO | dir_mask,
                cookie,
                Some(event.new_name),
            );
            emitted |= Self::emit_to_watches(
                &mut state,
                &mut removed,
                event.old_inode,
                IN_MOVE_SELF,
                IN_MOVE_SELF,
                0,
                None,
            );
        }

        for wd in removed {
            state.watches.remove(&wd);
        }
        emitted
    }

    fn wake_readers(&self) {
        // Callers enqueue events under state lock before waking readers.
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

pub(crate) fn has_live_instances() -> bool {
    LIVE_INOTIFY_COUNT.load(Ordering::Acquire) != 0
}

fn live_instances() -> Vec<Arc<Inotify>> {
    if !has_live_instances() {
        return Vec::new();
    }
    let mut registry = INOTIFY_INSTANCES.lock();
    snapshot_live_instances(&mut registry)
}

fn location_name(loc: &Location) -> Option<String> {
    let name = loc.name();
    if name.is_empty() || name.as_ref() == "/" {
        None
    } else {
        Some(String::from(name.as_ref()))
    }
}

fn is_unlinked_location(loc: &Location) -> bool {
    matches!(
        loc.entry().position(),
        DentryPosition::Disconnected { .. } | DentryPosition::Indeterminate { .. }
    ) || (loc.parent().is_some() && loc.metadata().is_ok_and(|meta| meta.nlink == 0))
}

pub(crate) fn wake_instances(instances: Vec<Arc<Inotify>>) {
    for inotify in instances {
        inotify.wake_readers();
    }
}

pub(crate) fn enqueue_delete_target(target: &RemovedInotifyTarget) -> Vec<Arc<Inotify>> {
    let instances = live_instances();
    let mut woken = Vec::new();
    for inotify in instances {
        if inotify.enqueue_delete(target) {
            woken.push(inotify);
        }
    }
    woken
}

pub(crate) fn enqueue_rename_target(target: &RenamedInotifyTarget) -> Vec<Arc<Inotify>> {
    let instances = live_instances();
    if instances.is_empty() {
        return Vec::new();
    }
    let first = RenameMove {
        old_inode: target.old_inode,
        old_dir_inode: target.old_dir_inode,
        old_name: &target.old_name,
        new_dir_inode: target.new_dir_inode,
        new_name: &target.new_name,
        is_dir: target.old_is_dir,
    };
    let mut woken = Vec::new();
    if target.exchange {
        let Some(second_target) = target.replaced else {
            return Vec::new();
        };
        let second = RenameMove {
            old_inode: second_target.inode,
            old_dir_inode: target.new_dir_inode,
            old_name: &target.new_name,
            new_dir_inode: target.old_dir_inode,
            new_name: &target.old_name,
            is_dir: second_target.is_dir,
        };
        let cookie_ab = next_rename_cookie();
        let cookie_ba = next_rename_cookie();
        for inotify in instances {
            if inotify.enqueue_exchange(&first, &second, cookie_ab, cookie_ba) {
                woken.push(inotify);
            }
        }
    } else {
        let cookie = next_rename_cookie();
        for inotify in instances {
            if inotify.enqueue_rename(&first, cookie, target.replaced) {
                woken.push(inotify);
            }
        }
    }
    woken
}

fn notify_location(loc: &Location, exact_mask: u32, parent_mask: u32, check_unlinked: bool) {
    let instances = live_instances();
    if instances.is_empty() {
        return;
    }
    let target_inode = InodeKey::for_location(loc);
    let parent_inode = loc.parent().map(|parent| InodeKey::for_location(&parent));
    let name = location_name(loc);
    let unlinked = check_unlinked && is_unlinked_location(loc);
    let event = InodeEvent {
        target_inode,
        parent_inode,
        name: name.as_deref(),
        exact_mask,
        parent_mask,
        unlinked,
    };
    let mut woken = Vec::new();
    for inotify in instances {
        if inotify.enqueue_inode_event(&event) {
            woken.push(inotify);
        }
    }
    wake_instances(woken);
}

pub fn notify_modify_location(loc: &Location) {
    notify_location(loc, IN_MODIFY, IN_MODIFY, true);
}

pub fn notify_close_write_location(loc: &Location) {
    notify_location(loc, IN_CLOSE_WRITE, IN_CLOSE_WRITE, true);
}

pub fn notify_create_location(loc: &Location, is_dir: bool) {
    let parent_mask = IN_CREATE | if is_dir { IN_ISDIR } else { 0 };
    notify_location(loc, 0, parent_mask, false);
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
