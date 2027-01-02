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
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use ax_lazyinit::LazyLock;
use axfs_ng_vfs::{
    FilesystemId, InodeId, InodeIdentityToken, InodeLifecycleObserver, Location, LocationBinding,
    NodeType, RemovedEntry, RenamedEntry, WeakObserverRegistry,
};
use axpoll::{IoEvents, Query, Readiness, Source};
use linux_raw_sys::{
    general::{
        IN_ACCESS, IN_ALL_EVENTS, IN_ATTRIB, IN_CLOSE_WRITE, IN_CREATE, IN_DELETE, IN_DELETE_SELF,
        IN_DONT_FOLLOW, IN_EXCL_UNLINK, IN_IGNORED, IN_ISDIR, IN_MASK_ADD, IN_MASK_CREATE,
        IN_MODIFY, IN_MOVE_SELF, IN_MOVED_FROM, IN_MOVED_TO, IN_ONESHOT, IN_ONLYDIR, IN_Q_OVERFLOW,
        IN_UNMOUNT,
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

/// Distinguishes Linux `fsnotify_file()` (path-based file I/O events that
/// apply `IN_EXCL_UNLINK` filtering on unlinked dentries) from
/// `fsnotify_dentry()` / `fsnotify_change()` (dentry metadata and truncate
/// events whose `fsnotify_data_path()` is `NULL`, so `IN_EXCL_UNLINK` does not
/// filter them).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SnapshotEventSource {
    FileIo,
    DentryChange,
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
        cookie: u32,
        name: Option<Arc<str>>,
        retire_oneshot: bool,
    },
    Retire {
        wd: i32,
        emit_delete_self: bool,
    },
}

struct CommitOutcome<const N: usize> {
    woke: bool,
    retired: [Option<Watch>; N],
    evicted: [[Option<QueuedEvent>; 2]; N],
}

/// Lightweight queued event sharing the filename `Arc<str>` until `read()`
/// encodes the Linux wire record outside the IRQ-save spinlock.
struct QueuedEvent {
    wd: i32,
    mask: u32,
    cookie: u32,
    name: Option<Arc<str>>,
}

fn normalized_event_name(name: Option<&str>) -> Option<&str> {
    name.filter(|s| !s.is_empty())
}

impl QueuedEvent {
    fn can_merge_with(&self, wd: i32, mask: u32, name: Option<&str>) -> bool {
        // Match Linux event_compare() / inotify_merge(): only compare the
        // unread tail by wd, full mask, and filename content, excluding
        // IN_IGNORED and ignoring cookie.
        self.mask & IN_IGNORED == 0
            && self.wd == wd
            && self.mask == mask
            && normalized_event_name(self.name.as_deref()) == normalized_event_name(name)
    }

    fn name_len(&self) -> usize {
        event_name_len(self.name.as_deref())
    }

    fn record_len(&self) -> usize {
        INOTIFY_EVENT_SIZE + self.name_len()
    }

    fn write_encoded(&self, out: &mut [u8]) {
        let name_len = self.name_len();
        let total_len = INOTIFY_EVENT_SIZE + name_len;
        debug_assert_eq!(out.len(), total_len);
        out[0..4].copy_from_slice(&self.wd.to_ne_bytes());
        out[4..8].copy_from_slice(&self.mask.to_ne_bytes());
        out[8..12].copy_from_slice(&self.cookie.to_ne_bytes());
        out[12..16].copy_from_slice(&(name_len as u32).to_ne_bytes());
        if let Some(name) = self.name.as_deref().filter(|s| !s.is_empty()) {
            let bytes = name.as_bytes();
            out[INOTIFY_EVENT_SIZE..INOTIFY_EVENT_SIZE + bytes.len()].copy_from_slice(bytes);
            out[INOTIFY_EVENT_SIZE + bytes.len()..total_len].fill(0);
        }
    }
}

#[derive(Default)]
struct InotifyState {
    next_wd: i32,
    watches: BTreeMap<i32, Watch>,
    by_inode: BTreeMap<InodeKey, i32>,
    queue: VecDeque<QueuedEvent>,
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
    epoll_links: crate::file::EpollLinks,
    non_blocking: AtomicBool,
    state: RawSpinLock<InotifyState>,
    poll_rx: Source,
}

struct InotifyLifecycleObserver;

impl InodeLifecycleObserver for InotifyLifecycleObserver {
    fn on_inode_retired(&self, filesystem: FilesystemId, inode: InodeId) {
        notify_inode_retired(InodeKey::new(filesystem, inode.get()));
    }
}

static INOTIFY_INSTANCES: LazyLock<WeakObserverRegistry<Inotify>> =
    LazyLock::new(WeakObserverRegistry::new);

static NEXT_RENAME_COOKIE: AtomicU32 = AtomicU32::new(1);

fn next_rename_cookie() -> u32 {
    loop {
        let cookie = NEXT_RENAME_COOKIE.fetch_add(1, Ordering::Relaxed);
        if cookie != 0 {
            return cookie;
        }
    }
}

static LIFECYCLE_OBSERVER: LazyLock<Arc<InotifyLifecycleObserver>> = LazyLock::new(|| {
    let observer = Arc::new(InotifyLifecycleObserver);
    let weak: Weak<dyn InodeLifecycleObserver> =
        Arc::downgrade(&observer) as Weak<dyn InodeLifecycleObserver>;
    ax_fs_ng::filesystem_domain().register_inode_lifecycle_observer(weak);
    observer
});

impl Inotify {
    pub fn new() -> StarryResult<Arc<Self>> {
        let _ = &*LIFECYCLE_OBSERVER;
        let inotify = Arc::new(Self {
            epoll_links: crate::file::EpollLinks::new(),
            non_blocking: AtomicBool::new(false),
            state: RawSpinLock::new(InotifyState {
                next_wd: 1,
                ..InotifyState::default()
            }),
            poll_rx: Source::new(),
        });
        INOTIFY_INSTANCES
            .try_register(Arc::downgrade(&inotify))
            .map_err(|_| StarryError::NoMemory)?;
        Ok(inotify)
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
        let removed = self.dispatch_and_wake(|state| {
            [state
                .watches
                .contains_key(&wd)
                .then_some(WatchDispatch::Retire {
                    wd,
                    emit_delete_self: false,
                })]
        });
        if removed {
            Ok(())
        } else {
            Err(StarryError::InvalidInput)
        }
    }

    fn ensure_queue_capacity(&self, min_capacity: usize) {
        let target = min_capacity.min(MAX_QUEUED_EVENTS);
        if target == 0 {
            return;
        }
        loop {
            let grow_to = {
                let state = self.state.lock_irqsave();
                if state.queue.capacity() >= target {
                    return;
                }
                target
                    .max(state.queue.capacity().saturating_mul(2))
                    .clamp(16, MAX_QUEUED_EVENTS)
            };

            let mut replacement = VecDeque::with_capacity(grow_to);
            let mut state = self.state.lock_irqsave();
            if state.queue.capacity() >= target {
                drop(state);
                drop(replacement);
                return;
            }
            if replacement.capacity() < target {
                drop(state);
                drop(replacement);
                continue;
            }
            replacement.append(&mut state.queue);
            core::mem::swap(&mut state.queue, &mut replacement);
            drop(state);
            // Old backing storage drops outside the IRQ-save spinlock.
            drop(replacement);
            return;
        }
    }

