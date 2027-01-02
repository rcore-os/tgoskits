//! Transactional topology tracking for nested epoll instances.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};

use hashbrown::HashMap;

use super::epoll::{EpollInner, SleepGuard, SleepLock};
use crate::{StarryError, StarryResult};

const MAX_NESTED_EPOLL_EDGES: usize = 4;

static EPOLL_TOPOLOGY_LOCK: SleepLock<()> = SleepLock::new(());
static NEXT_EPOLL_EDGE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Eq, PartialEq)]
struct EpollEdgeId(u64);

#[derive(Clone)]
pub(super) struct EpollTopologyLink {
    id: EpollEdgeId,
    node: alloc::sync::Weak<EpollInner>,
}

pub(super) struct EpollTopology {
    parents: SleepLock<Vec<EpollTopologyLink>>,
    children: SleepLock<Vec<EpollTopologyLink>>,
}

#[derive(Clone, Copy)]
enum TopologyDirection {
    Parents,
    Children,
}

struct TopologyScan {
    max_depth: usize,
    reached_target: bool,
}

pub(super) fn lock_epoll_topology() -> SleepGuard<'static, ()> {
    EPOLL_TOPOLOGY_LOCK.lock()
}

/// Validate a prospective link while the caller holds the topology mutex.
///
/// Every node upgraded while scanning is kept in `scanned`, also on error.
/// The caller must drop it after releasing the topology mutex: a node may be
/// the last reference to an epoll closed concurrently, whose destructor can
/// sleep.
pub(super) fn prepare_nested_link(
    source: &Arc<EpollInner>,
    target: &Arc<EpollInner>,
    scanned: &mut Vec<Arc<EpollInner>>,
) -> StarryResult<(EpollTopologyLink, usize)> {
    if Arc::ptr_eq(source, target) {
        return Err(StarryError::InvalidInput);
    }

    let downstream =
        scan_epoll_topology(target, TopologyDirection::Children, Some(source), scanned)?;
    if downstream.reached_target {
        return Err(StarryError::FilesystemLoop);
    }
    let descendants = scanned.len();
    let upstream = scan_epoll_topology(source, TopologyDirection::Parents, None, scanned)?;
    if upstream.max_depth + 1 + downstream.max_depth > MAX_NESTED_EPOLL_EDGES {
        return Err(StarryError::FilesystemLoop);
    }

    let edge_id = NEXT_EPOLL_EDGE_ID
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map(EpollEdgeId)
        .map_err(|_| StarryError::NoMemory)?;
    Ok((
        EpollTopologyLink {
            id: edge_id,
            node: Arc::downgrade(target),
        },
        descendants,
    ))
}

/// Reserve both topology vectors before committing a new link.
pub(super) fn reserve_nested_link(
    source: &Arc<EpollInner>,
    target: &Arc<EpollInner>,
) -> StarryResult<()> {
    source
        .topology
        .children
        .lock()
        .try_reserve(1)
        .map_err(|_| StarryError::NoMemory)?;
    target
        .topology
        .parents
        .lock()
        .try_reserve(1)
        .map_err(|_| StarryError::NoMemory)?;
    Ok(())
}

/// Commit both directions after all fallible preparation has completed.
pub(super) fn commit_nested_link(
    source: &Arc<EpollInner>,
    target: &Arc<EpollInner>,
    link: &EpollTopologyLink,
) {
    source.topology.children.lock().push(link.clone());
    target.topology.parents.lock().push(EpollTopologyLink {
        id: link.id,
        node: Arc::downgrade(source),
    });
}

/// Remove both directions while the caller holds the topology mutex.
///
/// Returns the child node upgraded from the link. The caller must drop it
/// after releasing the topology mutex: it may be the last reference to the
/// child epoll, whose destructor can sleep.
pub(super) fn detach_nested_link(
    source: &EpollInner,
    link: &EpollTopologyLink,
) -> Option<Arc<EpollInner>> {
    source
        .topology
        .children
        .lock()
        .retain(|child| child.id != link.id);
    detach_parent_link(link)
}

/// Remove only the reverse edge under the topology mutex. Keep the returned
/// child alive until after unlocking, including during parent destruction.
pub(super) fn detach_parent_link(link: &EpollTopologyLink) -> Option<Arc<EpollInner>> {
    let child = link.node.upgrade()?;
    child
        .topology
        .parents
        .lock()
        .retain(|parent| parent.id != link.id);
    Some(child)
}

