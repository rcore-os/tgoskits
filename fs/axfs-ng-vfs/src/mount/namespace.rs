use alloc::{
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::sync::atomic::Ordering;

use ax_sync::MutexGuard;

use super::{Location, Mountpoint, PinnedLocation};
use crate::{RawSpinLock, VfsDomain, VfsResult};

/// Namespace identifier, unique within its VFS domain.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct NamespaceId(u64);

impl NamespaceId {
    /// Returns the identifier for reporting at the OS boundary.
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Receives mount table changes after the VFS releases its topology lock.
pub trait MountEventObserver: Send + Sync {
    fn mount_changed(&self);
}

/// A topology mutation and the namespaces that can observe its changes.
pub(super) struct TopologyUpdate<'a> {
    lock: Option<MutexGuard<'a, ()>>,
    changed: Vec<Arc<MountNamespace>>,
}

impl<'a> TopologyUpdate<'a> {
    pub(super) fn new(domain: &'a VfsDomain) -> Self {
        Self {
            lock: Some(domain.topology.lock()),
            changed: Vec::new(),
        }
    }

    pub(super) fn changed_at(&mut self, mount: &Mountpoint) {
        let mut parent = mount.location();
        let mut anchor = None;
        while let Some(location) = parent {
            parent = location.mountpoint().location();
            anchor = Some(location);
        }
        let root = anchor
            .as_ref()
            .map_or(mount, |path| path.mountpoint().as_ref());
        let mut namespaces = root.namespaces.lock();
        namespaces.retain(|weak| {
            let Some(namespace) = weak.upgrade() else {
                return false;
            };
            self.changed_namespace(namespace);
            true
        });
    }

    pub(super) fn changed_namespace(&mut self, namespace: Arc<MountNamespace>) {
        if !self
            .changed
            .iter()
            .any(|existing| Arc::ptr_eq(existing, &namespace))
        {
            self.changed.push(namespace);
        }
    }
}

impl Drop for TopologyUpdate<'_> {
    fn drop(&mut self) {
        drop(self.lock.take());
        for namespace in &self.changed {
            namespace.notify();
        }
    }
}

/// OS-owned user namespace reference; None denotes the initial user namespace.
pub type MountNamespaceOwner = Option<Arc<dyn core::any::Any + Send + Sync>>;

/// Owns one namespace-local mount tree.
pub struct MountNamespace {
    owner: MountNamespaceOwner,
    id: NamespaceId,
    root_mount: RawSpinLock<Arc<Mountpoint>>,
    observers: RawSpinLock<Vec<Weak<dyn MountEventObserver>>>,
}

impl MountNamespace {
    fn new(root_mount: Arc<Mountpoint>, owner: MountNamespaceOwner) -> Arc<Self> {
        let id = root_mount
            .domain()
            .next_namespace_id
            .fetch_add(1, Ordering::Relaxed);
        let namespace = Arc::new(Self {
            owner,
            id: NamespaceId(id),
            root_mount: RawSpinLock::new(root_mount.clone()),
            observers: RawSpinLock::new(Vec::new()),
        });
        let mut namespaces = root_mount.namespaces.lock();
        namespaces.retain(|ns| ns.strong_count() != 0);
        namespaces.push(Arc::downgrade(&namespace));
        namespace
    }

    /// Creates a namespace anchored at the root of the location's mount tree.
    pub fn from_location(location: &Location) -> Arc<Self> {
        let mut anchor = location.mountpoint().clone();
        let _topology = location.mountpoint().domain().topology.lock();
        while let Some(parent) = anchor.location() {
            anchor = parent.mountpoint().clone();
        }
        Self::new(anchor, None)
    }

    pub fn id(&self) -> NamespaceId {
        self.id
    }

    pub fn root_mount(&self) -> Arc<Mountpoint> {
        self.root_mount.lock().clone()
    }

    pub(super) fn set_root(&self, mount: Arc<Mountpoint>) {
        *self.root_mount.lock() = mount;
    }

