//! Persistent watches keyed by descriptor number and open file identity.
//! Graph edits precede instance control; scans only descend from parent to
//! child. Source notifications operate solely on the shared mux.

use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
    vec::Vec,
};

use ax_lazyinit::OnceLock;
use axpoll::{
    IoEvents, Query, Role, Subscriptions,
    mux::{ReadyQueue, WatchId},
};
use bitflags::bitflags;
use hashbrown::{HashMap, HashSet};
use linux_raw_sys::general::{EPOLLET, EPOLLEXCLUSIVE, EPOLLONESHOT, epoll_event};

use super::{
    FileLike,
    epoll_topology::{
        EpollTopology, EpollTopologyLink, commit_nested_link, detach_nested_link,
        detach_parent_link, lock_epoll_topology, prepare_nested_link, reserve_nested_link,
    },
};
use crate::{StarryError, StarryResult};

pub struct EpollEvent {
    pub events: IoEvents,
    pub user_data: u64,
}

bitflags! {
    #[derive(Debug, Clone, Copy, Default)]
    pub struct EpollFlags: u32 {
        const EDGE_TRIGGER = EPOLLET;
        const ONESHOT = EPOLLONESHOT;
        const EXCLUSIVE = EPOLLEXCLUSIVE;
    }
}

pub struct Epoll {
    pub(super) links: EpollLinks,
    pub(super) inner: Arc<EpollInner>,
}

pub(super) struct EpollInner {
    pub(super) topology: EpollTopology,
    control: SleepLock<Control>,
    ready: Arc<ReadyQueue>,
    uid: u32,
}

/// Embedded once per pollable open file, not once per fd installation.
/// Weak owners avoid cycles even when epolls themselves are watched.
pub struct EpollLinks {
    owners: OnceLock<Box<SleepLock<Owners>>>,
}

type Owners = HashMap<(usize, WatchId), Weak<EpollInner>>;

#[derive(Default)]
struct Control {
    keys: HashMap<Key, WatchId>,
    entries: HashMap<WatchId, Watch>,
}

// The watch's Weak pins the allocation, preventing address reuse.
type Key = (i32, usize);

struct Watch {
    key: Key,
    file: Weak<dyn FileLike>,
    event: EpollEvent,
    exclusive: bool,
    nested: Option<EpollTopologyLink>,
    _subscriptions: Subscriptions,
    _charge: Charge,
}

/// All nested probes share the outermost retirement scope. A failed weak
/// upgrade needs no separate cleanup: the file is already running its Drop.
#[derive(Default)]
struct Pins {
    // No heap allocation for a single flat candidate.
    first: Option<Arc<dyn FileLike>>,
    files: Vec<Arc<dyn FileLike>>,
    nodes: Vec<Arc<EpollInner>>,
}

impl Default for Epoll {
    fn default() -> Self {
        Self::new()
    }
}

impl Epoll {
    pub fn new() -> Self {
        #[cfg(not(all(test, not(axtest))))]
        let uid = crate::task::try_current_user_task()
            .ok()
            .flatten()
            .map_or(0, |task| task.as_thread().cred().uid);
        #[cfg(all(test, not(axtest)))]
        let uid = 0;
        Self {
            links: EpollLinks::new(),
            inner: Arc::new(EpollInner {
                topology: EpollTopology::default(),
                control: SleepLock::new(Control::default()),
                ready: ReadyQueue::new(),
                uid,
            }),
        }
    }