fn scan_epoll_topology(
    start: &Arc<EpollInner>,
    direction: TopologyDirection,
    target: Option<&Arc<EpollInner>>,
    scanned: &mut Vec<Arc<EpollInner>>,
) -> StarryResult<TopologyScan> {
    let mut pending = Vec::new();
    let mut visited_depths = HashMap::new();
    push_topology_item(&mut pending, (Arc::clone(start), 0))?;
    visited_depths
        .try_reserve(1)
        .map_err(|_| StarryError::NoMemory)?;
    visited_depths.insert(Arc::as_ptr(start), 0);

    let mut max_depth = 0;
    while let Some((node, depth)) = pending.pop() {
        max_depth = max_depth.max(depth);
        let links = node.topology.snapshot_links(direction)?;
        scanned
            .try_reserve(links.len())
            .map_err(|_| StarryError::NoMemory)?;
        for link in links {
            let Some(next) = link.node.upgrade() else {
                continue;
            };
            scanned.push(Arc::clone(&next));
            let next_depth = depth + 1;
            if next_depth > MAX_NESTED_EPOLL_EDGES {
                return Err(StarryError::FilesystemLoop);
            }
            if target.is_some_and(|target| Arc::ptr_eq(&next, target)) {
                return Ok(TopologyScan {
                    max_depth: next_depth,
                    reached_target: true,
                });
            }

            let next_ptr = Arc::as_ptr(&next);
            if let Some(seen_depth) = visited_depths.get_mut(&next_ptr) {
                if *seen_depth >= next_depth {
                    continue;
                }
                *seen_depth = next_depth;
            } else {
                visited_depths
                    .try_reserve(1)
                    .map_err(|_| StarryError::NoMemory)?;
                visited_depths.insert(next_ptr, next_depth);
            }
            push_topology_item(&mut pending, (next, next_depth))?;
        }
    }

    Ok(TopologyScan {
        max_depth,
        reached_target: false,
    })
}

impl Default for EpollTopology {
    fn default() -> Self {
        Self {
            parents: SleepLock::new(Vec::new()),
            children: SleepLock::new(Vec::new()),
        }
    }
}

impl EpollTopology {
    pub(super) fn has_parents(&self) -> bool {
        !self.parents.lock().is_empty()
    }

    /// Count distinct wakeup paths, including duplicate fds. Linux leaves
    /// direct watches unlimited; longer paths have progressively lower caps.
    pub(super) fn count_paths(
        &self,
        source: &Arc<EpollInner>,
        target: Option<&Arc<EpollInner>>,
        pins: &mut Vec<Arc<EpollInner>>,
        counts: &mut [usize; 5],
        depth: usize,
    ) -> StarryResult<()> {
        const LIMITS: [usize; 5] = [usize::MAX, 500, 100, 50, 10];
        if depth > MAX_NESTED_EPOLL_EDGES {
            return Err(StarryError::InvalidInput);
        }
        let mut terminal = true;
        if target.is_some_and(|child| core::ptr::eq(self, &child.topology)) {
            terminal = false;
            source
                .topology
                .count_paths(source, target, pins, counts, depth + 1)?;
        }
        for link in self.snapshot_links(TopologyDirection::Parents)? {
            pins.try_reserve(1).map_err(|_| StarryError::NoMemory)?;
            if let Some(parent) = link.node.upgrade() {
                terminal = false;
                pins.push(parent.clone());
                parent
                    .topology
                    .count_paths(source, target, pins, counts, depth + 1)?;
            }
        }
        if terminal {
            counts[depth] += 1;
            if counts[depth] > LIMITS[depth] {
                return Err(StarryError::InvalidInput);
            }
        }
        Ok(())
    }

    fn snapshot_links(&self, direction: TopologyDirection) -> StarryResult<Vec<EpollTopologyLink>> {
        let links = match direction {
            TopologyDirection::Parents => &self.parents,
            TopologyDirection::Children => &self.children,
        };

        let links = links.lock();
        let mut snapshot = Vec::new();
        snapshot
            .try_reserve(links.len())
            .map_err(|_| StarryError::NoMemory)?;
        snapshot.extend(links.iter().cloned());
        Ok(snapshot)
    }
}

fn push_topology_item<T>(items: &mut Vec<T>, item: T) -> StarryResult<()> {
    items.try_reserve(1).map_err(|_| StarryError::NoMemory)?;
    items.push(item);
    Ok(())
}