    fn planned_event_count<const N: usize>(dispatches: &[Option<WatchDispatch>; N]) -> usize {
        let mut count = 0;
        for dispatch in dispatches.iter().flatten() {
            count += match dispatch {
                WatchDispatch::Event {
                    retire_oneshot: true,
                    ..
                }
                | WatchDispatch::Retire {
                    emit_delete_self: true,
                    ..
                } => 2,
                WatchDispatch::Event {
                    retire_oneshot: false,
                    ..
                }
                | WatchDispatch::Retire {
                    emit_delete_self: false,
                    ..
                } => 1,
            };
        }
        count
    }

    fn dispatch_and_wake<const N: usize>(
        &self,
        mut collect: impl FnMut(&InotifyState) -> [Option<WatchDispatch>; N],
    ) -> bool {
        loop {
            let grow_target = {
                let mut state = self.state.lock_irqsave();
                let dispatches = collect(&state);
                let needed = Self::planned_event_count(&dispatches);
                if needed == 0 {
                    drop(state);
                    drop(dispatches);
                    return false;
                }
                let target_capacity = state
                    .queue
                    .len()
                    .saturating_add(needed)
                    .min(MAX_QUEUED_EVENTS);
                if state.queue.capacity() >= target_capacity {
                    let CommitOutcome {
                        woke,
                        retired,
                        evicted,
                    } = Self::commit_dispatches(&mut state, dispatches);
                    drop(state);
                    // Drop retired watches (and backend identity tokens) and any evicted
                    // queued events outside the IRQ-save spinlock before waking waiters.
                    drop(retired);
                    drop(evicted);
                    if woke {
                        // Inotify events are queued before waking readers.
                        self.poll_rx.notify(IoEvents::IN);
                    }
                    return woke;
                }
                drop(state);
                // Drop temporary Arc<str> clones outside the spinlock before growing queue.
                drop(dispatches);
                target_capacity
            };
            self.ensure_queue_capacity(grow_target);
        }
    }

