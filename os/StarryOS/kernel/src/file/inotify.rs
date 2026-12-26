//! Linux-compatible `inotify` instance, watch indexing, and event dispatch.
//!
//! # Watch Indexing, Identity Tokens, and Event Ordering
//!
//! - **Bijective watch index**: `InotifyState` maintains both
//!   `watches: BTreeMap<i32, Watch>` and `by_inode: BTreeMap<InodeKey, i32>`
//!   under a single `RawSpinLock`. All create/update/remove transitions flow
//!   through `watch_by_inode`, `insert_watch`, and `remove_watch` so explicit
//!   `rm_watch`, `IN_ONESHOT`, and inode retirement share one removal path.
//! - **Optional backend identity tokens**: each `Watch` may hold an
//!   `InodeIdentityToken` obtained from the VFS entry without retaining mounts
//!   or open file handles. Unused or retired `Watch` values (and their tokens)
//!   are always dropped *outside* `self.state.lock_irqsave()` before waking
//!   waiters on `poll_rx`.
//! - **Zero-instance fast path**: notification entrypoints snapshot
//!   `INOTIFY_INSTANCES` first and skip `Location::position()` when no live
//!   inotify instances exist.
//! - **Event ordering**: for `IN_MODIFY` and `IN_CLOSE_WRITE`, when a single
//!   inotify fd watches both a parent directory and a child file, the named
//!   parent event is queued before the unnamed self event regardless of `wd`
//!   registration order. `unlink` parent `IN_DELETE` (from `RemovedEntry`) and
//!   terminal `IN_DELETE_SELF` / `IN_IGNORED` (from `InodeLifecycleObserver`)
//!   are dispatched independently by their real VFS lifecycle transitions.

use alloc::{
    borrow::Cow,
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    mem::size_of,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_lazyinit::LazyLock;
use axfs_ng_vfs::{
    FilesystemId, InodeId, InodeIdentityToken, InodeLifecycleObserver, Location, LocationBinding,
    NodeType, RemovedEntry,
};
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
    sync::RawSpinLock,
    task::{
        current_user_task,
        future::{block_on_user, poll_io},
    },
};

const INOTIFY_EVENT_SIZE: usize = 16;
const MAX_QUEUED_EVENTS: usize = 1024;

/// All valid `IN_*` bits accepted by Linux `inotify_add_watch`.
const ALL_INOTIFY_BITS: u32 = IN_ALL_EVENTS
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

/// Stage-1 validated `inotify_add_watch` mask (non-zero, no unknown bits).
///
/// Linux validates mask bits before resolving the file descriptor (`EBADF`),
/// and validates flag combinations (`IN_MASK_ADD | IN_MASK_CREATE`) only after
/// resolving `fd` and before touching the user pathname.
pub(crate) struct ValidatedWatchMask(u32);

impl ValidatedWatchMask {
    /// Validates that `mask` is non-zero and contains only known `IN_*` bits.
    pub(crate) fn parse_bits(mask: u32) -> StarryResult<Self> {
        if mask == 0 || (mask & !ALL_INOTIFY_BITS) != 0 {
            return Err(StarryError::InvalidInput);
        }
        Ok(Self(mask))
    }

    /// Validates mutually exclusive watch flags and decodes path/watch options.
    pub(crate) fn into_request(self) -> StarryResult<WatchRequest> {
        let mask = self.0;
        let add = mask & IN_MASK_ADD != 0;
        let create_only = mask & IN_MASK_CREATE != 0;
        if add && create_only {
            return Err(StarryError::InvalidInput);
        }
        let update_mode = if create_only {
            WatchUpdateMode::CreateOnly
        } else if add {
            WatchUpdateMode::Add
        } else {
            WatchUpdateMode::Replace
        };
        Ok(WatchRequest {
            only_dir: mask & IN_ONLYDIR != 0,
            dont_follow: mask & IN_DONT_FOLLOW != 0,
            options: WatchOptions {
                event_mask: mask & IN_ALL_EVENTS,
                oneshot: mask & IN_ONESHOT != 0,
                excl_unlink: mask & IN_EXCL_UNLINK != 0,
                update_mode,
            },
        })
    }
}

/// Decoded `inotify_add_watch` request split into path-resolution flags and
/// watch-state options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WatchRequest {
    pub(crate) only_dir: bool,
    pub(crate) dont_follow: bool,
    pub(crate) options: WatchOptions,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchUpdateMode {
    Replace,
    Add,
    CreateOnly,
}

