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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BindingState {
    Linked,
    Disconnected,
    Indeterminate,
    Unbound,
}

/// Consistent event snapshot derived from a single `Location::position()` read.
struct LocationSnapshot {
    inode: InodeKey,
    parent: Option<(InodeKey, Arc<str>)>,
    binding: BindingState,
}

impl LocationSnapshot {
    fn from_location(loc: &Location) -> Self {
        let pos = loc.position();
        let binding = match pos.binding {
            LocationBinding::Linked => BindingState::Linked,
            LocationBinding::Disconnected => BindingState::Disconnected,
            LocationBinding::Indeterminate => BindingState::Indeterminate,
            LocationBinding::Root | LocationBinding::Anonymous => BindingState::Unbound,
        };
        let parent = pos
            .parent
            .filter(|_| !pos.name.is_empty())
            .map(|parent| (InodeKey::for_location(&parent), pos.name));
        Self {
            inode: InodeKey::for_location(loc),
            parent,
            binding,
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
    queue: VecDeque<Vec<u8>>,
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
            if let Some((wd, watch)) = state
                .watches
                .iter_mut()
                .find(|(_, watch)| watch.inode == inode)
            {
                match options.update_mode {
                    WatchUpdateMode::CreateOnly => Err(StarryError::AlreadyExists),
                    WatchUpdateMode::Replace => {
                        watch.mask = options.event_mask;
                        watch.oneshot = options.oneshot;
                        watch.excl_unlink = options.excl_unlink;
                        Ok(*wd)
                    }
                    WatchUpdateMode::Add => {
                        watch.mask |= options.event_mask;
                        watch.oneshot |= options.oneshot;
                        watch.excl_unlink |= options.excl_unlink;
                        Ok(*wd)
                    }
                }
            } else {
                let wd = state.next_wd;
                match state.next_wd.checked_add(1) {
                    Some(next_wd) => {
                        state.next_wd = next_wd;
                        state.watches.insert(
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
                alloc::vec![WatchDispatch::Retire {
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

    fn dispatch_and_wake(&self, collect: impl FnOnce(&InotifyState) -> Vec<WatchDispatch>) {
        let (woke, retired) = {
            let mut state = self.state.lock_irqsave();
            let dispatches = collect(&state);
            if dispatches.is_empty() {
                (false, Vec::new())
            } else {
                Self::commit_dispatches(&mut state, dispatches)
            }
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
        dispatches: Vec<WatchDispatch>,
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
                    if retire_oneshot && let Some(watch) = state.watches.remove(&wd) {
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
                    if let Some(watch) = state.watches.remove(&wd) {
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

    fn notify_snapshot(&self, snapshot: &LocationSnapshot, exact_mask: u32, parent_mask: u32) {
        self.dispatch_and_wake(|state| {
            state
                .watches
                .iter()
                .filter_map(|(wd, watch)| {
                    if snapshot.binding == BindingState::Disconnected && watch.excl_unlink {
                        return None;
                    }
                    if exact_mask != 0
                        && watch.inode == snapshot.inode
                        && watch.mask & (exact_mask & IN_ALL_EVENTS) != 0
                    {
                        return Some(WatchDispatch::Event {
                            wd: *wd,
                            mask: exact_mask,
                            name: None,
                            retire_oneshot: watch.oneshot,
                        });
                    }
                    let Some((parent_inode, name)) = &snapshot.parent else {
                        return None;
                    };
                    if parent_mask == 0
                        || watch.inode != *parent_inode
                        || watch.mask & (parent_mask & IN_ALL_EVENTS) == 0
                    {
                        return None;
                    }
                    match snapshot.binding {
                        BindingState::Linked | BindingState::Disconnected => {
                            Some(WatchDispatch::Event {
                                wd: *wd,
                                mask: parent_mask,
                                name: Some(name.clone()),
                                retire_oneshot: watch.oneshot,
                            })
                        }
                        // Indeterminate bindings must neither pretend to be linked nor
                        // fabricate an unlinked decision; unbound entries have no parent.
                        BindingState::Indeterminate | BindingState::Unbound => None,
                    }
                })
                .collect()
        });
    }

    fn notify_parent_event(&self, parent: InodeKey, mask: u32, name: &Arc<str>) {
        self.dispatch_and_wake(|state| {
            state
                .watches
                .iter()
                .filter_map(|(wd, watch)| {
                    if watch.inode == parent && watch.mask & (mask & IN_ALL_EVENTS) != 0 {
                        Some(WatchDispatch::Event {
                            wd: *wd,
                            mask,
                            name: Some(name.clone()),
                            retire_oneshot: watch.oneshot,
                        })
                    } else {
                        None
                    }
                })
                .collect()
        });
    }

    fn retire_inode_watches(&self, inode: InodeKey) {
        self.dispatch_and_wake(|state| {
            state
                .watches
                .iter()
                .filter_map(|(wd, watch)| {
                    (watch.inode == inode).then_some(WatchDispatch::Retire {
                        wd: *wd,
                        emit_delete_self: watch.mask & IN_DELETE_SELF != 0,
                    })
                })
                .collect()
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

fn notify_instances(notify: impl Fn(&Inotify)) {
    let instances = {
        let mut registry = INOTIFY_INSTANCES.lock_irqsave();
        if registry.is_empty() {
            return;
        }
        snapshot_live_instances(&mut registry)
    };
    for inotify in instances {
        notify(&inotify);
    }
}

fn notify_location(loc: &Location, event: u32) {
    let snapshot = LocationSnapshot::from_location(loc);
    notify_instances(|inotify| {
        inotify.notify_snapshot(&snapshot, event, event);
    });
}

pub fn notify_modify_location(loc: &Location) {
    notify_location(loc, IN_MODIFY);
}

pub fn notify_close_write_location(loc: &Location) {
    notify_location(loc, IN_CLOSE_WRITE);
}

/// Dispatches an `IN_CREATE` notification to watches on `loc`'s parent directory.
pub fn notify_create_location(loc: &Location, is_dir: bool) {
    let snapshot = LocationSnapshot::from_location(loc);
    let mask = IN_CREATE | if is_dir { IN_ISDIR } else { 0 };
    notify_instances(|inotify| {
        inotify.notify_snapshot(&snapshot, 0, mask);
    });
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
    let parent = InodeKey::new(removed.parent_filesystem, removed.parent_inode.get());
    let mask = IN_DELETE
        | if removed.node_type == NodeType::Directory {
            IN_ISDIR
        } else {
            0
        };
    notify_instances(|inotify| {
        inotify.notify_parent_event(parent, mask, &removed.name);
    });
}

/// Retires watches targeting `inode`, emitting `IN_DELETE_SELF` (if watched)
/// followed by `IN_IGNORED` once per watch.
pub(crate) fn notify_inode_retired(inode: InodeKey) {
    notify_instances(|inotify| {
        inotify.retire_inode_watches(inode);
    });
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

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn indeterminate_binding_does_not_fabricate_parent_event_while_preserving_self_event() {
        let domain = VfsDomain::new();
        let fs_id = FilesystemId::allocate(&domain);
        let parent = InodeKey::new(fs_id, 10);
        let child = InodeKey::new(fs_id, 11);

        let inotify = Inotify::new();
        let parent_opts = ValidatedWatchMask::parse_bits(IN_MODIFY)
            .unwrap()
            .into_request()
            .unwrap()
            .options;
        let child_opts = ValidatedWatchMask::parse_bits(IN_MODIFY)
            .unwrap()
            .into_request()
            .unwrap()
            .options;
        let wd_parent = inotify.add_watch(parent, None, parent_opts).unwrap();
        let wd_child = inotify.add_watch(child, None, child_opts).unwrap();

        let snapshot = LocationSnapshot {
            inode: child,
            parent: Some((parent, Arc::from("uncertain.txt"))),
            binding: BindingState::Indeterminate,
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
            binding: BindingState::Disconnected,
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
            binding: BindingState::Linked,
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
            vec![(wd, IN_MODIFY, Some(alloc::string::String::from("event.txt")))]
        );
    }
}