    fn commit_dispatches<const N: usize>(
        state: &mut InotifyState,
        dispatches: [Option<WatchDispatch>; N],
    ) -> CommitOutcome<N> {
        let mut woke = false;
        let mut retired: [Option<Watch>; N] = core::array::from_fn(|_| None);
        let mut evicted: [[Option<QueuedEvent>; 2]; N] = core::array::from_fn(|_| [None, None]);
        for (idx, dispatch) in dispatches.into_iter().enumerate() {
            let Some(dispatch) = dispatch else {
                continue;
            };
            match dispatch {
                WatchDispatch::Event {
                    wd,
                    mask,
                    cookie,
                    name,
                    retire_oneshot,
                } => {
                    if !state.watches.contains_key(&wd) {
                        // Release skipped event's Arc<str> outside the IRQ-save spinlock.
                        evicted[idx][0] = Some(QueuedEvent {
                            wd,
                            mask,
                            cookie,
                            name,
                        });
                        continue;
                    }
                    evicted[idx][0] = Self::push_event(&mut state.queue, wd, mask, cookie, name);
                    woke = true;
                    if retire_oneshot && let Some(watch) = state.remove_watch(wd) {
                        evicted[idx][1] =
                            Self::push_event(&mut state.queue, wd, IN_IGNORED, 0, None);
                        retired[idx] = Some(watch);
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
                            evicted[idx][0] =
                                Self::push_event(&mut state.queue, wd, IN_DELETE_SELF, 0, None);
                        }
                        evicted[idx][1] =
                            Self::push_event(&mut state.queue, wd, IN_IGNORED, 0, None);
                        retired[idx] = Some(watch);
                        woke = true;
                    }
                }
            }
        }
        CommitOutcome {
            woke,
            retired,
            evicted,
        }
    }

    fn match_watch_event(
        state: &InotifyState,
        inode: InodeKey,
        event_mask: u32,
        cookie: u32,
        name: Option<&Arc<str>>,
        disconnected: bool,
    ) -> Option<WatchDispatch> {
        if event_mask & IN_ALL_EVENTS == 0 {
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
            cookie,
            name: name.cloned(),
            retire_oneshot: watch.oneshot,
        })
    }

    fn notify_snapshot(
        &self,
        snapshot: &LocationSnapshot,
        exact_mask: u32,
        parent_mask: u32,
        source: SnapshotEventSource,
    ) {
        let filter_unlinked = source == SnapshotEventSource::FileIo
            && snapshot.binding == LocationBinding::Disconnected;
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
                                0,
                                Some(name),
                                filter_unlinked,
                            )
                        })
                        .flatten()
                })
            } else {
                None
            };
            let self_dispatch = Self::match_watch_event(
                state,
                snapshot.inode,
                exact_mask,
                0,
                None,
                filter_unlinked,
            );
            [parent_dispatch, self_dispatch]
        });
    }

    fn notify_exact_event(&self, inode: InodeKey, mask: u32) {
        self.dispatch_and_wake(|state| {
            [Self::match_watch_event(state, inode, mask, 0, None, false)]
        });
    }

    fn notify_parent_event(&self, parent: InodeKey, mask: u32, name: &Arc<str>) {
        self.dispatch_and_wake(|state| {
            [Self::match_watch_event(
                state,
                parent,
                mask,
                0,
                Some(name),
                false,
            )]
        });
    }

    fn notify_rename_entry(&self, renamed: &RenamedEntry, cookie1: u32, cookie2: u32) {
        let fs_id = renamed.filesystem;
        let old_parent = InodeKey::new(fs_id, renamed.old_parent.get());
        let new_parent = InodeKey::new(fs_id, renamed.new_parent.get());
        let source = InodeKey::new(fs_id, renamed.source_inode.get());
        let source_dir_mask = if renamed.source_type == NodeType::Directory {
            IN_ISDIR
        } else {
            0
        };

        self.dispatch_and_wake(|state| {
            if renamed.exchange {
                let Some(target) = &renamed.target else {
                    return [None, None, None, None, None, None];
                };
                let target_inode = InodeKey::new(target.filesystem, target.inode.get());
                let target_dir_mask = if target.node_type == NodeType::Directory {
                    IN_ISDIR
                } else {
                    0
                };
                // Match Linux fs/namei.c RENAME_EXCHANGE ordering: emit each
                // direction's IN_MOVED_FROM -> IN_MOVED_TO -> IN_MOVE_SELF
                // (without IN_ISDIR on IN_MOVE_SELF).
                [
                    Self::match_watch_event(
                        state,
                        old_parent,
                        IN_MOVED_FROM | source_dir_mask,
                        cookie1,
                        Some(&renamed.old_name),
                        false,
                    ),
                    Self::match_watch_event(
                        state,
                        new_parent,
                        IN_MOVED_TO | source_dir_mask,
                        cookie1,
                        Some(&renamed.new_name),
                        false,
                    ),
                    Self::match_watch_event(state, source, IN_MOVE_SELF, 0, None, false),
                    Self::match_watch_event(
                        state,
                        new_parent,
                        IN_MOVED_FROM | target_dir_mask,
                        cookie2,
                        Some(&renamed.new_name),
                        false,
                    ),
                    Self::match_watch_event(
                        state,
                        old_parent,
                        IN_MOVED_TO | target_dir_mask,
                        cookie2,
                        Some(&renamed.old_name),
                        false,
                    ),
                    Self::match_watch_event(state, target_inode, IN_MOVE_SELF, 0, None, false),
                ]
            } else {
                let target_attrib = renamed.target.as_ref().and_then(|target| {
                    let target_inode = InodeKey::new(target.filesystem, target.inode.get());
                    let target_dir_mask = if target.node_type == NodeType::Directory {
                        IN_ISDIR
                    } else {
                        0
                    };
                    // Linux fsnotify_move() invokes fsnotify_link_count(target) for
                    // overwritten files and directories; terminal IN_DELETE_SELF /
                    // IN_IGNORED retirement is driven by InodeLifecycleObserver when
                    // the final reference drops.
                    Self::match_watch_event(
                        state,
                        target_inode,
                        IN_ATTRIB | target_dir_mask,
                        0,
                        None,
                        false,
                    )
                });
                [
                    Self::match_watch_event(
                        state,
                        old_parent,
                        IN_MOVED_FROM | source_dir_mask,
                        cookie1,
                        Some(&renamed.old_name),
                        false,
                    ),
                    Self::match_watch_event(
                        state,
                        new_parent,
                        IN_MOVED_TO | source_dir_mask,
                        cookie1,
                        Some(&renamed.new_name),
                        false,
                    ),
                    target_attrib,
                    // Linux fsnotify_move emits IN_MOVE_SELF without IN_ISDIR.
                    Self::match_watch_event(state, source, IN_MOVE_SELF, 0, None, false),
                    None,
                    None,
                ]
            }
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

    fn push_event(
        queue: &mut VecDeque<QueuedEvent>,
        wd: i32,
        mask: u32,
        cookie: u32,
        name: Option<Arc<str>>,
    ) -> Option<QueuedEvent> {
        let incoming = QueuedEvent {
            wd,
            mask,
            cookie,
            name,
        };
        // Match Linux inotify_merge() / event_compare(): coalesce consecutive
        // identical events into the unread queue tail before capacity eviction,
        // returning the discarded incoming record so the caller drops any
        // Arc<str> outside the IRQ-save spinlock via `evicted`.
        if queue.back().is_some_and(|tail| {
            tail.can_merge_with(incoming.wd, incoming.mask, incoming.name.as_deref())
        }) {
            return Some(incoming);
        }
        let evicted = if queue.len() >= MAX_QUEUED_EVENTS {
            queue.pop_front()
        } else {
            None
        };
        debug_assert!(queue.len() < queue.capacity());
        queue.push_back(incoming);
        evicted
    }

    fn drain_events_into(&self, dst: &mut IoDst) -> StarryResult<usize> {
        const INLINE_RECORD_CAP: usize = INOTIFY_EVENT_SIZE + 256;
        let mut stack_buf = [0u8; INLINE_RECORD_CAP];
        let mut heap_buf = Vec::new();
        let mut written = 0;

        loop {
            let event = {
                let mut state = self.state.lock_irqsave();
                let Some(front) = state.queue.front() else {
                    break;
                };
                let record_len = front.record_len();
                if dst.remaining_mut() < record_len {
                    if written == 0 {
                        return Err(StarryError::InvalidInput);
                    }
                    break;
                }
                if record_len > INLINE_RECORD_CAP && heap_buf.capacity() < record_len {
                    drop(state);
                    heap_buf.clear();
                    if heap_buf.try_reserve_exact(record_len).is_err() {
                        if written > 0 {
                            return Ok(written);
                        }
                        return Err(StarryError::NoMemory);
                    }
                    continue;
                }
                state.queue.pop_front()
            };
            let Some(event) = event else {
                break;
            };
            let record_len = event.record_len();
            let encoded = if record_len <= INLINE_RECORD_CAP {
                let buf = &mut stack_buf[..record_len];
                event.write_encoded(buf);
                &*buf
            } else {
                heap_buf.resize(record_len, 0);
                event.write_encoded(&mut heap_buf);
                &heap_buf[..record_len]
            };
            // Match Linux v6.12 inotify_read(): once an event fits the caller's
            // remaining buffer, remove it under the queue lock, copy the full
            // record outside the lock in one contiguous write, and discard it
            // even on copy fault; -EFAULT takes precedence over any earlier
            // copied events.
            dst.write_all(encoded)?;
            written += record_len;
        }
        if written == 0 {
            Err(crate::StarryError::WouldBlock)
        } else {
            Ok(written)
        }
    }
}

impl FileLike for Inotify {
    fn epoll_links(&self) -> Option<&crate::file::EpollLinks> {
        Some(&self.epoll_links)
    }

    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(
            linux_raw_sys::general::ANON_INODE_FS_MAGIC,
        ))
    }

    fn validate_write_access(&self) -> StarryResult {
        Err(StarryError::BadFileDescriptor)
    }

    fn read(&self, dst: &mut IoDst) -> StarryResult<usize> {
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
                    .map(QueuedEvent::record_len)
                    .sum::<usize>()
                    .min(u32::MAX as usize) as u32;
                (arg as *mut u32).vm_write(current, pending)?;
                Ok(0)
            }
            _ => Err(StarryError::NotATty),
        }
    }
}

impl Readiness for Inotify {
    fn poll_ready(&self, q: &mut Query<'_>) -> IoEvents {
        q.watch(&self.poll_rx, IoEvents::IN);
        let mut events = IoEvents::empty();
        events.set(IoEvents::IN, !self.state.lock_irqsave().queue.is_empty());
        events
    }
}

fn event_name_len(name: Option<&str>) -> usize {
    match name {
        // Match Linux round_event_name_len(): include trailing NUL and round up
        // to sizeof(struct inotify_event) (16 bytes).
        Some(name) if !name.is_empty() => (name.len() + 1).next_multiple_of(INOTIFY_EVENT_SIZE),
        _ => 0,
    }
}

fn live_inotify_instances() -> Vec<Arc<Inotify>> {
    INOTIFY_INSTANCES.snapshot()
}

fn notify_location_mask(
    loc: &Location,
    base_mask: u32,
    include_is_dir: bool,
    source: SnapshotEventSource,
) {
    let instances = live_inotify_instances();
    if instances.is_empty() {
        return;
    }
    let mask = base_mask
        | if include_is_dir && loc.is_dir() {
            IN_ISDIR
        } else {
            0
        };
    let snapshot = LocationSnapshot::from_location(loc);
    for inotify in instances {
        inotify.notify_snapshot(&snapshot, mask, mask, source);
    }
}