/// Parsed watch options accepted by [`Inotify::add_watch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WatchOptions {
    event_mask: u32,
    oneshot: bool,
    excl_unlink: bool,
    update_mode: WatchUpdateMode,
}

struct Watch {
    inode: InodeKey,
    _identity: Option<InodeIdentityToken>,
    mask: u32,
    oneshot: bool,
    excl_unlink: bool,
}

/// Consistent event snapshot derived from a single `Location::position()` read.
struct LocationSnapshot {
    inode: InodeKey,
    parent: Option<(InodeKey, Arc<str>)>,
    binding: LocationBinding,
}

impl LocationSnapshot {
    fn from_location(loc: &Location) -> Self {
        let pos = loc.position();
        let parent = pos
            .parent
            .filter(|_| !pos.name.is_empty())
            .map(|parent| (InodeKey::for_location(&parent), pos.name));
        Self {
            inode: InodeKey::for_location(loc),
            parent,
            binding: pos.binding,
        }
    }
}

/// Explicit dispatch unit separating ordinary watch notifications from
/// terminal watch retirement.
enum WatchDispatch {
    Event {
        wd: i32,
        mask: u32,
        name: Option<Arc<str>>,
        retire_oneshot: bool,
    },
    Retire {
        wd: i32,
        emit_delete_self: bool,
    },
}

#[derive(Default)]
struct InotifyState {
    next_wd: i32,
    watches: BTreeMap<i32, Watch>,
    by_inode: BTreeMap<InodeKey, i32>,
    queue: VecDeque<Vec<u8>>,
}

impl InotifyState {
    fn watch_by_inode(&self, inode: InodeKey) -> Option<(i32, &Watch)> {
        let &wd = self.by_inode.get(&inode)?;
        let watch = self.watches.get(&wd)?;
        debug_assert_eq!(watch.inode, inode);
        Some((wd, watch))
    }

    fn watch_by_inode_mut(&mut self, inode: InodeKey) -> Option<(i32, &mut Watch)> {
        let &wd = self.by_inode.get(&inode)?;
        let watch = self.watches.get_mut(&wd)?;
        debug_assert_eq!(watch.inode, inode);
        Some((wd, watch))
    }

    fn insert_watch(&mut self, wd: i32, watch: Watch) {
        let inode = watch.inode;
        let prev_watch = self.watches.insert(wd, watch);
        let prev_wd = self.by_inode.insert(inode, wd);
        debug_assert!(prev_watch.is_none());
        debug_assert!(prev_wd.is_none());
    }

    fn remove_watch(&mut self, wd: i32) -> Option<Watch> {
        let watch = self.watches.remove(&wd)?;
        let removed_wd = self.by_inode.remove(&watch.inode);
        debug_assert_eq!(removed_wd, Some(wd));
        Some(watch)
    }
}

pub struct Inotify {
    non_blocking: AtomicBool,
    state: RawSpinLock<InotifyState>,
    poll_rx: PollSet,
}

struct InotifyLifecycleObserver;

impl InodeLifecycleObserver for InotifyLifecycleObserver {
    fn on_inode_retired(&self, filesystem: FilesystemId, inode: InodeId) {
        notify_inode_retired(InodeKey::new(filesystem, inode.get()));
    }
}

static INOTIFY_INSTANCES: LazyLock<RawSpinLock<Vec<Weak<Inotify>>>> =
    LazyLock::new(|| RawSpinLock::new(Vec::new()));

static LIFECYCLE_OBSERVER: LazyLock<Arc<InotifyLifecycleObserver>> = LazyLock::new(|| {
    let observer = Arc::new(InotifyLifecycleObserver);
    let weak: Weak<dyn InodeLifecycleObserver> =
        Arc::downgrade(&observer) as Weak<dyn InodeLifecycleObserver>;
    ax_fs_ng::filesystem_domain().register_inode_lifecycle_observer(weak);
    observer
});

impl Inotify {
    pub fn new() -> Arc<Self> {
        let _ = &*LIFECYCLE_OBSERVER;
        let inotify = Arc::new(Self {
            non_blocking: AtomicBool::new(false),
            state: RawSpinLock::new(InotifyState {
                next_wd: 1,
                ..InotifyState::default()
            }),
            poll_rx: PollSet::new(),
        });
        INOTIFY_INSTANCES
            .lock_irqsave()
            .push(Arc::downgrade(&inotify));
        inotify
    }