    /// Use the syscall's pinned target even if another task reuses `fd`.
    pub(crate) fn add_file(
        &self,
        fd: i32,
        file: &Arc<dyn FileLike>,
        event: EpollEvent,
        flags: EpollFlags,
    ) -> StarryResult<()> {
        let links = self.target_links(file.as_ref())?;
        let child = file.downcast_ref::<Self>();
        let exclusive = flags.contains(EpollFlags::EXCLUSIVE);
        if exclusive && (child.is_some() || flags.contains(EpollFlags::ONESHOT)) {
            return Err(StarryError::InvalidInput);
        }
        let key = (fd, Arc::as_ptr(file).cast::<()>() as usize);
        let mut pins = Pins::default();
        let mut subscriptions = Subscriptions::default();
        // Declare the rollback owner before both guards. An arm failure
        // must not acquire the accounting mutex during graph teardown.
        let charge;
        let graph = lock_epoll_topology();
        let mut control = self.inner.control.lock();
        if control.keys.contains_key(&key) {
            return Err(StarryError::AlreadyExists);
        }
        control
            .keys
            .try_reserve(1)
            .map_err(|_| StarryError::NoMemory)?;
        control
            .entries
            .try_reserve(1)
            .map_err(|_| StarryError::NoMemory)?;
        let nested = if let Some(child) = child {
            let (link, descendants) =
                prepare_nested_link(&self.inner, &child.inner, &mut pins.nodes)?;
            pins.collect_leaves(&child.inner, descendants)?;
            reserve_nested_link(&self.inner, &child.inner)?;
            Some(link)
        } else {
            None
        };

        // Check the proposed edge before arming a single source. Traversal
        // accounts for the extra parent without publishing it to readers.
        if let Some(child) = child {
            for leaf in &pins.files {
                if let Some(reverse) = leaf.epoll_links() {
                    reverse.check_paths(&self.inner, Some(&child.inner), &mut pins.nodes)?;
                }
            }
        } else if self.inner.topology.has_parents() {
            links.check_paths(&self.inner, None, &mut pins.nodes)?;
        }
        charge = Charge::new(self.inner.uid)?;
        let mask = event.events | IoEvents::ALWAYS_POLL;
        let edge = flags.contains(EpollFlags::EDGE_TRIGGER);
        let queue = &self.inner.ready;
        let id = queue
            .insert(mask, edge, flags.contains(EpollFlags::ONESHOT))
            .map_err(|_| StarryError::NoMemory)?;
        let role = if exclusive {
            Role::ExclusiveObserver
        } else {
            Role::Shared
        };
        let mut query =
            Query::observe(mask, role, true, queue.target(id), &mut subscriptions).with_edge(edge);
        let snapshot = probe_file(file.as_ref(), &mut query, 1, &mut pins);
        let ready = match query
            .finish()
            .map_err(|_| StarryError::NoMemory)
            .and(snapshot)
            .and_then(|ready| {
                links.link(&self.inner, id)?;
                Ok(ready)
            })
        {
            Ok(ready) => ready,
            Err(err) => {
                queue.remove(id);
                return Err(err);
            }
        };

        if let (Some(child), Some(link)) = (child, &nested) {
            commit_nested_link(&self.inner, &child.inner, link);
        }
        control.keys.insert(key, id);
        control.entries.insert(
            id,
            Watch {
                key,
                file: Arc::downgrade(file),
                event,
                exclusive,
                nested,
                _subscriptions: subscriptions,
                _charge: charge,
            },
        );
        queue.activate_with(id, ready, || {
            drop(control);
            drop(graph);
        });
        Ok(())
    }

    fn target_links<'a>(&self, file: &'a dyn FileLike) -> StarryResult<&'a EpollLinks> {
        if file
            .downcast_ref::<Self>()
            .is_some_and(|ep| Arc::ptr_eq(&ep.inner, &self.inner))
        {
            return Err(StarryError::InvalidInput);
        }
        file.epoll_links().ok_or(StarryError::OperationNotPermitted)
    }

    pub(crate) fn modify_file(
        &self,
        fd: i32,
        file: &Arc<dyn FileLike>,
        event: EpollEvent,
        flags: EpollFlags,
    ) -> StarryResult<()> {
        self.target_links(file.as_ref())?;
        let mut pins = Pins::default();
        let mut control = self.inner.control.lock();
        let id = control.lookup(fd, file)?;
        let watch = control.entries.get_mut(&id).expect("indexed watch");
        if watch.exclusive || flags.contains(EpollFlags::EXCLUSIVE) {
            return Err(StarryError::InvalidInput);
        }
        let mask = event.events | IoEvents::ALWAYS_POLL;
        let edge = flags.contains(EpollFlags::EDGE_TRIGGER);
        let oneshot = flags.contains(EpollFlags::ONESHOT);
        let ready = self.inner.ready.modify(id, mask, edge, oneshot, || {
            probe_file(
                file.as_ref(),
                &mut Query::probe(mask).with_edge(edge),
                1,
                &mut pins,
            )
        })?;
        watch.event = event;
        self.inner.ready.activate_with(id, ready, || drop(control));
        Ok(())
    }

    pub(crate) fn delete_file(&self, fd: i32, file: &Arc<dyn FileLike>) -> StarryResult<()> {
        let links = self.target_links(file.as_ref())?;
        let retired = {
            let _graph = lock_epoll_topology();
            let mut control = self.inner.control.lock();
            let id = control.lookup(fd, file)?;
            self.inner.remove(&mut control, id, Some(links))
        };
        drop(retired);
        Ok(())
    }

    pub(crate) fn waiter(&self) -> axpoll::mux::Waiter<'_> {
        self.inner.ready.waiter()
    }

    pub(crate) fn has_candidates(&self) -> bool {
        self.inner.ready.has_candidates()
    }

    // A thread exiting on a fatal signal cannot harvest its selected events.
    pub(crate) fn wake_next(&self) {
        self.inner.ready.wake_next();
    }

    pub fn wait_events_with(
        &self,
        max_events: usize,
        mut put_event: impl FnMut(usize, epoll_event) -> StarryResult<()>,
    ) -> StarryResult<usize> {
        if max_events == 0 {
            return Err(StarryError::InvalidInput);
        }
        let mut count = 0;
        let mut pins = Pins::default();
        let result = self.inner.scan(0, max_events, &mut pins, |event| {
            match put_event(count, event) {
                Ok(()) => count += 1,
                Err(err) if count == 0 => return Err(err),
                Err(_) => return Ok(Action::Restore),
            }
            Ok(Action::Commit {
                done: count >= max_events,
            })
        });
        drop(pins);
        self.wake_next();
        if count == 0 {
            result?;
            Err(StarryError::WouldBlock)
        } else {
            Ok(count)
        }
    }

    pub(super) fn probe(&self, q: &mut Query<'_>) -> IoEvents {
        match self.inner.probe(q, 0, &mut Pins::default()) {
            Ok(ready) => ready,
            Err(_) => {
                q.fail_allocation();
                IoEvents::empty()
            }
        }
    }
}