    /// Registers an observer for the lifetime of its strong reference.
    pub fn observe(&self, observer: &Arc<dyn MountEventObserver>) {
        let mut observers = self.observers.lock();
        observers.retain(|observer| observer.strong_count() != 0);
        observers.push(Arc::downgrade(observer));
    }

    fn notify(&self) {
        let observers: Vec<_> = self
            .observers
            .lock()
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        for observer in observers {
            observer.mount_changed();
        }
    }

    /// Pins the visible root while excluding a concurrent mount tree change.
    pub fn pin_root(&self) -> VfsResult<PinnedLocation> {
        let root = self.root_mount();
        let _topology = root.domain().topology.lock();
        PinnedLocation::new_locked(self.root_mount().root_location().resolve_mountpoint())
    }

    /// Walks the mount tree with the namespace's root as its anchor.
    pub fn walk_tree(&self) -> Vec<(u64, u64, Arc<Mountpoint>)> {
        self.root_mount().walk_tree()
    }

    /// Gives a new namespace its own mount tree within this VFS domain.
    pub fn clone_namespace(&self) -> Arc<Self> {
        let root = self.root_mount();
        let _topology = root.domain().topology.lock();
        let (root, _) = self.root_mount().clone_tree_locked(false);
        root.domain().topology_changed();
        Self::new(root, self.owner.clone())
    }

    /// Clones a namespace and rebinds the supplied paths to their corresponding
    /// mounts. A path on a detached mount keeps its original mount.
    pub fn clone_with_locations(
        &self,
        locations: &mut [&mut PinnedLocation],
    ) -> VfsResult<Arc<Self>> {
        self.clone_with_locations_for_owner(locations, self.owner.clone())
    }

    /// The initial owner is represented by None. Copies for a new owner retain
    /// the restrictions of inherited mounts before the new tree is published.
    pub fn clone_with_locations_for_owner(
        &self,
        locations: &mut [&mut PinnedLocation],
        owner: MountNamespaceOwner,
    ) -> VfsResult<Arc<Self>> {
        let domain_root = self.root_mount();
        let domain = domain_root.domain();
        let _topology = domain.topology.lock();
        let same_owner = self.has_owner(&owner);
        let (root, mounts) = self.root_mount().clone_tree_locked(!same_owner);
        if !same_owner {
            for (_, copy) in &mounts {
                copy.lock_inherited_options(!Arc::ptr_eq(copy, &root));
            }
        }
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
        Ok(Self::new(root, owner))
    }

    /// The owning user namespace supplied by the OS, or None for the initial owner.
    pub fn owner(&self) -> MountNamespaceOwner {
        self.owner.clone()
    }

    pub(super) fn has_owner(&self, owner: &MountNamespaceOwner) -> bool {
        match (&self.owner, owner) {
            (None, None) => true,
            (Some(left), Some(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }

    /// Reports whether a mount is reachable from this namespace's root.
    pub fn contains_mountpoint(&self, mountpoint: &Arc<Mountpoint>) -> bool {
        let mut stack = vec![self.root_mount()];
        while let Some(current) = stack.pop() {
            if Arc::ptr_eq(&current, mountpoint) {
                return true;
            }
            stack.extend(current.children());
        }
        false
    }
}

impl Drop for MountNamespace {
    fn drop(&mut self) {
        let mut root = self.root_mount.get_mut().clone();
        let domain = root.domain().clone();
        let topology = domain.topology.lock();
        // A concurrent pivot may have moved the anchor after the final namespace
        // handle expired and could no longer be upgraded by the pivot.
        while let Some(parent) = root.location() {
            root = parent.mountpoint().clone();
        }
        let mut namespaces = root.namespaces.lock();
        namespaces.retain(|weak| weak.strong_count() != 0);
        if namespaces.is_empty() {
            drop(namespaces);
            root.dismantle_tree(topology);
        }
    }
}

impl core::fmt::Debug for MountNamespace {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("MountNamespace")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}