    pub(crate) fn add_watch(
        &self,
        inode: InodeKey,
        identity: Option<InodeIdentityToken>,
        options: WatchOptions,
    ) -> StarryResult<i32> {
        let mut identity = identity;
        let result = {
            let mut state = self.state.lock_irqsave();
            if let Some((wd, watch)) = state.watch_by_inode_mut(inode) {
                match options.update_mode {
                    WatchUpdateMode::CreateOnly => Err(StarryError::AlreadyExists),
                    WatchUpdateMode::Replace => {
                        watch.mask = options.event_mask;
                        watch.oneshot = options.oneshot;
                        watch.excl_unlink = options.excl_unlink;
                        Ok(wd)
                    }
                    WatchUpdateMode::Add => {
                        watch.mask |= options.event_mask;
                        watch.oneshot |= options.oneshot;
                        watch.excl_unlink |= options.excl_unlink;
                        Ok(wd)
                    }
                }
            } else {
                let wd = state.next_wd;
                match state.next_wd.checked_add(1) {
                    Some(next_wd) => {
                        state.next_wd = next_wd;
                        state.insert_watch(
                            wd,
                            Watch {
                                inode,
                                _identity: identity.take(),
                                mask: options.event_mask,
                                oneshot: options.oneshot,
                                excl_unlink: options.excl_unlink,
                            },
                        );
                        Ok(wd)
                    }
                    None => Err(StarryError::NoMemory),
                }
            }
        };
        // Release any unused identity token outside the state spinlock.
        drop(identity);
        result
    }

    pub fn rm_watch(&self, wd: i32) -> StarryResult {
        let (woke, retired) = {
            let mut state = self.state.lock_irqsave();
            if !state.watches.contains_key(&wd) {
                return Err(StarryError::InvalidInput);
            }
            Self::commit_dispatches(
                &mut state,
                [WatchDispatch::Retire {
                    wd,
                    emit_delete_self: false,
                }],
            )
        };
        // Drop retired watches (and backend identity tokens) outside the spinlock.
        drop(retired);
        if woke {
            // Inotify event is queued before waking readers.
            unsafe { self.poll_rx.wake(IoEvents::IN) };
        }
        Ok(())
    }

    fn dispatch_and_wake<const N: usize>(
        &self,
        collect: impl FnOnce(&InotifyState) -> [Option<WatchDispatch>; N],
    ) {
        let (woke, retired) = {
            let mut state = self.state.lock_irqsave();
            let dispatches = collect(&state);
            Self::commit_dispatches(&mut state, dispatches.into_iter().flatten())
        };
        // Drop retired watches (and backend identity tokens) outside the spinlock.
        drop(retired);
        if woke {
            // Inotify events are queued before waking readers.
            unsafe { self.poll_rx.wake(IoEvents::IN) };
        }
    }

    fn commit_dispatches(
        state: &mut InotifyState,
        dispatches: impl IntoIterator<Item = WatchDispatch>,
    ) -> (bool, Vec<Watch>) {
        let mut queued = false;
        let mut retired = Vec::new();
        for dispatch in dispatches {
            match dispatch {
                WatchDispatch::Event {
                    wd,
                    mask,
                    name,
                    retire_oneshot,
                } => {
                    Self::push_event(&mut state.queue, wd, mask, name.as_deref());
                    queued = true;
                    if retire_oneshot && let Some(watch) = state.remove_watch(wd) {
                        Self::push_event(&mut state.queue, wd, IN_IGNORED, None);
                        retired.push(watch);
                    }
                }
                WatchDispatch::Retire {
                    wd,
                    emit_delete_self,
                } => {
                    // Removing the watch entry guards termination so each watch
                    // emits IN_DELETE_SELF / IN_IGNORED at most once.
                    if let Some(watch) = state.remove_watch(wd) {
                        if emit_delete_self {
                            // Linux inotify_handle_inode_event() clears IN_ISDIR on IN_DELETE_SELF.
                            Self::push_event(&mut state.queue, wd, IN_DELETE_SELF, None);
                        }
                        Self::push_event(&mut state.queue, wd, IN_IGNORED, None);
                        retired.push(watch);
                        queued = true;
                    }
                }
            }
        }
        (queued, retired)
    }