impl Pins {
    // Only graph-changing nested ADD walks descendants. Delivery and MOD
    // never enumerate watches, including watches of unrelated leaves.
    fn collect_leaves(&mut self, child: &Arc<EpollInner>, descendants: usize) -> StarryResult<()> {
        let mut visited = HashSet::new();
        let mut leaves = HashSet::new();
        for node in core::iter::once(child).chain(&self.nodes[..descendants]) {
            visited.try_reserve(1).map_err(|_| StarryError::NoMemory)?;
            if !visited.insert(node.identity()) {
                continue;
            }
            let control = node.control.nested(1);
            self.files
                .try_reserve(control.entries.len())
                .map_err(|_| StarryError::NoMemory)?;
            leaves
                .try_reserve(control.entries.len())
                .map_err(|_| StarryError::NoMemory)?;
            for watch in control.entries.values() {
                if watch.nested.is_none()
                    && leaves.insert(watch.key.1)
                    && let Some(file) = watch.file.upgrade()
                {
                    self.files.push(file);
                }
            }
        }
        Ok(())
    }
}

enum Action {
    Restore,
    Commit { done: bool },
}

impl Control {
    fn lookup(&self, fd: i32, file: &Arc<dyn FileLike>) -> StarryResult<WatchId> {
        let key = (fd, Arc::as_ptr(file).cast::<()>() as usize);
        self.keys.get(&key).copied().ok_or(StarryError::NotFound)
    }
}

impl EpollInner {
    fn identity(&self) -> usize {
        core::ptr::from_ref(self) as usize
    }

    fn remove(
        &self,
        control: &mut Control,
        id: WatchId,
        links: Option<&EpollLinks>,
    ) -> Option<(Watch, Option<Arc<EpollInner>>)> {
        let watch = control.entries.remove(&id)?;
        self.ready.remove(id);
        control.keys.remove(&watch.key);
        if let Some(links) = links {
            links.unlink(self.identity(), id);
        }
        let child = watch
            .nested
            .as_ref()
            .and_then(|link| detach_nested_link(self, link));
        Some((watch, child))
    }

    fn probe(&self, q: &mut Query<'_>, depth: u32, pins: &mut Pins) -> StarryResult<IoEvents> {
        self.ready.watch(q);
        let mut result = IoEvents::empty();
        self.scan(depth, 1, pins, |_| {
            result = IoEvents::IN | IoEvents::RDNORM;
            Ok(Action::Restore)
        })?;
        Ok(result)
    }

    fn scan(
        &self,
        depth: u32,
        max_events: usize,
        pins: &mut Pins,
        mut visit: impl FnMut(epoll_event) -> StarryResult<Action>,
    ) -> StarryResult<()> {
        let control = self.control.nested(depth);
        let mut next = self.ready.claim();
        if max_events > 1 && let Some(first) = &next {
            // The first file stays inline. The hint is bounded by both the
            // entry budget and the output size, never by the interest set.
            // If it doesn't fit, only the per-file reservation is mandatory.
            let extra = first.remaining().min(max_events - 1);
            let _ = pins.files.try_reserve_exact(extra);
        }
        while let Some(delivery) = next {
            let watch = &control.entries[&delivery.id()];
            let mask = watch.event.events | IoEvents::ALWAYS_POLL;
            let events = pins.revalidate(watch, mask, depth + 1)? & mask;
            if events.is_empty() {
                next = delivery.discard_next();
                continue;
            }
            let event = epoll_event {
                events: events.bits(),
                data: watch.event.user_data,
            };
            match visit(event)? {
                Action::Restore => break,
                Action::Commit { done: true } => {
                    delivery.commit();
                    break;
                }
                Action::Commit { done: false } => next = delivery.commit_next(),
            }
        }
        Ok(())
    }
}