/// Dispatches an `IN_MODIFY` notification for file I/O writes (`fsnotify_file`).
pub fn notify_modify_location(loc: &Location) {
    notify_location_mask(loc, IN_MODIFY, false, SnapshotEventSource::FileIo);
}

/// Dispatches an `IN_MODIFY` notification for `truncate` / `ftruncate`
/// (`do_truncate` -> `notify_change` -> `fsnotify_change` -> `fsnotify_dentry`).
pub fn notify_truncate_location(loc: &Location) {
    notify_location_mask(loc, IN_MODIFY, false, SnapshotEventSource::DentryChange);
}

/// Dispatches an `IN_MODIFY` notification preserving `IN_ISDIR` for directory
/// mtime updates (`fsnotify_change`).
pub fn notify_modify_kind_location(loc: &Location) {
    notify_location_mask(loc, IN_MODIFY, true, SnapshotEventSource::DentryChange);
}

/// Dispatches an `IN_ATTRIB` notification for metadata changes (`chmod`,
/// `chown`, or `utimensat` via `fsnotify_change`).
pub fn notify_attrib_location(loc: &Location) {
    notify_location_mask(loc, IN_ATTRIB, true, SnapshotEventSource::DentryChange);
}

/// Dispatches an `IN_ACCESS` notification for atime-only updates (`fsnotify_change`).
pub fn notify_access_location(loc: &Location) {
    notify_location_mask(loc, IN_ACCESS, true, SnapshotEventSource::DentryChange);
}

/// Dispatches an `IN_CLOSE_WRITE` notification for writable handle close (`fsnotify_file`).
pub fn notify_close_write_location(loc: &Location) {
    notify_location_mask(loc, IN_CLOSE_WRITE, false, SnapshotEventSource::FileIo);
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
        inotify.notify_snapshot(&snapshot, 0, mask, SnapshotEventSource::DentryChange);
    }
}

