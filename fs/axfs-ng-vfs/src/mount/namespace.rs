use alloc::{
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::{any::Any, sync::atomic::Ordering};

use ax_sync::MutexGuard;

use super::{DetachedMount, Location, MountOptions, Mountpoint, PinnedLocation};
use crate::{RawSpinLock, TypeMap, VfsDomain, VfsError, VfsResult};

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
            if !self
                .changed
                .iter()
                .any(|existing| Arc::ptr_eq(existing, &namespace))
            {
                self.changed.push(namespace);
            }
            true
        });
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

/// Owns one namespace-local mount tree.
pub struct MountNamespace {
    id: NamespaceId,
    root_mount: RawSpinLock<Arc<Mountpoint>>,
    observers: RawSpinLock<Vec<Weak<dyn MountEventObserver>>>,
    extensions: RawSpinLock<TypeMap>,
}

impl MountNamespace {
    fn new(root_mount: Arc<Mountpoint>) -> Arc<Self> {
        let id = root_mount
            .domain()
            .next_namespace_id
            .fetch_add(1, Ordering::Relaxed);
        let namespace = Arc::new(Self {
            id: NamespaceId(id),
            root_mount: RawSpinLock::new(root_mount.clone()),
            observers: RawSpinLock::new(Vec::new()),
            extensions: RawSpinLock::new(TypeMap::new()),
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
        Self::new(anchor)
    }

    pub fn id(&self) -> NamespaceId {
        self.id
    }

    /// Returns OS-owned state for this namespace's lifetime. The initializer
    /// runs under a spin lock and must not block. Namespace clones start with
    /// fresh extensions so their creator can install a different authority.
    pub fn extension<T: Any + Send + Sync>(&self, initialize: impl FnOnce() -> T) -> Arc<T> {
        self.extensions.lock().get_or_insert_with(initialize)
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
        let (root, _) = self.root_mount().clone_tree_locked();
        root.domain().topology_changed();
        Self::new(root)
    }

    /// Clones a namespace and rebinds the supplied paths to their corresponding
    /// mounts. A path on a detached mount keeps its original mount.
    pub fn clone_with_locations(
        &self,
        locations: &mut [&mut PinnedLocation],
    ) -> VfsResult<Arc<Self>> {
        self.clone_locations(locations, false)
    }

    /// Clones a tree only if it has no shared or slave propagation relations.
    /// The check and copy share the topology lock, so a concurrent propagation
    /// change cannot add an external peer between admission and cloning.
    pub fn clone_private_with_locations(
        &self,
        locations: &mut [&mut PinnedLocation],
    ) -> VfsResult<Arc<Self>> {
        self.clone_locations(locations, true)
    }

    fn clone_locations(
        &self,
        locations: &mut [&mut PinnedLocation],
        private_only: bool,
    ) -> VfsResult<Arc<Self>> {
        let domain_root = self.root_mount();
        let domain = domain_root.domain();
        let _topology = domain.topology.lock();
        if private_only
            && self
                .walk_tree()
                .iter()
                .any(|(_, _, mount)| mount.is_shared() || mount.is_slave())
        {
            return Err(crate::VfsError::OperationNotSupported);
        }
        let (root, mounts) = self.root_mount().clone_tree_locked();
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

    /// Takes a topology-consistent membership snapshot. Callers changing the
    /// tree or mount options must still use an operation that rechecks admission.
    pub fn contains_mountpoint(&self, mountpoint: &Arc<Mountpoint>) -> bool {
        let root = self.root_mount();
        if root.check_domain(mountpoint).is_err() {
            return false;
        }
        let _topology = root.domain().topology.lock();
        self.contains_mountpoint_locked(mountpoint)
    }

    /// Applies options to a mount reachable in this namespace or to the exact
    /// anonymous root owned by `detached`. Admission and publication share the
    /// topology lock, including a concurrent attach through the same handle.
    /// The closure must only edit the supplied options: it must not perform
    /// I/O, enter VFS operations, or acquire topology. It may run repeatedly.
    pub fn update_mount_options(
        &self,
        mountpoint: &Arc<Mountpoint>,
        detached: Option<&DetachedMount>,
        update: impl Fn(&mut MountOptions),
    ) -> VfsResult<()> {
        let root = self.root_mount();
        root.check_domain(mountpoint)?;
        let mut topology = TopologyUpdate::new(root.domain());
        if !self.contains_mountpoint_locked(mountpoint)
            && !detached.is_some_and(|handle| handle.is_anonymous_root_locked(mountpoint))
        {
            return Err(VfsError::InvalidInput);
        }
        mountpoint.update_mount_options_locked(update);
        topology.changed_at(mountpoint);
        Ok(())
    }

    pub(super) fn contains_mountpoint_locked(&self, mountpoint: &Arc<Mountpoint>) -> bool {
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

impl core::fmt::Debug for MountNamespace {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("MountNamespace")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}