impl Pins {
    fn revalidate(&mut self, watch: &Watch, mask: IoEvents, depth: u32) -> StarryResult<IoEvents> {
        // Reserve before upgrading. On failure no last reference can be
        // released under the control lock, even on the nested path.
        if self.first.is_some() {
            self.files.try_reserve(1).map_err(|_| StarryError::NoMemory)?;
        }
        let Some(file) = watch.file.upgrade() else {
            return Ok(IoEvents::empty());
        };
        let mut q = Query::probe(mask);
        if watch.nested.is_some() {
            // Child scans can consume the entire spare capacity.
            self.hold(file.clone());
            probe_file(file.as_ref(), &mut q, depth, self)
        } else {
            let events = file.poll_ready(&mut q);
            self.hold(file);
            Ok(events)
        }
    }

    fn hold(&mut self, file: Arc<dyn FileLike>) {
        if self.first.is_none() {
            self.first = Some(file);
        } else {
            self.files.push(file);
        }
    }
}

fn probe_file(
    file: &dyn FileLike,
    q: &mut Query<'_>,
    depth: u32,
    pins: &mut Pins,
) -> StarryResult<IoEvents> {
    if let Some(epoll) = file.downcast_ref::<Epoll>() {
        epoll.inner.probe(q, depth, pins)
    } else {
        Ok(file.poll_ready(q))
    }
}

impl Drop for EpollInner {
    fn drop(&mut self) {
        // No owner can upgrade us now. Reverse links may be concurrently
        // drained by a closing target; both sides remove by generation.
        for (id, watch) in core::mem::take(&mut self.control.get_mut().entries) {
            self.ready.remove(id);
            if let Some(file) = watch.file.upgrade()
                && let Some(links) = file.epoll_links()
            {
                links.unlink(self.identity(), id);
            }
            if let Some(link) = &watch.nested {
                // Our private children vector will be dropped in one pass.
                let _child = {
                    let _graph = lock_epoll_topology();
                    detach_parent_link(link)
                };
            }
        }
    }
}

impl Default for EpollLinks {
    fn default() -> Self {
        Self::new()
    }
}

impl core::fmt::Debug for EpollLinks {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("EpollLinks").finish_non_exhaustive()
    }
}

impl EpollLinks {
    pub const fn new() -> Self {
        Self {
            owners: OnceLock::new(),
        }
    }

    // ADD pins the target and holds the graph transaction. Publish the
    // reverse link in a single critical section, never across a file probe.
    fn link(&self, owner: &Arc<EpollInner>, id: WatchId) -> StarryResult<()> {
        let owners = self.owners.get_or_try_init(|| {
            Box::try_new(SleepLock::new(Owners::new())).map_err(|_| StarryError::NoMemory)
        })?;
        let mut owners = owners.lock();
        owners.try_reserve(1).map_err(|_| StarryError::NoMemory)?;
        owners.insert((owner.identity(), id), Arc::downgrade(owner));
        Ok(())
    }

    fn unlink(&self, owner: usize, id: WatchId) {
        if let Some(owners) = self.owners.get() {
            owners.lock().remove(&(owner, id));
        }
    }

    fn check_paths(
        &self,
        source: &Arc<EpollInner>,
        target: Option<&Arc<EpollInner>>,
        pins: &mut Vec<Arc<EpollInner>>,
    ) -> StarryResult<()> {
        let mut counts = [0; 5];
        if target.is_none() {
            source
                .topology
                .count_paths(source, target, pins, &mut counts, 0)?;
        }
        let Some(owners) = self.owners.get() else {
            return Ok(());
        };
        let owners = owners.lock();
        for owner in owners.values() {
            pins.try_reserve(1).map_err(|_| StarryError::NoMemory)?;
            if let Some(node) = owner.upgrade() {
                pins.push(node.clone());
                node.topology
                    .count_paths(source, target, pins, &mut counts, 0)?;
            }
        }
        Ok(())
    }
}

impl Drop for EpollLinks {
    fn drop(&mut self) {
        let Some(owners) = self.owners.get_mut() else {
            return;
        };
        for ((_, id), owner) in owners.get_mut().drain() {
            if let Some(owner) = owner.upgrade() {
                let _retired = {
                    let _graph = lock_epoll_topology();
                    let mut control = owner.control.lock();
                    owner.remove(&mut control, id, None)
                };
            }
        }
    }
}

// Charge the creator's real uid, not the task issuing a later ctl operation.
static CHARGES: SleepLock<Vec<(u32, usize)>> = SleepLock::new(Vec::new());

struct Charge(u32);