/// Dispatches `IN_ATTRIB` to watches on an unlinked non-directory inode before
/// its final reference is released (matching Linux `fsnotify_link_count`).
pub fn notify_unlink_attrib(removed: &RemovedEntry) {
    if removed.node_type == NodeType::Directory {
        return;
    }
    let instances = live_inotify_instances();
    if instances.is_empty() {
        return;
    }
    let inode = InodeKey::new(removed.filesystem, removed.inode.get());
    for inotify in instances {
        inotify.notify_exact_event(inode, IN_ATTRIB);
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

/// Dispatches `IN_MOVED_FROM`, `IN_MOVED_TO`, `IN_MOVE_SELF`, and replacement
/// `IN_ATTRIB` notifications for a completed rename or exchange.
///
/// Terminal `IN_DELETE_SELF` / `IN_IGNORED` retirement for an overwritten
/// target is driven by `InodeLifecycleObserver` when its last reference drops.
pub fn notify_rename(renamed: &RenamedEntry) {
    if renamed.no_op {
        return;
    }
    let instances = live_inotify_instances();
    if instances.is_empty() {
        return;
    }
    let cookie1 = next_rename_cookie();
    let cookie2 = if renamed.exchange {
        next_rename_cookie()
    } else {
        0
    };
    for inotify in instances {
        inotify.notify_rename_entry(renamed, cookie1, cookie2);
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
            .map(|event| {
                let record_len = event.record_len();
                let mut raw = vec![0xaa_u8; record_len];
                event.write_encoded(&mut raw);
                let wd = i32::from_ne_bytes(raw[0..4].try_into().unwrap());
                let mask = u32::from_ne_bytes(raw[4..8].try_into().unwrap());
                let len = u32::from_ne_bytes(raw[12..16].try_into().unwrap()) as usize;
                assert_eq!(INOTIFY_EVENT_SIZE + len, record_len);
                let name = if len == 0 {
                    None
                } else {
                    let bytes = &raw[16..16 + len];
                    let nul = bytes.iter().position(|&b| b == 0).unwrap();
                    assert!(bytes[nul..].iter().all(|&b| b == 0));
                    Some(alloc::string::String::from_utf8(bytes[..nul].to_vec()).unwrap())
                };
                (wd, mask, name)
            })
            .collect()
    }

    fn pending_bytes(inotify: &Inotify) -> usize {
        inotify
            .state
            .lock_irqsave()
            .queue
            .iter()
            .map(QueuedEvent::record_len)
            .sum()
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn live_instance_snapshot_is_owned_and_prunes_stale_entries() {
        let live = Arc::new(7_u8);
        let stale = Arc::new(9_u8);
        let instances = WeakObserverRegistry::new();
        instances.try_register(Arc::downgrade(&live)).unwrap();
        instances.try_register(Arc::downgrade(&stale)).unwrap();
        drop(stale);

        let snapshot = instances.snapshot();
        instances.try_register(Arc::downgrade(&live)).unwrap();

        assert_eq!(snapshot.len(), 1);
        assert_eq!(*snapshot[0], 7);
        assert_eq!(instances.snapshot().len(), 2);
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

        let inotify = Inotify::new().unwrap();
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
        inotify.notify_snapshot(&snap_b, IN_MODIFY, IN_MODIFY, SnapshotEventSource::FileIo);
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
            let inotify = Inotify::new().unwrap();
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
            inotify.notify_snapshot(&linked, IN_MODIFY, IN_MODIFY, SnapshotEventSource::FileIo);
            inotify.notify_snapshot(
                &linked,
                IN_CLOSE_WRITE,
                IN_CLOSE_WRITE,
                SnapshotEventSource::FileIo,
            );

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
                inotify.notify_snapshot(&snap, IN_MODIFY, IN_MODIFY, SnapshotEventSource::FileIo);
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

        let inotify = Inotify::new().unwrap();
        let parent_opts = parse_opts(IN_MODIFY);
        let child_opts = parse_opts(IN_MODIFY);
        let wd_parent = inotify.add_watch(parent, None, parent_opts).unwrap();
        let wd_child = inotify.add_watch(child, None, child_opts).unwrap();

        let snapshot = LocationSnapshot {
            inode: child,
            parent: Some((parent, Arc::from("uncertain.txt"))),
            binding: LocationBinding::Indeterminate,
        };
        inotify.notify_snapshot(&snapshot, IN_MODIFY, IN_MODIFY, SnapshotEventSource::FileIo);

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

        let inotify_excl = Inotify::new().unwrap();
        let inotify_incl = Inotify::new().unwrap();
        let excl_opts = ValidatedWatchMask::parse_bits(
            IN_ATTRIB | IN_MODIFY | IN_CLOSE_WRITE | IN_DELETE_SELF | IN_EXCL_UNLINK,
        )
        .unwrap()
        .into_request()
        .unwrap()
        .options;
        let incl_opts = ValidatedWatchMask::parse_bits(IN_ATTRIB | IN_MODIFY | IN_CLOSE_WRITE)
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
        // File I/O events (write, close-write) honor IN_EXCL_UNLINK when disconnected.
        inotify_excl.notify_snapshot(&snapshot, IN_MODIFY, IN_MODIFY, SnapshotEventSource::FileIo);
        inotify_excl.notify_snapshot(
            &snapshot,
            IN_CLOSE_WRITE,
            IN_CLOSE_WRITE,
            SnapshotEventSource::FileIo,
        );
        assert!(decode_events(&inotify_excl).is_empty());
        assert_ne!(wd_parent_excl, wd_child_excl);

        // Dentry metadata / truncate changes (fsnotify_change -> fsnotify_dentry)
        // are not filtered by IN_EXCL_UNLINK even on disconnected entries.
        inotify_excl.notify_snapshot(
            &snapshot,
            IN_ATTRIB,
            IN_ATTRIB,
            SnapshotEventSource::DentryChange,
        );
        inotify_excl.notify_snapshot(
            &snapshot,
            IN_MODIFY,
            IN_MODIFY,
            SnapshotEventSource::DentryChange,
        );
        assert_eq!(
            decode_events(&inotify_excl),
            vec![
                (
                    wd_parent_excl,
                    IN_ATTRIB,
                    Some(alloc::string::String::from("unlinked.txt"))
                ),
                (wd_child_excl, IN_ATTRIB, None),
                (
                    wd_parent_excl,
                    IN_MODIFY,
                    Some(alloc::string::String::from("unlinked.txt"))
                ),
                (wd_child_excl, IN_MODIFY, None),
            ]
        );

        inotify_incl.notify_snapshot(&snapshot, IN_MODIFY, IN_MODIFY, SnapshotEventSource::FileIo);
        inotify_incl.notify_snapshot(
            &snapshot,
            IN_CLOSE_WRITE,
            IN_CLOSE_WRITE,
            SnapshotEventSource::FileIo,
        );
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

        let inotify = Inotify::new().unwrap();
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

        let inotify = Inotify::new().unwrap();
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
        inotify.notify_snapshot(&snapshot, 0, IN_MODIFY, SnapshotEventSource::FileIo);
        inotify.notify_snapshot(&snapshot, 0, IN_CLOSE_WRITE, SnapshotEventSource::FileIo);
        inotify.notify_snapshot(&snapshot, 0, IN_MODIFY, SnapshotEventSource::FileIo);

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

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn event_record_alignment_and_short_buffer_semantics() {
        let domain = VfsDomain::new();
        let fs_id = FilesystemId::allocate(&domain);
        let parent = InodeKey::new(fs_id, 60);

        let inotify = Inotify::new().unwrap();
        let wd = inotify
            .add_watch(parent, None, parse_opts(IN_CREATE))
            .unwrap();

        // Empty queue with short 8-byte buffer returns WouldBlock (EAGAIN), not InvalidInput.
        let mut empty_short = FaultingBuf::new(8, None);
        assert!(matches!(
            inotify.drain_events_into(&mut empty_short),
            Err(StarryError::WouldBlock)
        ));
        assert_eq!(pending_bytes(&inotify), 0);

        // Single-char name "a": (1 + 1).next_multiple_of(16) == 16, total record == 32.
        let name_a: Arc<str> = Arc::from("a");
        inotify.notify_parent_event(parent, IN_CREATE, &name_a);
        assert_eq!(pending_bytes(&inotify), 32);

        let mut short_24 = FaultingBuf::new(24, None);
        assert!(matches!(
            inotify.drain_events_into(&mut short_24),
            Err(StarryError::InvalidInput)
        ));
        assert_eq!(pending_bytes(&inotify), 32);

        let mut exact_32 = FaultingBuf::new(32, None);
        assert_eq!(inotify.drain_events_into(&mut exact_32).unwrap(), 32);
        assert_eq!(exact_32.out.len(), 32);
        assert_eq!(
            i32::from_ne_bytes(exact_32.out[0..4].try_into().unwrap()),
            wd
        );
        assert_eq!(
            u32::from_ne_bytes(exact_32.out[4..8].try_into().unwrap()),
            IN_CREATE
        );
        assert_eq!(
            u32::from_ne_bytes(exact_32.out[12..16].try_into().unwrap()),
            16
        );
        assert_eq!(exact_32.out[16], b'a');
        assert!(exact_32.out[17..32].iter().all(|&b| b == 0));
        assert_eq!(pending_bytes(&inotify), 0);

        // 15-byte vs 16-byte names cross the 16-byte alignment boundary (32 vs 48 bytes).
        let name_15: Arc<str> = Arc::from("123456789012345");
        let name_16: Arc<str> = Arc::from("1234567890123456");
        inotify.notify_parent_event(parent, IN_CREATE, &name_15);
        inotify.notify_parent_event(parent, IN_CREATE, &name_16);
        assert_eq!(pending_bytes(&inotify), 32 + 48);

        // 48-byte buffer reads only the complete 32-byte first event, leaving the 48-byte second.
        let mut prefix_48 = FaultingBuf::new(48, None);
        assert_eq!(inotify.drain_events_into(&mut prefix_48).unwrap(), 32);
        assert_eq!(
            u32::from_ne_bytes(prefix_48.out[12..16].try_into().unwrap()),
            16
        );
        assert_eq!(&prefix_48.out[16..31], b"123456789012345");
        assert_eq!(prefix_48.out[31], 0);
        assert_eq!(pending_bytes(&inotify), 48);

        // 47-byte buffer rejects the 48-byte record without consuming it.
        let mut short_47 = FaultingBuf::new(47, None);
        assert!(matches!(
            inotify.drain_events_into(&mut short_47),
            Err(StarryError::InvalidInput)
        ));
        assert_eq!(pending_bytes(&inotify), 48);

        let mut exact_48 = FaultingBuf::new(48, None);
        assert_eq!(inotify.drain_events_into(&mut exact_48).unwrap(), 48);
        assert_eq!(
            u32::from_ne_bytes(exact_48.out[12..16].try_into().unwrap()),
            32
        );
        assert_eq!(&exact_48.out[16..32], b"1234567890123456");
        assert!(exact_48.out[32..48].iter().all(|&b| b == 0));
        assert_eq!(pending_bytes(&inotify), 0);

        // Unnamed IN_IGNORED keeps len=0 (16 bytes total).
        inotify.rm_watch(wd).unwrap();
        assert_eq!(pending_bytes(&inotify), INOTIFY_EVENT_SIZE);
        let mut short_15 = FaultingBuf::new(15, None);
        assert!(matches!(
            inotify.drain_events_into(&mut short_15),
            Err(StarryError::InvalidInput)
        ));
        let mut exact_16 = FaultingBuf::new(16, None);
        assert_eq!(inotify.drain_events_into(&mut exact_16).unwrap(), 16);
        assert_eq!(
            u32::from_ne_bytes(exact_16.out[4..8].try_into().unwrap()),
            IN_IGNORED
        );
        assert_eq!(
            u32::from_ne_bytes(exact_16.out[12..16].try_into().unwrap()),
            0
        );
        assert_eq!(pending_bytes(&inotify), 0);
    }

    #[cfg(not(axtest))]
    struct TestWakeCounter(core::sync::atomic::AtomicUsize);

    #[cfg(not(axtest))]
    impl TestWakeCounter {
        fn new() -> Arc<Self> {
            Arc::new(Self(core::sync::atomic::AtomicUsize::new(0)))
        }

        fn count(&self) -> usize {
            self.0.load(Ordering::Acquire)
        }
    }

    #[cfg(not(axtest))]
    impl alloc::task::Wake for TestWakeCounter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    #[cfg(not(axtest))]
    #[test]
    fn concurrent_instance_registration_and_snapshot_pruning_preserves_live_entries() {
        let registry: Arc<WeakObserverRegistry<usize>> = Arc::new(WeakObserverRegistry::new());
        let pinned = Arc::new(0x5a5a_usize);
        registry.try_register(Arc::downgrade(&pinned)).unwrap();

        let barrier = Arc::new(std::sync::Barrier::new(6));
        let mut handles = Vec::new();

        for tid in 0..3 {
            let registry = registry.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for iter in 0..64 {
                    let ephemeral = Arc::new(tid * 1000 + iter);
                    registry.try_register(Arc::downgrade(&ephemeral)).unwrap();
                    if (tid + iter) % 2 == 0 {
                        drop(ephemeral);
                    }
                }
            }));
        }

        for _ in 0..3 {
            let registry = registry.clone();
            let pinned = pinned.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..64 {
                    let live = registry.snapshot();
                    assert!(
                        live.iter().any(|entry| Arc::ptr_eq(entry, &pinned)),
                        "pinned live entry must never be lost during concurrent snapshot/pruning"
                    );
                }
            }));
        }

        for handle in handles {
            handle.join().unwrap();
        }

        let final_live = registry.snapshot();
        assert_eq!(final_live.len(), 1);
        assert!(Arc::ptr_eq(&final_live[0], &pinned));
        assert_eq!(registry.snapshot().len(), 1);
    }

    #[cfg(not(axtest))]
    #[test]
    fn concurrent_oneshot_rm_watch_and_retirement_emit_single_ignored_without_missed_wakeup() {
        let domain = VfsDomain::new();
        let fs_id = FilesystemId::allocate(&domain);

        for round in 0..64 {
            let inode = InodeKey::new(fs_id, 10_000 + round as u64);
            let inotify = Inotify::new().unwrap();
            let wd = inotify
                .add_watch(
                    inode,
                    None,
                    parse_opts(IN_MODIFY | IN_DELETE_SELF | IN_ONESHOT),
                )
                .unwrap();

            let wake_counter = TestWakeCounter::new();
            let target = Arc::new(core::task::Waker::from(wake_counter.clone()));
            let mut subscriptions = axpoll::Subscriptions::default();
            let mut query = Query::observe(
                IoEvents::IN,
                axpoll::Role::Shared,
                false,
                target,
                &mut subscriptions,
            );
            let _ = inotify.poll_ready(&mut query);
            query.finish().unwrap();

            let barrier = Arc::new(std::sync::Barrier::new(3));
            let t1_inotify = inotify.clone();
            let t1_barrier = barrier.clone();
            let t1 = std::thread::spawn(move || {
                let snap = LocationSnapshot {
                    inode,
                    parent: None,
                    binding: LocationBinding::Linked,
                };
                t1_barrier.wait();
                t1_inotify.notify_snapshot(&snap, IN_MODIFY, 0, SnapshotEventSource::FileIo);
            });

            let t2_inotify = inotify.clone();
            let t2_barrier = barrier.clone();
            let t2 = std::thread::spawn(move || {
                t2_barrier.wait();
                t2_inotify.rm_watch(wd)
            });

            let t3_inotify = inotify.clone();
            let t3_barrier = barrier.clone();
            let t3 = std::thread::spawn(move || {
                t3_barrier.wait();
                t3_inotify.retire_inode_watches(inode);
            });

            t1.join().unwrap();
            let rm_res = t2.join().unwrap();
            t3.join().unwrap();

            assert_index_bijection(&inotify);
            assert!(inotify.state.lock_irqsave().watches.is_empty());
            assert!(
                wake_counter.count() >= 1,
                "waiter must be woken when watch terminates (round {round})"
            );

            let events = decode_events(&inotify);
            let ignored_count = events.iter().filter(|e| e.1 == IN_IGNORED).count();
            assert_eq!(
                ignored_count, 1,
                "expected exactly one IN_IGNORED: {events:?}"
            );
            match rm_res {
                Ok(()) => assert_eq!(events, vec![(wd, IN_IGNORED, None)]),
                Err(StarryError::InvalidInput) => {
                    assert!(
                        events == vec![(wd, IN_MODIFY, None), (wd, IN_IGNORED, None)]
                            || events == vec![(wd, IN_DELETE_SELF, None), (wd, IN_IGNORED, None)],
                        "unexpected event sequence when rm_watch lost race: {events:?}"
                    );
                }
                Err(other) => panic!("unexpected rm_watch error: {other:?}"),
            }
            drop(subscriptions);
        }
    }

    #[cfg(not(axtest))]
    #[test]
    fn steady_state_notification_performs_zero_heap_allocations() {
        let domain = VfsDomain::new();
        let fs_id = FilesystemId::allocate(&domain);
        let parent = InodeKey::new(fs_id, 70);
        let child = InodeKey::new(fs_id, 71);

        let inotify = Inotify::new().unwrap();
        let wd = inotify
            .add_watch(parent, None, parse_opts(IN_MODIFY))
            .unwrap();
        let snap = LocationSnapshot {
            inode: child,
            parent: Some((parent, Arc::from("steady.txt"))),
            binding: LocationBinding::Linked,
        };

        // Warm up queue capacity outside the allocation audit.
        inotify.notify_snapshot(&snap, 0, IN_MODIFY, SnapshotEventSource::FileIo);
        assert_eq!(
            decode_events(&inotify),
            vec![(
                wd,
                IN_MODIFY,
                Some(alloc::string::String::from("steady.txt"))
            )]
        );

        let allocs = crate::host_alloc::audit_allocations(|| {
            inotify.notify_snapshot(&snap, 0, IN_MODIFY, SnapshotEventSource::FileIo);
        });
        assert_eq!(
            allocs, 0,
            "steady-state notify_snapshot must not allocate under IRQ-save lock"
        );
        assert_eq!(
            decode_events(&inotify),
            vec![(
                wd,
                IN_MODIFY,
                Some(alloc::string::String::from("steady.txt"))
            )]
        );
    }

    fn decode_events_with_cookies(
        inotify: &Inotify,
    ) -> Vec<(i32, u32, u32, Option<alloc::string::String>)> {
        let mut state = inotify.state.lock_irqsave();
        state
            .queue
            .drain(..)
            .map(|event| {
                let record_len = event.record_len();
                let mut raw = vec![0xaa_u8; record_len];
                event.write_encoded(&mut raw);
                let wd = i32::from_ne_bytes(raw[0..4].try_into().unwrap());
                let mask = u32::from_ne_bytes(raw[4..8].try_into().unwrap());
                let cookie = u32::from_ne_bytes(raw[8..12].try_into().unwrap());
                let len = u32::from_ne_bytes(raw[12..16].try_into().unwrap()) as usize;
                assert_eq!(INOTIFY_EVENT_SIZE + len, record_len);
                let name = if len == 0 {
                    None
                } else {
                    let bytes = &raw[16..16 + len];
                    let nul = bytes.iter().position(|&b| b == 0).unwrap();
                    assert!(bytes[nul..].iter().all(|&b| b == 0));
                    Some(alloc::string::String::from_utf8(bytes[..nul].to_vec()).unwrap())
                };
                (wd, mask, cookie, name)
            })
            .collect()
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn rename_overwrite_emits_attrib_without_premature_retirement_and_honors_oneshot() {
        use axfs_ng_vfs::ReplacedEntry;

        let domain = VfsDomain::new();
        let fs_id = FilesystemId::allocate(&domain);
        let dir_inode = InodeId::new(100);
        let src_inode = InodeId::new(101);
        let dst_inode = InodeId::new(102);

        let inotify = Inotify::new().unwrap();
        let wd_dir = inotify
            .add_watch(
                InodeKey::new(fs_id, dir_inode.get()),
                None,
                parse_opts(IN_MOVED_FROM | IN_MOVED_TO | IN_ONESHOT),
            )
            .unwrap();
        let wd_dst = inotify
            .add_watch(
                InodeKey::new(fs_id, dst_inode.get()),
                None,
                parse_opts(IN_ATTRIB | IN_DELETE_SELF),
            )
            .unwrap();
        let wd_src = inotify
            .add_watch(
                InodeKey::new(fs_id, src_inode.get()),
                None,
                parse_opts(IN_MOVE_SELF),
            )
            .unwrap();

        let renamed = RenamedEntry {
            filesystem: fs_id,
            old_parent: dir_inode,
            old_name: Arc::from("src.txt"),
            new_parent: dir_inode,
            new_name: Arc::from("dst.txt"),
            source_inode: src_inode,
            source_type: NodeType::RegularFile,
            target: Some(ReplacedEntry {
                filesystem: fs_id,
                inode: dst_inode,
                node_type: NodeType::RegularFile,
            }),
            no_op: false,
            exchange: false,
        };
        inotify.notify_rename_entry(&renamed, 77, 0);

        // Same-dir rename with IN_ONESHOT fires IN_MOVED_FROM + IN_IGNORED once
        // without emitting IN_MOVED_TO to the already-retired watch. The replaced
        // target receives IN_ATTRIB and stays watched until lifecycle retirement.
        assert_eq!(
            decode_events_with_cookies(&inotify),
            vec![
                (
                    wd_dir,
                    IN_MOVED_FROM,
                    77,
                    Some(alloc::string::String::from("src.txt"))
                ),
                (wd_dir, IN_IGNORED, 0, None),
                (wd_dst, IN_ATTRIB, 0, None),
                (wd_src, IN_MOVE_SELF, 0, None),
            ]
        );
        assert_index_bijection(&inotify);
        assert!(inotify.state.lock_irqsave().watches.contains_key(&wd_dst));

        inotify.retire_inode_watches(InodeKey::new(fs_id, dst_inode.get()));
        assert_eq!(
            decode_events_with_cookies(&inotify),
            vec![
                (wd_dst, IN_DELETE_SELF, 0, None),
                (wd_dst, IN_IGNORED, 0, None),
            ]
        );
        assert_index_bijection(&inotify);
    }

    #[cfg(not(axtest))]
    #[test]
    fn steady_state_rename_notification_performs_zero_heap_allocations() {
        use axfs_ng_vfs::ReplacedEntry;

        let domain = VfsDomain::new();
        let fs_id = FilesystemId::allocate(&domain);
        let dir_inode = InodeId::new(110);
        let src_inode = InodeId::new(111);
        let dst_inode = InodeId::new(112);

        let inotify = Inotify::new().unwrap();
        let wd_dir = inotify
            .add_watch(
                InodeKey::new(fs_id, dir_inode.get()),
                None,
                parse_opts(IN_MOVED_FROM | IN_MOVED_TO),
            )
            .unwrap();
        let wd_src = inotify
            .add_watch(
                InodeKey::new(fs_id, src_inode.get()),
                None,
                parse_opts(IN_MOVE_SELF),
            )
            .unwrap();
        let wd_dst = inotify
            .add_watch(
                InodeKey::new(fs_id, dst_inode.get()),
                None,
                parse_opts(IN_MOVE_SELF),
            )
            .unwrap();

        let exchange = RenamedEntry {
            filesystem: fs_id,
            old_parent: dir_inode,
            old_name: Arc::from("a.txt"),
            new_parent: dir_inode,
            new_name: Arc::from("b.txt"),
            source_inode: src_inode,
            source_type: NodeType::RegularFile,
            target: Some(ReplacedEntry {
                filesystem: fs_id,
                inode: dst_inode,
                node_type: NodeType::RegularFile,
            }),
            no_op: false,
            exchange: true,
        };

        // Warm up queue capacity outside the allocation audit.
        inotify.notify_rename_entry(&exchange, 11, 22);
        assert_eq!(decode_events_with_cookies(&inotify).len(), 6);

        let allocs = crate::host_alloc::audit_allocations(|| {
            inotify.notify_rename_entry(&exchange, 33, 44);
        });
        assert_eq!(
            allocs, 0,
            "steady-state notify_rename_entry must not allocate under IRQ-save lock"
        );
        assert_eq!(
            decode_events_with_cookies(&inotify),
            vec![
                (
                    wd_dir,
                    IN_MOVED_FROM,
                    33,
                    Some(alloc::string::String::from("a.txt"))
                ),
                (
                    wd_dir,
                    IN_MOVED_TO,
                    33,
                    Some(alloc::string::String::from("b.txt"))
                ),
                (wd_src, IN_MOVE_SELF, 0, None),
                (
                    wd_dir,
                    IN_MOVED_FROM,
                    44,
                    Some(alloc::string::String::from("b.txt"))
                ),
                (
                    wd_dir,
                    IN_MOVED_TO,
                    44,
                    Some(alloc::string::String::from("a.txt"))
                ),
                (wd_dst, IN_MOVE_SELF, 0, None),
            ]
        );
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn tail_coalescing_matches_linux_and_preserves_oneshot_and_ignored() {
        let domain = VfsDomain::new();
        let fs_id = FilesystemId::allocate(&domain);
        let dir = InodeKey::new(fs_id, 120);
        let file = InodeKey::new(fs_id, 121);

        let inotify = Inotify::new().unwrap();
        let wd_file = inotify
            .add_watch(file, None, parse_opts(IN_ATTRIB | IN_MODIFY))
            .unwrap();
        let wd_dir = inotify
            .add_watch(dir, None, parse_opts(IN_ATTRIB | IN_MODIFY))
            .unwrap();

        // Consecutive identical unnamed events coalesce into one record; draining
        // allows the next identical event to be queued again.
        inotify.notify_exact_event(file, IN_ATTRIB);
        inotify.notify_exact_event(file, IN_ATTRIB);
        assert_eq!(decode_events(&inotify), vec![(wd_file, IN_ATTRIB, None)]);

        inotify.notify_exact_event(file, IN_ATTRIB);
        assert_eq!(decode_events(&inotify), vec![(wd_file, IN_ATTRIB, None)]);

        // Intervening different mask prevents coalescing (only unread tail is compared).
        inotify.notify_exact_event(file, IN_ATTRIB);
        inotify.notify_exact_event(file, IN_MODIFY);
        inotify.notify_exact_event(file, IN_ATTRIB);
        assert_eq!(
            decode_events(&inotify),
            vec![
                (wd_file, IN_ATTRIB, None),
                (wd_file, IN_MODIFY, None),
                (wd_file, IN_ATTRIB, None),
            ]
        );

        // Full mask (including IN_ISDIR) must match.
        inotify.notify_exact_event(file, IN_ATTRIB);
        inotify.notify_exact_event(file, IN_ATTRIB | IN_ISDIR);
        assert_eq!(
            decode_events(&inotify),
            vec![
                (wd_file, IN_ATTRIB, None),
                (wd_file, IN_ATTRIB | IN_ISDIR, None),
            ]
        );

        // Named events coalesce only when consecutive names match; non-tail duplicates stay.
        let name_a: Arc<str> = Arc::from("a.txt");
        let name_b: Arc<str> = Arc::from("b.txt");
        inotify.notify_parent_event(dir, IN_ATTRIB, &name_a);
        inotify.notify_parent_event(dir, IN_ATTRIB, &name_a);
        inotify.notify_parent_event(dir, IN_ATTRIB, &name_b);
        inotify.notify_parent_event(dir, IN_ATTRIB, &name_a);
        assert_eq!(
            decode_events(&inotify),
            vec![
                (wd_dir, IN_ATTRIB, Some(alloc::string::String::from("a.txt"))),
                (wd_dir, IN_ATTRIB, Some(alloc::string::String::from("b.txt"))),
                (wd_dir, IN_ATTRIB, Some(alloc::string::String::from("a.txt"))),
            ]
        );

        // Cookie is ignored during tail comparison, while IN_IGNORED never coalesces.
        {
            let mut state = inotify.state.lock_irqsave();
            state.queue.reserve(4);
            assert!(
                Inotify::push_event(
                    &mut state.queue,
                    wd_dir,
                    IN_MOVED_FROM,
                    11,
                    Some(name_a.clone())
                )
                .is_none()
            );
            let merged = Inotify::push_event(
                &mut state.queue,
                wd_dir,
                IN_MOVED_FROM,
                22,
                Some(name_a.clone()),
            );
            assert!(merged.is_some());
            assert!(Inotify::push_event(&mut state.queue, wd_dir, IN_IGNORED, 0, None).is_none());
            assert!(Inotify::push_event(&mut state.queue, wd_dir, IN_IGNORED, 0, None).is_none());
        }
        assert_eq!(
            decode_events_with_cookies(&inotify),
            vec![
                (
                    wd_dir,
                    IN_MOVED_FROM,
                    11,
                    Some(alloc::string::String::from("a.txt"))
                ),
                (wd_dir, IN_IGNORED, 0, None),
                (wd_dir, IN_IGNORED, 0, None),
            ]
        );

        // A coalesced event on an IN_ONESHOT watch still retires the watch and queues IN_IGNORED.
        inotify.notify_exact_event(file, IN_ATTRIB);
        inotify
            .add_watch(file, None, parse_opts(IN_ATTRIB | IN_ONESHOT))
            .unwrap();
        inotify.notify_exact_event(file, IN_ATTRIB);
        assert_eq!(
            decode_events(&inotify),
            vec![(wd_file, IN_ATTRIB, None), (wd_file, IN_IGNORED, None)]
        );
        assert!(!inotify.state.lock_irqsave().watches.contains_key(&wd_file));
        assert_index_bijection(&inotify);
    }

    #[cfg(not(axtest))]
    #[test]
    fn full_queue_duplicate_coalesces_without_evicting_head_or_allocating() {
        let domain = VfsDomain::new();
        let fs_id = FilesystemId::allocate(&domain);
        let dir = InodeKey::new(fs_id, 130);

        let inotify = Inotify::new().unwrap();
        let wd = inotify
            .add_watch(dir, None, parse_opts(IN_ATTRIB | IN_MODIFY))
            .unwrap();

        let head_name: Arc<str> = Arc::from("head-sentinel");
        let mid_a: Arc<str> = Arc::from("mid-a");
        let mid_b: Arc<str> = Arc::from("mid-b");
        let tail_name: Arc<str> = Arc::from("tail-dup");
        let overflow_name: Arc<str> = Arc::from("after-full");

        inotify.notify_parent_event(dir, IN_ATTRIB, &head_name);
        for i in 1..(MAX_QUEUED_EVENTS - 1) {
            let name = if i % 2 == 0 { &mid_a } else { &mid_b };
            inotify.notify_parent_event(dir, IN_MODIFY, name);
        }
        inotify.notify_parent_event(dir, IN_ATTRIB, &tail_name);

        assert_eq!(inotify.state.lock_irqsave().queue.len(), MAX_QUEUED_EVENTS);

        // Duplicate matching the unread tail must coalesce before eviction and
        // perform zero heap allocations under the IRQ-save spinlock.
        let allocs = crate::host_alloc::audit_allocations(|| {
            inotify.notify_parent_event(dir, IN_ATTRIB, &tail_name);
            inotify.notify_parent_event(dir, IN_ATTRIB, &tail_name);
        });
        assert_eq!(
            allocs, 0,
            "coalescing duplicate on a full queue must not allocate"
        );
        {
            let state = inotify.state.lock_irqsave();
            assert_eq!(state.queue.len(), MAX_QUEUED_EVENTS);
            let front = state.queue.front().unwrap();
            assert_eq!(front.wd, wd);
            assert_eq!(front.mask, IN_ATTRIB);
            assert_eq!(front.name.as_deref(), Some("head-sentinel"));
            let back = state.queue.back().unwrap();
            assert_eq!(back.wd, wd);
            assert_eq!(back.mask, IN_ATTRIB);
            assert_eq!(back.name.as_deref(), Some("tail-dup"));
        }

        // A distinct event on a full queue still evicts the head and appends at the tail.
        let allocs_evict = crate::host_alloc::audit_allocations(|| {
            inotify.notify_parent_event(dir, IN_ATTRIB, &overflow_name);
        });
        assert_eq!(allocs_evict, 0);
        {
            let state = inotify.state.lock_irqsave();
            assert_eq!(state.queue.len(), MAX_QUEUED_EVENTS);
            let front = state.queue.front().unwrap();
            assert_eq!(front.name.as_deref(), Some("mid-b"));
            let back = state.queue.back().unwrap();
            assert_eq!(back.name.as_deref(), Some("after-full"));
        }
    }
}