    fn match_watch_event(
        state: &InotifyState,
        inode: InodeKey,
        event_mask: u32,
        name: Option<&Arc<str>>,
        disconnected: bool,
    ) -> Option<WatchDispatch> {
        if event_mask == 0 {
            return None;
        }
        let (wd, watch) = state.watch_by_inode(inode)?;
        if disconnected && watch.excl_unlink {
            return None;
        }
        if watch.mask & (event_mask & IN_ALL_EVENTS) == 0 {
            return None;
        }
        Some(WatchDispatch::Event {
            wd,
            mask: event_mask,
            name: name.cloned(),
            retire_oneshot: watch.oneshot,
        })
    }

    fn notify_snapshot(&self, snapshot: &LocationSnapshot, exact_mask: u32, parent_mask: u32) {
        let disconnected = snapshot.binding == LocationBinding::Disconnected;
        // Root / Anonymous entries have no parent watch target; Indeterminate
        // bindings must neither pretend to be linked nor fabricate a parent event.
        let allow_parent = matches!(
            snapshot.binding,
            LocationBinding::Linked | LocationBinding::Disconnected
        );
        self.dispatch_and_wake(|state| {
            // Match Linux fsnotify_parent() -> fsnotify(): when one inotify fd
            // watches both parent directory and file, deliver the named parent
            // event before the unnamed self event regardless of wd order.
            let parent_dispatch = if allow_parent {
                snapshot.parent.as_ref().and_then(|(parent_inode, name)| {
                    (*parent_inode != snapshot.inode)
                        .then(|| {
                            Self::match_watch_event(
                                state,
                                *parent_inode,
                                parent_mask,
                                Some(name),
                                disconnected,
                            )
                        })
                        .flatten()
                })
            } else {
                None
            };
            let self_dispatch =
                Self::match_watch_event(state, snapshot.inode, exact_mask, None, disconnected);
            [parent_dispatch, self_dispatch]
        });
    }

    fn notify_parent_event(&self, parent: InodeKey, mask: u32, name: &Arc<str>) {
        self.dispatch_and_wake(|state| {
            [Self::match_watch_event(
                state,
                parent,
                mask,
                Some(name),
                false,
            )]
        });
    }