impl Charge {
    fn new(uid: u32) -> StarryResult<Self> {
        // Like Linux EP_ITEM_COST, budget one watch including its inline
        // subscription. The physical RAM map is fixed after boot; don't
        // walk it under graph and instance locks for every insertion.
        #[cfg(not(all(test, not(axtest))))]
        let limit = {
            static LIMIT: ax_lazyinit::LazyLock<usize> = ax_lazyinit::LazyLock::new(|| {
                ax_plat::mem::total_ram_size() / 25 / size_of::<Watch>()
            });
            *LIMIT
        };
        #[cfg(all(test, not(axtest)))]
        let limit = crate::task::NR_OPEN;
        if limit == 0 {
            return Err(StarryError::StorageFull);
        }
        let mut charges = CHARGES.lock();
        if let Some((_, count)) = charges.iter_mut().find(|(user, _)| *user == uid) {
            if *count >= limit {
                return Err(StarryError::StorageFull);
            }
            *count += 1;
        } else {
            charges.try_reserve(1).map_err(|_| StarryError::NoMemory)?;
            charges.push((uid, 1));
        }
        Ok(Self(uid))
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        let mut charges = CHARGES.lock();
        let index = charges
            .iter()
            .position(|(uid, _)| *uid == self.0)
            .expect("charged user");
        charges[index].1 -= 1;
        if charges[index].1 == 0 {
            charges.swap_remove(index);
        }
    }
}

#[cfg(all(test, not(axtest)))]
use std::sync::Mutex;
#[cfg(all(test, not(axtest)))]
pub(super) use std::sync::MutexGuard as SleepGuard;

#[cfg(not(all(test, not(axtest))))]
use crate::sync::Mutex;
#[cfg(not(all(test, not(axtest))))]
pub(super) use crate::sync::MutexGuard as SleepGuard;

pub(super) struct SleepLock<T>(Mutex<T>);

