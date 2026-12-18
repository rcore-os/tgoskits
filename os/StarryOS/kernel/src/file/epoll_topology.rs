//! Transactional topology tracking for nested epoll instances.

// RV32 没有 64 位原子指令；`fallback` 后端保持同一 API 与语义。
use portable_atomic::{AtomicU64};
use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{ Ordering};

use super::epoll::EpollInner;
use crate::{
    StarryError, StarryResult,
    sync::{RawSpinLock, RawSpinLockGuard},
};

const MAX_NESTED_EPOLL_EDGES: usize = 4;

static EPOLL_TOPOLOGY_LOCK: RawSpinLock<()> = RawSpinLock::new(());
static NEXT_EPOLL_EDGE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Eq, PartialEq)]
struct EpollEdgeId(u64);

#[derive(Clone)]
pub(super) struct EpollTopologyLink {
    id: EpollEdgeId,
    node: alloc::sync::Weak<EpollInner>,
}

#[derive(Default)]
pub(super) struct EpollTopology {
    parents: RawSpinLock<Vec<EpollTopologyLink>>,
    children: RawSpinLock<Vec<EpollTopologyLink>>,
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

pub(super) fn lock_epoll_topology() -> RawSpinLockGuard<'static, ()> {
    EPOLL_TOPOLOGY_LOCK.lock()
}

/// Reports whether the global topology lock is currently held.
///
/// This is an axtest-only diagnostic snapshot with no synchronization
/// guarantees; the nested-child regression test uses it to observe the
/// execution context of an epoll destructor.
#[cfg(all(test, axtest))]
pub(super) fn epoll_topology_lock_is_held_for_test() -> bool {
    EPOLL_TOPOLOGY_LOCK.is_locked()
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
) -> StarryResult<EpollTopologyLink> {
    if Arc::ptr_eq(source, target) {
        return Err(StarryError::InvalidInput);
    }

    let downstream =
        scan_epoll_topology(target, TopologyDirection::Children, Some(source), scanned)?;
    if downstream.reached_target {
        return Err(StarryError::FilesystemLoop);
    }
    let upstream = scan_epoll_topology(source, TopologyDirection::Parents, None, scanned)?;
    if upstream.max_depth + 1 + downstream.max_depth > MAX_NESTED_EPOLL_EDGES {
        return Err(StarryError::FilesystemLoop);
    }

    let edge_id = crate::sync::try_update_u64(
        &NEXT_EPOLL_EDGE_ID,
        Ordering::Relaxed,
        Ordering::Relaxed,
        |id| id.checked_add(1),
    )
    .map(EpollEdgeId)
    .map_err(|_| StarryError::NoMemory)?;
    Ok(EpollTopologyLink {
        id: edge_id,
        node: Arc::downgrade(target),
    })
}

/// Reserve both topology vectors before committing a new link.
pub(super) fn reserve_nested_link(
    source: &Arc<EpollInner>,
    target: &Arc<EpollInner>,
) -> StarryResult<()> {
    source
        .topology
        .children
        .lock_irqsave()
        .try_reserve(1)
        .map_err(|_| StarryError::NoMemory)?;
    target
        .topology
        .parents
        .lock_irqsave()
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
    source.topology.children.lock_irqsave().push(link.clone());
    target
        .topology
        .parents
        .lock_irqsave()
        .push(EpollTopologyLink {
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
        .lock_irqsave()
        .retain(|child| child.id != link.id);
    let child = link.node.upgrade()?;
    // Axtest-only observation point: releasing the parked reference here
    // makes this upgraded reference the last one, exactly as a concurrent
    // close of the child epoll fd completing at this point would.
    #[cfg(all(test, axtest))]
    super::epoll_axtest::release_nested_child_last_ref_for_test(&child);
    child
        .topology
        .parents
        .lock_irqsave()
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
    let mut visited_depths = Vec::new();
    push_topology_item(&mut pending, (Arc::clone(start), 0))?;
    push_topology_item(&mut visited_depths, (Arc::as_ptr(start), 0))?;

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
            // Axtest-only observation point: releasing the parked reference
            // here makes this upgraded reference the last one, exactly as a
            // concurrent close of the scanned epoll fd completing at this
            // point would.
            #[cfg(all(test, axtest))]
            super::epoll_axtest::release_nested_child_last_ref_for_test(&next);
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
            if let Some((_, seen_depth)) = visited_depths
                .iter_mut()
                .find(|(node_ptr, _)| *node_ptr == next_ptr)
            {
                if *seen_depth >= next_depth {
                    continue;
                }
                *seen_depth = next_depth;
            } else {
                push_topology_item(&mut visited_depths, (next_ptr, next_depth))?;
            }
            push_topology_item(&mut pending, (next, next_depth))?;
        }
    }

    Ok(TopologyScan {
        max_depth,
        reached_target: false,
    })
}

impl EpollTopology {
    fn snapshot_links(&self, direction: TopologyDirection) -> StarryResult<Vec<EpollTopologyLink>> {
        let links = match direction {
            TopologyDirection::Parents => &self.parents,
            TopologyDirection::Children => &self.children,
        };

        loop {
            let len = links.lock_irqsave().len();
            let mut snapshot = Vec::new();
            snapshot
                .try_reserve(len)
                .map_err(|_| StarryError::NoMemory)?;

            let mut links = links.lock_irqsave();
            links.retain(|link| link.node.strong_count() != 0);
            if links.len() > snapshot.capacity() {
                continue;
            }
            snapshot.extend(links.iter().cloned());
            return Ok(snapshot);
        }
    }
}

fn push_topology_item<T>(items: &mut Vec<T>, item: T) -> StarryResult<()> {
    items.try_reserve(1).map_err(|_| StarryError::NoMemory)?;
    items.push(item);
    Ok(())
}
