use alloc::{sync::Arc, vec, vec::Vec};
use core::sync::atomic::Ordering;

use super::{Location, Mountpoint, PinnedLocation};
use crate::VfsResult;

/// Namespace identifier, unique within its VFS domain.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct NamespaceId(u64);

impl NamespaceId {
    /// Returns the identifier for reporting at the OS boundary.
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Owns one namespace-local mount tree.
#[derive(Debug)]
pub struct MountNamespace {
    id: NamespaceId,
    root_mount: Arc<Mountpoint>,
}

impl MountNamespace {
    fn new(root_mount: Arc<Mountpoint>) -> Arc<Self> {
        let id = root_mount
            .domain()
            .next_namespace_id
            .fetch_add(1, Ordering::Relaxed);
        Arc::new(Self {
            id: NamespaceId(id),
            root_mount,
        })
    }

    /// Creates a namespace anchored at the root of the location's mount tree.
    pub fn from_location(location: &Location) -> Arc<Self> {
        let mut anchor = location.mountpoint().clone();
        let _topology = location.mountpoint().domain().topology.lock();
        while let Some(parent) = anchor.location() {
            anchor = parent.mountpoint().clone();
        }
        Self::new(anchor)
    }

    pub fn id(&self) -> NamespaceId {
        self.id
    }

    pub fn root_mount(&self) -> &Arc<Mountpoint> {
        &self.root_mount
    }

    /// Pins the visible root while excluding a concurrent mount tree change.
    pub fn pin_root(&self) -> VfsResult<PinnedLocation> {
        let _topology = self.root_mount.domain().topology.lock();
        PinnedLocation::new_locked(self.root_mount.root_location().resolve_mountpoint())
    }

    /// Walks the mount tree with the namespace's root as its anchor.
    pub fn walk_tree(&self) -> Vec<(u64, u64, Arc<Mountpoint>)> {
        self.root_mount.walk_tree()
    }

    /// Gives a new namespace its own mount tree within this VFS domain.
    pub fn clone_namespace(&self) -> Arc<Self> {
        Self::new(self.root_mount.clone_tree())
    }

    /// Clones a namespace and rebinds the supplied paths to their corresponding
    /// mounts. A path on a detached mount keeps its original mount.
    pub fn clone_with_locations(
        &self,
        locations: &mut [&mut PinnedLocation],
    ) -> VfsResult<Arc<Self>> {
        let domain = self.root_mount.domain();
        let _topology = domain.topology.lock();
        let (root, mounts) = self.root_mount.clone_tree_locked();
        for location in locations {
            if let Some((_, copy)) = mounts
                .iter()
                .find(|(source, _)| Arc::ptr_eq(source, location.mountpoint()))
            {
                **location = PinnedLocation::new_locked(Location::new(
                    copy.clone(),
                    location.entry().clone(),
                ))?;
            }
        }
        domain.topology_changed();
        Ok(Self::new(root))
    }

    /// Reports whether a mount is reachable from this namespace's root.
    pub fn contains_mountpoint(&self, mountpoint: &Arc<Mountpoint>) -> bool {
        let mut stack = vec![self.root_mount.clone()];
        while let Some(current) = stack.pop() {
            if Arc::ptr_eq(&current, mountpoint) {
                return true;
            }
            stack.extend(current.children());
        }
        false
    }
}
