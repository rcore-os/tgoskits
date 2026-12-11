use alloc::{
    borrow::Cow,
    collections::{BTreeMap, VecDeque},
    format,
    string::{String, ToString},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    mem::size_of,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};

use ax_lazyinit::LazyLock;
use axfs_ng_vfs::Location;
use axpoll::{IoEvents, Pollable};
use axpoll_set::PollSet;
use linux_raw_sys::{
    general::{
        IN_ALL_EVENTS, IN_ATTRIB, IN_CLOSE_WRITE, IN_CREATE, IN_DELETE, IN_DELETE_SELF, IN_IGNORED,
        IN_ISDIR, IN_MASK_ADD, IN_MASK_CREATE, IN_MODIFY, IN_MOVE_SELF, IN_MOVED_FROM, IN_MOVED_TO,
        IN_ONESHOT,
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
static NEXT_RENAME_COOKIE: AtomicU32 = AtomicU32::new(1);

fn next_rename_cookie() -> u32 {
    loop {
        let current = NEXT_RENAME_COOKIE.load(Ordering::Relaxed);
        let next = if current == u32::MAX { 1 } else { current + 1 };
        if NEXT_RENAME_COOKIE
            .compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            return current;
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

    pub fn add_watch(&self, inode: InodeKey, path: String, mask: u32) -> StarryResult<i32> {
        if mask == 0 || (mask & IN_MASK_ADD != 0 && mask & IN_MASK_CREATE != 0) {
            return Err(StarryError::InvalidInput);
        }

        let stored_mask = mask & (IN_ALL_EVENTS | IN_ONESHOT);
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
            watch.path = path;
            return Ok(*wd);
        }

        let wd = state.next_wd;
        state.next_wd = state.next_wd.checked_add(1).ok_or(StarryError::NoMemory)?;
        state.watches.insert(
            wd,
            Watch {
                inode,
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
        Self::push_event(&mut state.queue, wd, IN_IGNORED, 0, None);
        drop(state);
        // Inotify event is queued before waking readers.
        unsafe { self.poll_rx.wake(IoEvents::IN) };
        Ok(())
    }

    fn notify_path(
        &self,
        target_inode: Option<InodeKey>,
        parent_inode: Option<InodeKey>,
        name: Option<&str>,
        path: &str,
        exact_mask: u32,
        parent_mask: u32,
    ) {
        let mut state = self.state.lock();
        let parent = parent_and_name(path);
        let events = state
            .watches
            .iter()
            .filter_map(|(wd, watch)| {
                let oneshot = watch.mask & IN_ONESHOT != 0;
                let target_match = exact_mask != 0
                    && watch.mask & (exact_mask & IN_ALL_EVENTS) != 0
                    && (target_inode.is_some_and(|ino| watch.inode == ino)
                        || (target_inode.is_none() && watch.path == path));
                if target_match {
                    return Some((*wd, exact_mask, None, oneshot));
                }
                if parent_mask == 0 || watch.mask & (parent_mask & IN_ALL_EVENTS) == 0 {
                    return None;
                }
                let event_name = match (parent_inode, name) {
                    (Some(pino), Some(n)) if !n.is_empty() => (watch.inode == pino).then_some(n),
                    _ if target_inode.is_none() => {
                        parent.and_then(|(parent, n)| (watch.path == parent).then_some(n))
                    }
                    _ => None,
                }?;
                Some((*wd, parent_mask, Some(String::from(event_name)), oneshot))
            })
            .collect::<Vec<_>>();

        if events.is_empty() {
            return;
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
        drop(state);
        // Inotify events are queued before waking readers.
        unsafe { self.poll_rx.wake(IoEvents::IN) };
    }

    fn notify_delete(
        &self,
        target_inode: Option<InodeKey>,
        parent_inode: Option<InodeKey>,
        name: Option<&str>,
        path: &str,
        is_dir: bool,
        target_destroyed: bool,
    ) {
        let dir_mask = if is_dir { IN_ISDIR } else { 0 };
        let mut state = self.state.lock();
        let parent = parent_and_name(path);
        let mut target_events = Vec::new();
        let mut parent_events = Vec::new();
        let mut removed = Vec::new();

        for (wd, watch) in &state.watches {
            let target_match = target_inode.is_some_and(|ino| watch.inode == ino)
                || (target_inode.is_none() && watch.path == path);
            if target_match {
                if !is_dir && watch.mask & IN_ATTRIB != 0 {
                    target_events.push((*wd, IN_ATTRIB, None));
                    if watch.mask & IN_ONESHOT != 0 {
                        target_events.push((*wd, IN_IGNORED, None));
                        removed.push(*wd);
                        continue;
                    }
                }
                if target_destroyed {
                    if watch.mask & IN_DELETE_SELF != 0 {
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
            let entry_name = match (parent_inode, name) {
                (Some(pino), Some(n)) if !n.is_empty() => (watch.inode == pino).then_some(n),
                _ if target_inode.is_none() => {
                    parent.and_then(|(parent, n)| (watch.path == parent).then_some(n))
                }
                _ => None,
            };
            if let Some(entry_name) = entry_name {
                parent_events.push((*wd, IN_DELETE | dir_mask, Some(String::from(entry_name))));
                if watch.mask & IN_ONESHOT != 0 {
                    parent_events.push((*wd, IN_IGNORED, None));
                    removed.push(*wd);
                }
            }
        }

        if target_events.is_empty() && parent_events.is_empty() {
            return;
        }
        for (wd, mask, name) in target_events.into_iter().chain(parent_events) {
            Self::push_event(&mut state.queue, wd, mask, 0, name.as_deref());
        }
        for wd in removed {
            state.watches.remove(&wd);
        }
        drop(state);
        // Delete events are queued before waking readers.
        unsafe { self.poll_rx.wake(IoEvents::IN) };
    }

    fn emit_move_events(
        state: &mut InotifyState,
        old_path: &str,
        new_path: &str,
        is_dir: bool,
        cookie: u32,
        removed: &mut Vec<i32>,
    ) -> bool {
        let dir_mask = if is_dir { IN_ISDIR } else { 0 };
        let old_parent = parent_and_name(old_path);
        let new_parent = parent_and_name(new_path);
        let mut emitted = false;

        if let Some((parent, name)) = old_parent {
            let matches: Vec<(i32, bool)> = state
                .watches
                .iter()
                .filter_map(|(wd, watch)| {
                    if !removed.contains(wd)
                        && watch.path == parent
                        && watch.mask & IN_MOVED_FROM != 0
                    {
                        Some((*wd, watch.mask & IN_ONESHOT != 0))
                    } else {
                        None
                    }
                })
                .collect();
            for (wd, oneshot) in matches {
                Self::push_event(
                    &mut state.queue,
                    wd,
                    IN_MOVED_FROM | dir_mask,
                    cookie,
                    Some(name),
                );
                emitted = true;
                if oneshot {
                    Self::push_event(&mut state.queue, wd, IN_IGNORED, 0, None);
                    removed.push(wd);
                }
            }
        }

        if let Some((parent, name)) = new_parent {
            let matches: Vec<(i32, bool)> = state
                .watches
                .iter()
                .filter_map(|(wd, watch)| {
                    if !removed.contains(wd)
                        && watch.path == parent
                        && watch.mask & IN_MOVED_TO != 0
                    {
                        Some((*wd, watch.mask & IN_ONESHOT != 0))
                    } else {
                        None
                    }
                })
                .collect();
            for (wd, oneshot) in matches {
                Self::push_event(
                    &mut state.queue,
                    wd,
                    IN_MOVED_TO | dir_mask,
                    cookie,
                    Some(name),
                );
                emitted = true;
                if oneshot {
                    Self::push_event(&mut state.queue, wd, IN_IGNORED, 0, None);
                    removed.push(wd);
                }
            }
        }

        let self_matches: Vec<(i32, bool)> = state
            .watches
            .iter()
            .filter_map(|(wd, watch)| {
                if !removed.contains(wd) && watch.path == old_path && watch.mask & IN_MOVE_SELF != 0
                {
                    Some((*wd, watch.mask & IN_ONESHOT != 0))
                } else {
                    None
                }
            })
            .collect();
        for (wd, oneshot) in self_matches {
            Self::push_event(&mut state.queue, wd, IN_MOVE_SELF, 0, None);
            emitted = true;
            if oneshot {
                Self::push_event(&mut state.queue, wd, IN_IGNORED, 0, None);
                removed.push(wd);
            }
        }

        emitted
    }

    fn notify_rename(
        &self,
        old_path: &str,
        new_path: &str,
        is_dir: bool,
        replaced: Option<(Option<InodeKey>, bool)>,
        cookie: u32,
    ) {
        let mut state = self.state.lock();
        let mut removed = Vec::new();
        let mut emitted =
            Self::emit_move_events(&mut state, old_path, new_path, is_dir, cookie, &mut removed);

        if let Some((replaced_target_inode, replaced_destroyed)) = replaced {
            let overwritten: Vec<(i32, u32, bool)> = state
                .watches
                .iter()
                .filter_map(|(wd, watch)| {
                    if removed.contains(wd) || watch.path == old_path {
                        return None;
                    }
                    let target_match = replaced_target_inode
                        .is_some_and(|replaced_inode| watch.inode == replaced_inode)
                        || watch.path == new_path;
                    target_match.then_some((*wd, watch.mask, watch.mask & IN_ONESHOT != 0))
                })
                .collect();
            for (wd, mask, oneshot) in overwritten {
                if !replaced_destroyed {
                    if mask & IN_ATTRIB != 0 {
                        emitted = true;
                        Self::push_event(&mut state.queue, wd, IN_ATTRIB, 0, None);
                        if oneshot {
                            Self::push_event(&mut state.queue, wd, IN_IGNORED, 0, None);
                            removed.push(wd);
                        }
                    }
                    continue;
                }
                emitted = true;
                if mask & IN_DELETE_SELF != 0 {
                    Self::push_event(&mut state.queue, wd, IN_DELETE_SELF, 0, None);
                }
                Self::push_event(&mut state.queue, wd, IN_IGNORED, 0, None);
                removed.push(wd);
            }
        }

        for wd in removed {
            state.watches.remove(&wd);
        }
        for watch in state.watches.values_mut() {
            rewrite_watch_path(&mut watch.path, old_path, new_path);
        }
        drop(state);

        if emitted {
            // Rename events are queued before waking readers.
            unsafe { self.poll_rx.wake(IoEvents::IN) };
        }
    }

    fn notify_exchange(
        &self,
        path_a: &str,
        is_dir_a: bool,
        path_b: &str,
        is_dir_b: bool,
        cookie_ab: u32,
        cookie_ba: u32,
    ) {
        let mut state = self.state.lock();
        let mut removed = Vec::new();
        let emitted_a = Self::emit_move_events(
            &mut state,
            path_a,
            path_b,
            is_dir_a,
            cookie_ab,
            &mut removed,
        );
        let emitted_b = Self::emit_move_events(
            &mut state,
            path_b,
            path_a,
            is_dir_b,
            cookie_ba,
            &mut removed,
        );

        for wd in removed {
            state.watches.remove(&wd);
        }
        for watch in state.watches.values_mut() {
            exchange_watch_path(&mut watch.path, path_a, path_b);
        }
        drop(state);

        if emitted_a || emitted_b {
            // Exchange events are queued before waking readers.
            unsafe { self.poll_rx.wake(IoEvents::IN) };
        }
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

pub(crate) fn location_info(
    loc: &Location,
) -> (InodeKey, Option<InodeKey>, Option<String>, String) {
    let inode = InodeKey::for_location(loc);
    let parent_inode = loc.parent().map(|parent| InodeKey::for_location(&parent));
    let name = {
        let name = loc.name();
        if name.is_empty() || name.as_ref() == "/" {
            None
        } else {
            Some(String::from(name.as_ref()))
        }
    };
    let path = loc
        .absolute_path()
        .map(|path| path.to_string())
        .unwrap_or_default();
    (inode, parent_inode, name, path)
}

fn live_instances() -> Vec<Arc<Inotify>> {
    let mut registry = INOTIFY_INSTANCES.lock();
    snapshot_live_instances(&mut registry)
}

fn notify_instances(notify: impl Fn(&Inotify)) {
    for inotify in live_instances() {
        notify(&inotify);
    }
}

fn notify_path_instances(path: &str, notify: impl Fn(&Inotify, &str)) {
    if path == "<error>" {
        return;
    }
    notify_instances(|inotify| notify(inotify, path));
}

pub fn notify_modify_location(loc: &Location) {
    let instances = live_instances();
    if instances.is_empty() {
        return;
    }
    let (inode, parent_inode, name, path) = location_info(loc);
    for inotify in instances {
        inotify.notify_path(
            Some(inode),
            parent_inode,
            name.as_deref(),
            &path,
            IN_MODIFY,
            IN_MODIFY,
        );
    }
}

pub fn notify_close_write_location(loc: &Location) {
    let instances = live_instances();
    if instances.is_empty() {
        return;
    }
    let (inode, parent_inode, name, path) = location_info(loc);
    for inotify in instances {
        inotify.notify_path(
            Some(inode),
            parent_inode,
            name.as_deref(),
            &path,
            IN_CLOSE_WRITE,
            IN_CLOSE_WRITE,
        );
    }
}

pub fn notify_create_location(loc: &Location, is_dir: bool) {
    let instances = live_instances();
    if instances.is_empty() {
        return;
    }
    let (inode, parent_inode, name, path) = location_info(loc);
    let parent_mask = IN_CREATE | if is_dir { IN_ISDIR } else { 0 };
    for inotify in instances {
        inotify.notify_path(
            Some(inode),
            parent_inode,
            name.as_deref(),
            &path,
            0,
            parent_mask,
        );
    }
}

pub fn notify_delete_location(
    target_inode: InodeKey,
    parent_inode: Option<InodeKey>,
    name: Option<&str>,
    path: &str,
    is_dir: bool,
    target_destroyed: bool,
) {
    notify_instances(|inotify| {
        inotify.notify_delete(
            Some(target_inode),
            parent_inode,
            name,
            path,
            is_dir,
            target_destroyed,
        );
    });
}

pub fn notify_create_path(path: &str, is_dir: bool) {
    let mask = IN_CREATE | if is_dir { IN_ISDIR } else { 0 };
    notify_path_instances(path, |inotify, path| {
        inotify.notify_path(None, None, None, path, 0, mask);
    });
}

fn rewrite_watch_path(watch_path: &mut String, old_path: &str, new_path: &str) -> bool {
    if watch_path == old_path {
        watch_path.clear();
        watch_path.push_str(new_path);
        return true;
    }
    if let Some(rest) = watch_path.strip_prefix(old_path)
        && rest.starts_with('/')
    {
        *watch_path = format!("{new_path}{rest}");
        return true;
    }
    false
}

fn exchange_watch_path(watch_path: &mut String, path_a: &str, path_b: &str) -> bool {
    if watch_path == path_a {
        watch_path.clear();
        watch_path.push_str(path_b);
        return true;
    }
    if let Some(rest) = watch_path.strip_prefix(path_a)
        && rest.starts_with('/')
    {
        *watch_path = format!("{path_b}{rest}");
        return true;
    }
    if watch_path == path_b {
        watch_path.clear();
        watch_path.push_str(path_a);
        return true;
    }
    if let Some(rest) = watch_path.strip_prefix(path_b)
        && rest.starts_with('/')
    {
        *watch_path = format!("{path_a}{rest}");
        return true;
    }
    false
}

pub fn notify_rename_path(
    old_path: &str,
    new_path: &str,
    is_dir: bool,
    replaced_target: bool,
    replaced_target_inode: Option<InodeKey>,
    replaced_destroyed: bool,
) {
    if old_path == "<error>" || new_path == "<error>" || old_path == new_path {
        return;
    }
    let cookie = next_rename_cookie();
    let instances = {
        let mut registry = INOTIFY_INSTANCES.lock();
        snapshot_live_instances(&mut registry)
    };
    let replaced = replaced_target.then_some((replaced_target_inode, replaced_destroyed));
    for inotify in instances {
        inotify.notify_rename(old_path, new_path, is_dir, replaced, cookie);
    }
}

pub fn notify_exchange_path(path_a: &str, is_dir_a: bool, path_b: &str, is_dir_b: bool) {
    if path_a == "<error>" || path_b == "<error>" || path_a == path_b {
        return;
    }
    let cookie_ab = next_rename_cookie();
    let cookie_ba = next_rename_cookie();
    let instances = {
        let mut registry = INOTIFY_INSTANCES.lock();
        snapshot_live_instances(&mut registry)
    };
    for inotify in instances {
        inotify.notify_exchange(path_a, is_dir_a, path_b, is_dir_b, cookie_ab, cookie_ba);
    }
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