    fn retire_inode_watches(&self, inode: InodeKey) {
        self.dispatch_and_wake(|state| {
            [state
                .watch_by_inode(inode)
                .map(|(wd, watch)| WatchDispatch::Retire {
                    wd,
                    emit_delete_self: watch.mask & IN_DELETE_SELF != 0,
                })]
        });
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
    fn drain_events_into(&self, dst: &mut IoDst) -> StarryResult<usize> {
        let mut written = 0;
        loop {
            let event = {
                let mut state = self.state.lock_irqsave();
                let Some(front) = state.queue.front() else {
                    break;
                };
                if dst.remaining_mut() < front.len() {
                    if written == 0 {
                        return Err(StarryError::InvalidInput);
                    }
                    break;
                }
                state.queue.pop_front()
            };
            let Some(event) = event else {
                break;
            };
            // Match Linux v6.12 inotify_read(): once an event fits the caller's
            // remaining buffer, remove it under the queue lock, copy the full
            // record outside the lock, and discard it even on copy fault;
            // -EFAULT takes precedence over any earlier copied events.
            dst.write_all(&event)?;
            written += event.len();
        }
        if written == 0 {
            Err(crate::StarryError::WouldBlock)
        } else {
            Ok(written)
        }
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
                self.drain_events_into(dst)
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
                    .lock_irqsave()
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
        events.set(IoEvents::IN, !self.state.lock_irqsave().queue.is_empty());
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

fn live_inotify_instances() -> Vec<Arc<Inotify>> {
    let mut registry = INOTIFY_INSTANCES.lock_irqsave();
    if registry.is_empty() {
        return Vec::new();
    }
    snapshot_live_instances(&mut registry)
}

fn notify_location(loc: &Location, event: u32) {
    let instances = live_inotify_instances();
    if instances.is_empty() {
        return;
    }
    let snapshot = LocationSnapshot::from_location(loc);
    for inotify in instances {
        inotify.notify_snapshot(&snapshot, event, event);
    }
}

pub fn notify_modify_location(loc: &Location) {
    notify_location(loc, IN_MODIFY);
}

pub fn notify_close_write_location(loc: &Location) {
    notify_location(loc, IN_CLOSE_WRITE);
}

/// Dispatches an `IN_CREATE` notification to watches on `loc`'s parent directory.
pub fn notify_create_location(loc: &Location, is_dir: bool) {
    let instances = live_inotify_instances();
    if instances.is_empty() {
        return;
    }
    let snapshot = LocationSnapshot::from_location(loc);
    let mask = IN_CREATE | if is_dir { IN_ISDIR } else { 0 };
    for inotify in instances {
        inotify.notify_snapshot(&snapshot, 0, mask);
    }
}

/// Dispatches a parent-directory `IN_DELETE` notification for a removed binding.
///
/// Inode watch retirement (`IN_DELETE_SELF` / `IN_IGNORED`) is driven separately
/// by the VFS inode lifecycle observer when the unlinked inode's final reference
/// is released.
pub fn notify_parent_delete(removed: &RemovedEntry) {
    if removed.name.is_empty() {
        return;
    }
    let instances = live_inotify_instances();
    if instances.is_empty() {
        return;
    }
    let parent = InodeKey::new(removed.parent_filesystem, removed.parent_inode.get());
    let mask = IN_DELETE
        | if removed.node_type == NodeType::Directory {
            IN_ISDIR
        } else {
            0
        };
    for inotify in instances {
        inotify.notify_parent_event(parent, mask, &removed.name);
    }
}

/// Retires watches targeting `inode`, emitting `IN_DELETE_SELF` (if watched)
/// followed by `IN_IGNORED` once per watch.
pub(crate) fn notify_inode_retired(inode: InodeKey) {
    let instances = live_inotify_instances();
    if instances.is_empty() {
        return;
    }
    for inotify in instances {
        inotify.retire_inode_watches(inode);
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use axfs_ng_vfs::VfsDomain;

    use super::*;

    fn decode_events(inotify: &Inotify) -> Vec<(i32, u32, Option<alloc::string::String>)> {
        let mut state = inotify.state.lock_irqsave();
        state
            .queue
            .drain(..)
            .map(|raw| {
                let wd = i32::from_ne_bytes(raw[0..4].try_into().unwrap());
                let mask = u32::from_ne_bytes(raw[4..8].try_into().unwrap());
                let len = u32::from_ne_bytes(raw[12..16].try_into().unwrap()) as usize;
                let name = if len == 0 {
                    None
                } else {
                    let bytes = &raw[16..16 + len];
                    let nul = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
                    Some(alloc::string::String::from_utf8(bytes[..nul].to_vec()).unwrap())
                };
                (wd, mask, name)
            })
            .collect()
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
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

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn watch_mask_parsing_preserves_two_stage_validation() {
        assert!(matches!(
            ValidatedWatchMask::parse_bits(0),
            Err(StarryError::InvalidInput)
        ));
        assert!(matches!(
            ValidatedWatchMask::parse_bits(0x0080_0000),
            Err(StarryError::InvalidInput)
        ));

        // Stage 1 accepts IN_MASK_ADD | IN_MASK_CREATE so fd lookup (EBADF) runs first.
        let stage1 = ValidatedWatchMask::parse_bits(IN_CREATE | IN_MASK_ADD | IN_MASK_CREATE)
            .expect("known bits pass stage 1");
        assert!(matches!(
            stage1.into_request(),
            Err(StarryError::InvalidInput)
        ));

        let req = ValidatedWatchMask::parse_bits(
            IN_MODIFY | IN_ONLYDIR | IN_DONT_FOLLOW | IN_ONESHOT | IN_EXCL_UNLINK | IN_MASK_ADD,
        )
        .unwrap()
        .into_request()
        .unwrap();
        assert!(req.only_dir);
        assert!(req.dont_follow);
        assert_eq!(req.options.event_mask, IN_MODIFY);
        assert!(req.options.oneshot);
        assert!(req.options.excl_unlink);
        assert_eq!(req.options.update_mode, WatchUpdateMode::Add);
    }

    fn assert_index_bijection(inotify: &Inotify) {
        let state = inotify.state.lock_irqsave();
        assert_eq!(state.watches.len(), state.by_inode.len());
        for (&wd, watch) in &state.watches {
            assert_eq!(state.by_inode.get(&watch.inode), Some(&wd));
        }
        for (&inode, &wd) in &state.by_inode {
            assert_eq!(state.watches.get(&wd).map(|w| w.inode), Some(inode));
        }
    }

    fn parse_opts(mask: u32) -> WatchOptions {
        ValidatedWatchMask::parse_bits(mask)
            .unwrap()
            .into_request()
            .unwrap()
            .options
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn watch_dual_index_stays_bijective_across_lifecycle_operations() {
        let domain = VfsDomain::new();
        let fs_id = FilesystemId::allocate(&domain);
        let inode_a = InodeKey::new(fs_id, 100);
        let inode_b = InodeKey::new(fs_id, 101);
        let inode_b_recreated = InodeKey::new(fs_id, 102);

        let inotify = Inotify::new();
        assert_index_bijection(&inotify);

        let wd_a = inotify
            .add_watch(inode_a, None, parse_opts(IN_MODIFY))
            .unwrap();
        assert_index_bijection(&inotify);
        assert!(matches!(
            inotify.add_watch(inode_a, None, parse_opts(IN_CLOSE_WRITE | IN_MASK_CREATE)),
            Err(StarryError::AlreadyExists)
        ));
        assert_index_bijection(&inotify);
        assert_eq!(
            inotify
                .add_watch(inode_a, None, parse_opts(IN_CLOSE_WRITE | IN_MASK_ADD))
                .unwrap(),
            wd_a
        );
        assert_index_bijection(&inotify);
        assert_eq!(
            inotify
                .add_watch(inode_a, None, parse_opts(IN_MODIFY))
                .unwrap(),
            wd_a
        );
        assert_index_bijection(&inotify);

        // ONESHOT removes both watch table and inode reverse index.
        let wd_b_once = inotify
            .add_watch(inode_b, None, parse_opts(IN_MODIFY | IN_ONESHOT))
            .unwrap();
        assert_ne!(wd_b_once, wd_a);
        assert_index_bijection(&inotify);
        let snap_b = LocationSnapshot {
            inode: inode_b,
            parent: None,
            binding: LocationBinding::Linked,
        };
        inotify.notify_snapshot(&snap_b, IN_MODIFY, IN_MODIFY);
        assert_eq!(
            decode_events(&inotify),
            vec![(wd_b_once, IN_MODIFY, None), (wd_b_once, IN_IGNORED, None)]
        );
        assert_index_bijection(&inotify);

        // Re-adding inode_b after ONESHOT allocates a fresh wd and keeps bijection.
        let wd_b_retire = inotify
            .add_watch(inode_b, None, parse_opts(IN_DELETE_SELF))
            .unwrap();
        assert_ne!(wd_b_retire, wd_b_once);
        assert_index_bijection(&inotify);

        // Explicit rm_watch removes inode_a from both maps.
        inotify.rm_watch(wd_a).unwrap();
        assert_eq!(decode_events(&inotify), vec![(wd_a, IN_IGNORED, None)]);
        assert_index_bijection(&inotify);

        // Retirement removes inode_b from both maps; same-name recreate uses a new inode/wd.
        inotify.retire_inode_watches(inode_b);
        assert_eq!(
            decode_events(&inotify),
            vec![
                (wd_b_retire, IN_DELETE_SELF, None),
                (wd_b_retire, IN_IGNORED, None),
            ]
        );
        assert_index_bijection(&inotify);

        let wd_b_new = inotify
            .add_watch(inode_b_recreated, None, parse_opts(IN_MODIFY))
            .unwrap();
        assert_ne!(wd_b_new, wd_b_retire);
        assert_index_bijection(&inotify);
        inotify.retire_inode_watches(inode_b);
        assert!(decode_events(&inotify).is_empty());
        assert_index_bijection(&inotify);
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn parent_event_precedes_self_event_for_modify_and_close_write_regardless_of_wd_order() {
        let domain = VfsDomain::new();
        let fs_id = FilesystemId::allocate(&domain);
        let parent = InodeKey::new(fs_id, 200);
        let child = InodeKey::new(fs_id, 201);

        for parent_first in [true, false] {
            let inotify = Inotify::new();
            let opts = parse_opts(IN_MODIFY | IN_CLOSE_WRITE);
            let (wd_parent, wd_child) = if parent_first {
                let wd_parent = inotify.add_watch(parent, None, opts).unwrap();
                let wd_child = inotify.add_watch(child, None, opts).unwrap();
                assert!(wd_parent < wd_child);
                (wd_parent, wd_child)
            } else {
                let wd_child = inotify.add_watch(child, None, opts).unwrap();
                let wd_parent = inotify.add_watch(parent, None, opts).unwrap();
                assert!(wd_child < wd_parent);
                (wd_parent, wd_child)
            };

            let linked = LocationSnapshot {
                inode: child,
                parent: Some((parent, Arc::from("target.txt"))),
                binding: LocationBinding::Linked,
            };
            inotify.notify_snapshot(&linked, IN_MODIFY, IN_MODIFY);
            inotify.notify_snapshot(&linked, IN_CLOSE_WRITE, IN_CLOSE_WRITE);

            assert_eq!(
                decode_events(&inotify),
                vec![
                    (
                        wd_parent,
                        IN_MODIFY,
                        Some(alloc::string::String::from("target.txt"))
                    ),
                    (wd_child, IN_MODIFY, None),
                    (
                        wd_parent,
                        IN_CLOSE_WRITE,
                        Some(alloc::string::String::from("target.txt"))
                    ),
                    (wd_child, IN_CLOSE_WRITE, None),
                ]
            );

            // Root and Anonymous bindings never emit parent events while keeping self events.
            for unbound in [LocationBinding::Root, LocationBinding::Anonymous] {
                let snap = LocationSnapshot {
                    inode: child,
                    parent: Some((parent, Arc::from("ignored.txt"))),
                    binding: unbound,
                };
                inotify.notify_snapshot(&snap, IN_MODIFY, IN_MODIFY);
                assert_eq!(decode_events(&inotify), vec![(wd_child, IN_MODIFY, None)]);
            }
        }
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn indeterminate_binding_does_not_fabricate_parent_event_while_preserving_self_event() {
        let domain = VfsDomain::new();
        let fs_id = FilesystemId::allocate(&domain);
        let parent = InodeKey::new(fs_id, 10);
        let child = InodeKey::new(fs_id, 11);

        let inotify = Inotify::new();
        let parent_opts = parse_opts(IN_MODIFY);
        let child_opts = parse_opts(IN_MODIFY);
        let wd_parent = inotify.add_watch(parent, None, parent_opts).unwrap();
        let wd_child = inotify.add_watch(child, None, child_opts).unwrap();

        let snapshot = LocationSnapshot {
            inode: child,
            parent: Some((parent, Arc::from("uncertain.txt"))),
            binding: LocationBinding::Indeterminate,
        };
        inotify.notify_snapshot(&snapshot, IN_MODIFY, IN_MODIFY);

        let events = decode_events(&inotify);
        assert_eq!(events, vec![(wd_child, IN_MODIFY, None)]);
        assert_ne!(wd_parent, wd_child);
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn excl_unlink_suppresses_disconnected_self_and_parent_events() {
        let domain = VfsDomain::new();
        let fs_id = FilesystemId::allocate(&domain);
        let parent = InodeKey::new(fs_id, 20);
        let child = InodeKey::new(fs_id, 21);

        let inotify_excl = Inotify::new();
        let inotify_incl = Inotify::new();
        let excl_opts = ValidatedWatchMask::parse_bits(
            IN_MODIFY | IN_CLOSE_WRITE | IN_DELETE_SELF | IN_EXCL_UNLINK,
        )
        .unwrap()
        .into_request()
        .unwrap()
        .options;
        let incl_opts = ValidatedWatchMask::parse_bits(IN_MODIFY | IN_CLOSE_WRITE)
            .unwrap()
            .into_request()
            .unwrap()
            .options;

        let wd_parent_excl = inotify_excl.add_watch(parent, None, excl_opts).unwrap();
        let wd_child_excl = inotify_excl.add_watch(child, None, excl_opts).unwrap();
        let wd_child_incl = inotify_incl.add_watch(child, None, incl_opts).unwrap();

        let snapshot = LocationSnapshot {
            inode: child,
            parent: Some((parent, Arc::from("unlinked.txt"))),
            binding: LocationBinding::Disconnected,
        };
        inotify_excl.notify_snapshot(&snapshot, IN_MODIFY, IN_MODIFY);
        inotify_excl.notify_snapshot(&snapshot, IN_CLOSE_WRITE, IN_CLOSE_WRITE);
        assert!(decode_events(&inotify_excl).is_empty());
        assert_ne!(wd_parent_excl, wd_child_excl);

        inotify_incl.notify_snapshot(&snapshot, IN_MODIFY, IN_MODIFY);
        inotify_incl.notify_snapshot(&snapshot, IN_CLOSE_WRITE, IN_CLOSE_WRITE);
        assert_eq!(
            decode_events(&inotify_incl),
            vec![
                (wd_child_incl, IN_MODIFY, None),
                (wd_child_incl, IN_CLOSE_WRITE, None),
            ]
        );

        // Terminal retirement still fires IN_DELETE_SELF -> IN_IGNORED even with IN_EXCL_UNLINK.
        inotify_excl.retire_inode_watches(child);
        assert_eq!(
            decode_events(&inotify_excl),
            vec![
                (wd_child_excl, IN_DELETE_SELF, None),
                (wd_child_excl, IN_IGNORED, None),
            ]
        );
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn inode_retirement_emits_delete_self_and_ignored_at_most_once() {
        let domain = VfsDomain::new();
        let fs_id = FilesystemId::allocate(&domain);
        let target = InodeKey::new(fs_id, 42);

        let inotify = Inotify::new();
        let opts = ValidatedWatchMask::parse_bits(IN_DELETE_SELF)
            .unwrap()
            .into_request()
            .unwrap()
            .options;
        let wd = inotify.add_watch(target, None, opts).unwrap();

        inotify.retire_inode_watches(target);
        inotify.retire_inode_watches(target);

        let events = decode_events(&inotify);
        assert_eq!(
            events,
            vec![(wd, IN_DELETE_SELF, None), (wd, IN_IGNORED, None)]
        );
        assert!(matches!(
            inotify.rm_watch(wd),
            Err(StarryError::InvalidInput)
        ));
    }

    struct FaultingBuf {
        out: Vec<u8>,
        capacity: usize,
        fault_after_writes: Option<usize>,
        writes: usize,
    }

    impl FaultingBuf {
        fn new(capacity: usize, fault_after_writes: Option<usize>) -> Self {
            Self {
                out: Vec::new(),
                capacity,
                fault_after_writes,
                writes: 0,
            }
        }
    }

    impl ax_io::IoBufMut for FaultingBuf {
        fn remaining_mut(&self) -> usize {
            self.capacity.saturating_sub(self.out.len())
        }
    }

    impl ax_io::Write for FaultingBuf {
        fn write(&mut self, buf: &[u8]) -> ax_io::Result<usize> {
            if self
                .fault_after_writes
                .is_some_and(|limit| self.writes >= limit)
            {
                return Err(ax_io::Error::BadAddress);
            }
            self.writes += 1;
            let len = buf.len().min(self.capacity.saturating_sub(self.out.len()));
            self.out.extend_from_slice(&buf[..len]);
            Ok(len)
        }

        fn flush(&mut self) -> ax_io::Result {
            Ok(())
        }
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn read_insufficient_buffer_preserves_event_and_copy_fault_consumes_it() {
        let domain = VfsDomain::new();
        let fs_id = FilesystemId::allocate(&domain);
        let parent = InodeKey::new(fs_id, 50);
        let child = InodeKey::new(fs_id, 51);

        let inotify = Inotify::new();
        let opts = ValidatedWatchMask::parse_bits(IN_MODIFY | IN_CLOSE_WRITE)
            .unwrap()
            .into_request()
            .unwrap()
            .options;
        let wd = inotify.add_watch(parent, None, opts).unwrap();

        let snapshot = LocationSnapshot {
            inode: child,
            parent: Some((parent, Arc::from("event.txt"))),
            binding: LocationBinding::Linked,
        };
        inotify.notify_snapshot(&snapshot, 0, IN_MODIFY);
        inotify.notify_snapshot(&snapshot, 0, IN_CLOSE_WRITE);
        inotify.notify_snapshot(&snapshot, 0, IN_MODIFY);

        // Event size is 16 + aligned(len("event.txt") + 1) = 32 bytes.
        // Buffer smaller than one full record returns EINVAL without popping it.
        let mut too_small = FaultingBuf::new(INOTIFY_EVENT_SIZE, None);
        assert!(matches!(
            inotify.drain_events_into(&mut too_small),
            Err(StarryError::InvalidInput)
        ));
        assert_eq!(inotify.state.lock_irqsave().queue.len(), 3);

        // Buffer that faults on the second event consumes that second event and
        // returns EFAULT instead of partial success, while leaving the third queued.
        let mut fault_on_second = FaultingBuf::new(128, Some(1));
        let err = inotify
            .drain_events_into(&mut fault_on_second)
            .expect_err("copy fault on second event must fail");
        assert_eq!(err.linux_errno(), crate::Errno::EFAULT);
        let remaining = decode_events(&inotify);
        assert_eq!(
            remaining,
            vec![(
                wd,
                IN_MODIFY,
                Some(alloc::string::String::from("event.txt"))
            )]
        );
    }
}