impl<T> SleepLock<T> {
    #[track_caller]
    pub(super) const fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }

    pub(super) fn lock(&self) -> SleepGuard<'_, T> {
        self.nested(0)
    }

    fn nested(&self, depth: u32) -> SleepGuard<'_, T> {
        #[cfg(not(all(test, not(axtest))))]
        {
            self.0.lock_nested(depth)
        }
        #[cfg(all(test, not(axtest)))]
        {
            let _ = depth;
            self.0.lock().expect("poisoned epoll mutex")
        }
    }

    fn get_mut(&mut self) -> &mut T {
        #[cfg(not(all(test, not(axtest))))]
        {
            self.0.get_mut()
        }
        #[cfg(all(test, not(axtest)))]
        {
            self.0.get_mut().expect("poisoned epoll mutex")
        }
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use alloc::{borrow::Cow, sync::Arc, vec::Vec};
    use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::Relaxed};
    use std::sync::Mutex;

    use axpoll::{IoEvents as E, Notify, Query, Readiness, Receipt, Role, Source, Subscription};

    use super::{Epoll, EpollEvent, EpollFlags, EpollLinks, FileLike};
    use crate::{StarryError, StarryResult};

    #[test]
    fn persistent_interest_only_probes_candidates_and_rejects_old_callbacks() {
        let ep = Epoll::new();
        let targets: Vec<_> = (0..65).map(|_| target()).collect();
        for (fd, (file, _)) in targets.iter().enumerate() {
            ep.add_file(
                fd as i32,
                file,
                event(E::IN, fd as u64),
                EpollFlags::EDGE_TRIGGER,
            )
            .unwrap();
        }
        let polls = || {
            targets
                .iter()
                .map(|(_, s)| s.polls.load(Relaxed))
                .sum::<usize>()
        };
        let (file, state) = &targets[42];
        let initial = polls();
        empty(&ep);
        empty(&ep);
        assert_eq!(polls(), initial);
        state.publish(E::IN);
        assert_eq!(polls(), initial, "notifications must not reenter a target");
        assert_eq!(take(&ep), (42, E::IN));
        empty(&ep);
        assert_eq!(polls(), initial + 1);

        let id = ep.inner.control.lock().lookup(42, file).unwrap();
        let delayed = ep.inner.ready.target(id);
        ep.modify_file(42, file, event(E::OUT, 77), EpollFlags::ONESHOT)
            .unwrap();
        state.publish(E::OUT);
        assert_eq!(take(&ep), (77, E::OUT));
        state.publish(E::OUT);
        empty(&ep);
        ep.modify_file(42, file, event(E::OUT, 78), EpollFlags::ONESHOT)
            .unwrap();
        assert_eq!(take(&ep), (78, E::OUT));
        assert!(targets.iter().all(|(_, s)| s.arms.load(Relaxed) == 1));

        ep.delete_file(42, file).unwrap();
        state.ready.store(0, Relaxed);
        ep.add_file(42, file, event(E::OUT, 79), EpollFlags::empty())
            .unwrap();
        state.ready.store(E::OUT.bits(), Relaxed);
        assert_eq!(delayed.notify(E::OUT, false), Receipt::Stale);
        empty(&ep);
        state.publish(E::OUT);
        assert_eq!(take(&ep), (79, E::OUT));
    }

    #[test]
    fn final_release_during_delivery_unlinks_all_aliases_after_unlock() {
        let ep = Epoll::new();
        let (file, state) = target();
        let alias = file.clone();
        for fd in [1, 2] {
            ep.add_file(fd, &file, event(E::IN, fd as u64), EpollFlags::empty())
                .unwrap();
        }
        drop(file);
        state.publish(E::HUP);
        // The first two LT commits append their candidates again. Spare
        // output capacity must not let either run twice in the same scan.
        let count = ep
            .wait_events_with(3, |index, item| {
                let data = item.data;
                assert_eq!(data, index as u64 + 1);
                Ok(())
            })
            .unwrap();
        assert_eq!(count, 2);
        assert_eq!(take(&ep), (1, E::HUP));
        let mut last = Some(alias);
        let count = ep
            .wait_events_with(1, |_, item| {
                let data = item.data;
                assert_eq!(data, 2, "LT must rotate behind unvisited aliases");
                drop(last.take());
                Ok(())
            })
            .unwrap();
        assert_eq!(count, 1);
        // Check before any further scan: lazy cleanup would hide this leak.
        assert!(ep.inner.ready.is_empty());
        assert!(ep.inner.control.lock().entries.is_empty());
        assert_eq!(state.source.notify(E::IN), 0);
    }

    #[test]
    fn nested_probes_preserve_child_edge_and_alias_graph_links() {
        let parent = Arc::new(Epoll::new());
        let child = Arc::new(Epoll::new());
        let child_file: Arc<dyn FileLike> = child.clone();
        let parent_file: Arc<dyn FileLike> = parent.clone();
        let (file, state) = target();
        child
            .add_file(1, &file, event(E::IN, 7), EpollFlags::EDGE_TRIGGER)
            .unwrap();
        for fd in [2, 3] {
            parent
                .add_file(
                    fd,
                    &child_file,
                    event(E::IN, fd as u64),
                    EpollFlags::empty(),
                )
                .unwrap();
        }
        parent.delete_file(2, &child_file).unwrap();
        let reverse = || child.add_file(4, &parent_file, event(E::IN, 4), EpollFlags::empty());
        assert!(matches!(reverse(), Err(StarryError::FilesystemLoop)));
        state.publish(E::IN);
        assert!(parent.readiness().contains(E::IN));
        assert_eq!(take(&parent), (3, E::IN));
        assert_eq!(take(&child), (7, E::IN));
        empty(&parent);
        parent.delete_file(3, &child_file).unwrap();
        reverse().unwrap();
    }

    #[test]
    fn queued_mod_preserves_fifo_without_retriggering_parent_edge() {
        let parent = Epoll::new();
        let child = Arc::new(Epoll::new());
        let child_file: Arc<dyn FileLike> = child.clone();
        let (file, state) = target();
        let (other, second) = target();
        child
            .add_file(1, &file, event(E::IN, 1), EpollFlags::empty())
            .unwrap();
        child
            .add_file(2, &other, event(E::IN, 2), EpollFlags::empty())
            .unwrap();
        parent
            .add_file(3, &child_file, event(E::IN, 3), EpollFlags::EDGE_TRIGGER)
            .unwrap();
        state.publish(E::IN);
        second.publish(E::IN);
        assert_eq!(take(&parent), (3, E::IN));
        child
            .modify_file(1, &file, event(E::IN | E::OUT, 4), EpollFlags::empty())
            .unwrap();
        empty(&parent);
        assert_eq!(take(&child), (4, E::IN));
        state.publish(E::OUT);
        assert_eq!(take(&parent), (3, E::IN));
        assert_eq!(take(&child), (2, E::IN));
        assert_eq!(take(&child), (4, E::OUT));
        drop(parent);
        assert!(!child.inner.topology.has_parents());
    }

    #[test]
    fn copy_failure_restores_fifo_and_an_edge_during_copy_survives_commit() {
        let ep = Epoll::new();
        let (file, state) = target();
        // Each ADD sees an empty snapshot but receives an edge before
        // activation. Revalidation must find the new state without a wake.
        state.notify_on_arm.store(true, Relaxed);
        for fd in 1..=3 {
            ep.add_file(fd, &file, event(E::IN, fd as u64), EpollFlags::EDGE_TRIGGER)
                .unwrap();
        }
        state.ready.store(E::IN.bits(), Relaxed);
        let fail = ep.wait_events_with(3, |_, _| Err(StarryError::BadAddress));
        assert!(matches!(fail, Err(StarryError::BadAddress)));
        let count = ep
            .wait_events_with(3, |index, item| {
                let data = item.data;
                if index == 0 {
                    assert_eq!(data, 1);
                    // The producer runs after claim, before commit, with no timing race.
                    std::thread::scope(|scope| {
                        scope.spawn(|| state.publish(E::IN)).join().unwrap();
                    });
                    Ok(())
                } else {
                    assert_eq!(data, 2);
                    Err(StarryError::BadAddress)
                }
            })
            .unwrap();
        assert_eq!(count, 1);
        for expected in [2, 3, 1] {
            assert_eq!(take(&ep), (expected, E::IN));
        }
        empty(&ep);
    }

    #[test]
    fn source_dispatch_honors_cancellation_and_excludes_reentrant_additions() {
        let source = Arc::new(Source::new());
        let edits = Arc::new(Mutex::new(Vec::<Subscription>::new()));
        let new_hits = Arc::new(Hits::default());
        let edit = {
            let source = Arc::downgrade(&source);
            let edits = edits.clone();
            let new_hits = new_hits.clone();
            Callback(move || {
                let mut edits = edits.lock().unwrap();
                // Cancel both collected and not-yet-collected entries,
                // including the cursor's continuation, then reuse a slot.
                edits.clear();
                edits.push(
                    source
                        .upgrade()
                        .unwrap()
                        .subscribe(E::IN, Role::Shared, new_hits.clone())
                        .unwrap(),
                );
                Receipt::Delivered
            })
        };
        let first = source
            .subscribe(E::IN, Role::Shared, Arc::new(edit))
            .unwrap();
        let cancelled = Arc::new(Hits::default());
        for _ in 0..32 {
            let sub = source
                .subscribe(E::IN, Role::Shared, cancelled.clone())
                .unwrap();
            edits.lock().unwrap().push(sub);
        }
        let live: Vec<_> = (0..80)
            .map(|_| {
                source
                    .subscribe(E::IN, Role::Shared, Arc::new(Hits::default()))
                    .unwrap()
            })
            .collect();
        assert_eq!(source.notify(E::IN), 81);
        assert!(live.iter().all(Subscription::was_notified));
        assert_eq!(cancelled.0.load(Relaxed), 0);
        assert_eq!(new_hits.0.load(Relaxed), 0);
        drop(first);
        assert_eq!(source.notify(E::IN), 81);
        assert_eq!(new_hits.0.load(Relaxed), 1);
    }

    #[test]
    fn independent_role_budgets_charge_only_delivery_and_terminal_broadcast_reaches_all() {
        let source = Source::new();
        let mut leases = Vec::new();
        let channels = E::IN | E::HUP;
        let shared = Arc::new(Hits::default());
        let observers = Arc::new(Hits::default());
        let consumers = Arc::new(Hits::default());
        let stale = source
            .subscribe(channels, Role::Consumer, Arc::new(Callback(|| Receipt::Stale)))
            .unwrap();
        for (role, hits) in [
            (Role::Shared, &shared),
            (Role::ExclusiveObserver, &observers),
            (Role::Consumer, &consumers),
        ] {
            let skip = Arc::new(Callback(|| Receipt::Skipped));
            leases.push(source.subscribe(channels, role, skip).unwrap());
            for _ in 0..3 {
                leases.push(source.subscribe(channels, role, hits.clone()).unwrap());
            }
        }
        let totals = || {
            [
                shared.0.load(Relaxed),
                observers.0.load(Relaxed),
                consumers.0.load(Relaxed),
            ]
        };
        assert_eq!(source.notify(E::IN), 5);
        assert!(!stale.was_notified());
        assert_eq!(totals(), [3, 1, 1]);
        assert_eq!(source.notify_all(E::HUP), 8);
        assert_eq!(totals(), [6, 4, 3]);
        assert_eq!(source.notify(E::IN), 4);
        assert_eq!(totals(), [9, 5, 3]);
        drop(leases);
        assert_eq!(source.notify_all(E::HUP), 0);
    }

    #[test]
    fn temporary_scan_prefers_a_result_to_a_failed_subscription() {
        use core::{
            pin::pin,
            task::{Context, Poll, Waker},
        };

        // A descriptor reports readiness only during the registration pass.
        // A later probe cannot recreate that result.
        for ready in [true, false] {
            let future = axpoll::wait_for_ready(E::IN, |q| {
                if q.is_registering() {
                    q.fail_allocation();
                    if ready {
                        q.stop_registering();
                        return Poll::Ready(1);
                    }
                }
                Poll::Pending
            });
            let mut cx = Context::from_waker(Waker::noop());
            let expected = if ready { Ok(1) } else { Err(axpoll::ArmError) };
            assert_eq!(pin!(future).as_mut().poll(&mut cx), Poll::Ready(expected));
        }
    }

    #[test]
    fn selection_and_withdrawal_are_ordered_per_wait_attempt() {
        use core::{
            pin::pin,
            task::{Context, Waker},
        };

        let ep = Epoll::new();
        let (file, state) = target();
        ep.add_file(2, &file, event(E::IN, 7), EpollFlags::EDGE_TRIGGER)
            .unwrap();
        let mut cx = Context::from_waker(Waker::noop());
        let mut expired = ep.waiter();
        let mut selected = ep.waiter();
        let mut next = ep.waiter();
        for wait in [&mut expired, &mut selected, &mut next] {
            assert!(pin!(wait.wait()).as_mut().poll(&mut cx).is_pending());
        }
        assert!(!expired.withdraw());
        state.publish(E::IN);
        // The wake has won, even though the selected future was not repolled.
        assert!(selected.withdraw());
        // Pause a non-consuming probe before it restores the only candidate.
        let probe = ep.inner.ready.claim().unwrap();
        assert!(ep.has_candidates());
        let mut arriving = ep.waiter();
        for wait in [&mut next, &mut arriving] {
            assert!(matches!(
                pin!(wait.wait()).as_mut().poll(&mut cx),
                core::task::Poll::Ready(Ok(()))
            ));
        }
        drop(probe);
        assert!(!next.withdraw());
        assert_eq!(take(&ep), (7, E::IN));
        assert!(!ep.has_candidates());
    }

    #[test]
    fn failed_mod_keeps_old_mask_and_success_captures_a_racing_edge() {
        let queue = axpoll::mux::ReadyQueue::new();
        let id = queue.insert(E::IN, true, false).unwrap();
        queue.activate(id, E::empty());
        let endpoint = queue.target(id);
        let failed = queue.modify(id, E::OUT, false, true, || {
            endpoint.notify(E::IN, false);
            Err(StarryError::NoMemory)
        });
        assert!(matches!(failed, Err(StarryError::NoMemory)));
        queue.claim().unwrap().commit();
        endpoint.notify(E::OUT, false);
        assert!(queue.is_empty());
        let ready = queue
            .modify(id, E::OUT, true, false, || {
                endpoint.notify(E::OUT, false);
                Ok::<_, StarryError>(E::empty())
            })
            .unwrap();
        queue.activate(id, ready);
        assert_eq!(queue.claim().unwrap().id(), id);

        // While queued, a new-mask-only notification must reach the parent
        // at activation; an old-mask hit already reached it during the probe.
        let hits = Arc::new(Hits::default());
        let mut leases = axpoll::Subscriptions::default();
        let mut query = Query::observe(E::IN, Role::Shared, true, hits.clone(), &mut leases);
        queue.watch(&mut query);
        query.finish().unwrap();
        for expected in [1, 2] {
            let ready = queue
                .modify(id, E::IN, true, false, || {
                    endpoint.notify(E::IN, false);
                    Ok::<_, StarryError>(E::empty())
                })
                .unwrap();
            queue.activate(id, ready);
            assert_eq!(hits.0.load(Relaxed), expected);
        }
    }

    fn target() -> (Arc<dyn FileLike>, Arc<State>) {
        let state = Arc::new(State::default());
        let file = Arc::new(Target {
            links: EpollLinks::new(),
            state: state.clone(),
        });
        (file, state)
    }

    fn event(events: E, user_data: u64) -> EpollEvent {
        EpollEvent { events, user_data }
    }

    fn empty(ep: &Epoll) {
        let result = ep.wait_events_with(1, |_, _| panic!("unexpected event"));
        assert!(matches!(result, Err(StarryError::WouldBlock)));
    }

    fn take(ep: &Epoll) -> (u64, E) {
        let mut result = None;
        let count = ep
            .wait_events_with(1, |_, item| {
                result = Some((item.data, E::from_bits_retain(item.events)));
                Ok(())
            })
            .unwrap();
        assert_eq!(count, 1);
        result.unwrap()
    }

    struct Target {
        links: EpollLinks,
        state: Arc<State>,
    }

    #[derive(Default)]
    struct State {
        source: Source,
        ready: AtomicU32,
        notify_on_arm: AtomicBool,
        polls: AtomicUsize,
        arms: AtomicUsize,
    }

    impl State {
        fn publish(&self, events: E) {
            self.ready.store(events.bits(), Relaxed);
            self.source.notify(events);
        }
    }

    impl Readiness for Target {
        fn poll_ready(&self, q: &mut Query<'_>) -> E {
            self.state.polls.fetch_add(1, Relaxed);
            if q.is_registering() {
                self.state.arms.fetch_add(1, Relaxed);
            }
            q.watch(&self.state.source, E::IN | E::OUT | E::ERR | E::HUP);
            if q.is_registering() && self.state.notify_on_arm.load(Relaxed) {
                self.state.source.notify(E::IN);
            }
            E::from_bits_retain(self.state.ready.load(Relaxed))
        }
    }

    impl FileLike for Target {
        fn epoll_links(&self) -> Option<&EpollLinks> {
            Some(&self.links)
        }

        fn validate_write_access(&self) -> StarryResult {
            Err(StarryError::InvalidInput)
        }

        fn path(&self) -> Cow<'_, str> {
            Cow::Borrowed("readiness-model")
        }
    }

    #[derive(Default)]
    struct Hits(AtomicUsize);

    impl Notify for Hits {
        fn notify(&self, _: E, _: bool) -> Receipt {
            self.0.fetch_add(1, Relaxed);
            Receipt::Delivered
        }
    }

    struct Callback<F>(F);

    impl<F: Fn() -> Receipt + Send + Sync> Notify for Callback<F> {
        fn notify(&self, _: E, _: bool) -> Receipt {
            (self.0)()
        }
    }
}
