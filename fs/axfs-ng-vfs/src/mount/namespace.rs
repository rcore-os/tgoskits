use alloc::{
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::{any::Any, sync::atomic::Ordering};

use ax_sync::MutexGuard;

use super::{
    DetachedMount, Location, MountAnchor, MountOptions, MountPropagation, Mountpoint,
    PinnedLocation,
};
use crate::{NamespaceWrite, RawSpinLock, TypeMap, VfsDomain, VfsError, VfsResult};

/// Opaque identity used only to compare mount propagation ownership.
/// Capability checks remain the responsibility of the operating system.
#[derive(Clone)]
pub struct MountOwnerScope {
    identity: Arc<dyn Any + Send + Sync>,
    require_visibility: bool,
}

impl MountOwnerScope {
    /// Retains an existing immutable owner without duplicating its identity.
    pub fn new<T: Any + Send + Sync>(owner: Arc<T>, require_visibility: bool) -> Self {
        Self {
            identity: owner,
            require_visibility,
        }
    }

    pub(super) fn matches(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &other.identity)
            && self.require_visibility == other.require_visibility
    }

    pub(super) fn requires_visibility(&self) -> bool {
        self.require_visibility
    }
}

impl core::fmt::Debug for MountOwnerScope {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("MountOwnerScope")
            .finish_non_exhaustive()
    }
}

/// Propagation and inherited restrictions applied while cloning a namespace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MountNamespaceCloneMode {
    /// Preserve peer and master relationships and all existing attribute locks.
    Preserve,
    /// Receive propagation from the source and freeze inherited restrictions.
    SlaveAndLock,
}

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
    /// Notifies the observer that the visible mount table changed.
    ///
    /// The VFS invokes this callback after releasing its topology lock.
    fn mount_changed(&self);
}

/// A topology mutation and the namespaces that can observe its changes.
pub(super) struct TopologyUpdate<'a> {
    lock: Option<MutexGuard<'a, ()>>,
    namespace: Option<NamespaceWrite<'a>>,
    changed: Vec<Arc<MountNamespace>>,
    _owners: Vec<Arc<MountNamespace>>,
    pinned_mounts: Vec<Arc<Mountpoint>>,
    retired_anchors: Vec<Arc<MountAnchor>>,
}

impl<'a> TopologyUpdate<'a> {
    pub(super) fn new(domain: &'a VfsDomain) -> Self {
        Self::lock(domain, None)
    }

    pub(super) fn publication(domain: &'a VfsDomain) -> Self {
        Self::lock(domain, Some(domain.write_namespace()))
    }

    fn lock(domain: &'a VfsDomain, namespace: Option<NamespaceWrite<'a>>) -> Self {
        Self {
            lock: Some(domain.topology.lock()),
            namespace,
            changed: Vec::new(),
            _owners: Vec::new(),
            pinned_mounts: Vec::new(),
            retired_anchors: Vec::new(),
        }
    }

    /// Keep weak ancestors alive until after unlocking. In particular, a
    /// concurrent last tree owner must not make an upgraded parent run its
    /// final filesystem lease destructor within the topology transaction.
    pub(super) fn pin_lineage(&mut self, mount: &Mountpoint) -> Option<Arc<Mountpoint>> {
        let mut parent = mount.parent_mount();
        let mut root = None;
        while let Some(mount) = parent {
            self.pinned_mounts.push(mount.clone());
            parent = mount.parent_mount();
            root = Some(mount);
        }
        root
    }

    pub(super) fn keep_mount(&mut self, mount: &Arc<Mountpoint>) {
        self.pinned_mounts.push(mount.clone());
    }

    /// Snapshot weak propagation links without releasing any upgraded
    /// owner before both the relation lock and the topology lock are gone.
    pub(super) fn pin_mounts(&mut self, relations: &[Weak<Mountpoint>]) -> Vec<Arc<Mountpoint>> {
        relations
            .iter()
            .filter_map(Weak::upgrade)
            .inspect(|mount| self.keep_mount(mount))
            .collect()
    }

    pub(super) fn upgrade_mount(&mut self, mount: &Weak<Mountpoint>) -> Option<Arc<Mountpoint>> {
        let mount = mount.upgrade()?;
        self.keep_mount(&mount);
        Some(mount)
    }

    pub(super) fn retire_anchor(&mut self, anchor: Option<Arc<MountAnchor>>) {
        self.retired_anchors.extend(anchor);
    }

    pub(super) fn defer_namespace(&mut self, owner: Arc<MountNamespace>) {
        self._owners.push(owner);
    }

    pub(super) fn changed_at(&mut self, mount: &Mountpoint) {
        let root = self.pin_lineage(mount);
        let root = root.as_deref().unwrap_or(mount);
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
        drop(self.namespace.take());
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
    /// Creates an anonymous tree after checking this namespace's visibility
    /// boundary. Attachment repeats the check for its actual destination.
    pub fn prepare_detached_mount(
        &self,
        filesystem: &crate::Filesystem,
        source: &str,
        options: MountOptions,
    ) -> VfsResult<DetachedMount> {
        let detached = DetachedMount::new(filesystem, source, options);
        let root = self.root_mount();
        root.check_domain(&detached.root)?;
        let mut topology = TopologyUpdate::new(root.domain());
        let locks = detached.root.visibility_locks_locked(self, &mut topology)?;
        *detached.root.mount_locks.lock() |= locks;
        Ok(detached)
    }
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
        let mount = location.mountpoint();
        let mut topology = TopologyUpdate::new(mount.domain());
        let root = topology.pin_lineage(mount).unwrap_or_else(|| mount.clone());
        Self::new(root)
    }

    /// Returns the identifier distinguishing this namespace within its domain.
    pub fn id(&self) -> NamespaceId {
        self.id
    }

    /// Binds the tree's immutable propagation owner before publishing OS state.
    /// All namespace wrappers anchored at this root observe the same binding.
    pub fn bind_owner_scope(&self, owner: MountOwnerScope) -> VfsResult<()> {
        let anchor = self.root_mount();
        let _topology = anchor.domain().topology.lock();
        let root = self.root_mount();
        let mut existing = root.owner_scope.lock();
        if existing
            .as_ref()
            .is_some_and(|scope| !scope.matches(&owner))
        {
            return Err(VfsError::InvalidInput);
        }
        if existing.is_none() {
            *existing = Some(owner);
        }
        Ok(())
    }

    /// Returns OS-owned state for this namespace's lifetime. The initializer
    /// runs under a spin lock and must not block. Namespace clones start with
    /// fresh extensions so their creator can install a different authority.
    pub fn extension<T: Any + Send + Sync>(&self, initialize: impl FnOnce() -> T) -> Arc<T> {
        self.extensions.lock().get_or_insert_with(initialize)
    }

    /// Returns the current root mountpoint of this namespace.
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
        let mut topology = TopologyUpdate::publication(root.domain());
        let scope = root.owner_scope.lock().clone();
        let (root, _) = self
            .root_mount()
            .clone_tree_locked(MountNamespaceCloneMode::Preserve, &mut topology);
        *root.owner_scope.lock() = scope;
        root.domain().topology_changed();
        Self::new(root)
    }

    /// Clones a namespace and rebinds the supplied paths to their corresponding
    /// mounts. A path on a detached mount keeps its original mount.
    pub fn clone_with_locations(
        &self,
        locations: &mut [&mut PinnedLocation],
    ) -> VfsResult<Arc<Self>> {
        let scope = self.root_mount().owner_scope.lock().clone();
        self.clone_locations(locations, MountNamespaceCloneMode::Preserve, scope)
    }

    /// Clones with an explicit propagation boundary and immutable target owner.
    pub fn clone_with_locations_in(
        &self,
        locations: &mut [&mut PinnedLocation],
        mode: MountNamespaceCloneMode,
        owner: MountOwnerScope,
    ) -> VfsResult<Arc<Self>> {
        self.clone_locations(locations, mode, Some(owner))
    }

    fn clone_locations(
        &self,
        locations: &mut [&mut PinnedLocation],
        mode: MountNamespaceCloneMode,
        owner: Option<MountOwnerScope>,
    ) -> VfsResult<Arc<Self>> {
        let domain_root = self.root_mount();
        let domain = domain_root.domain();
        let mut topology = TopologyUpdate::publication(domain);
        let (root, mounts) = self.root_mount().clone_tree_locked(mode, &mut topology);
        *root.owner_scope.lock() = owner;
        if mode == MountNamespaceCloneMode::SlaveAndLock {
            root.lock_inherited_tree_locked();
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
        let mut topology = TopologyUpdate::publication(root.domain());
        if !self.contains_mountpoint_locked(mountpoint)
            && !detached.is_some_and(|handle| handle.is_anonymous_root_locked(mountpoint))
        {
            return Err(VfsError::InvalidInput);
        }
        let mut options = mountpoint.mount_options();
        update(&mut options);
        mountpoint.set_mount_options(options)?;
        topology.changed_at(mountpoint);
        Ok(())
    }

    /// Changes propagation without treating an inherited attachment lock as an
    /// attribute lock. Membership and the full recursive update are atomic.
    pub fn set_propagation(
        &self,
        mountpoint: &Arc<Mountpoint>,
        change: MountPropagation,
        recursive: bool,
    ) -> VfsResult<()> {
        let root = self.root_mount();
        root.check_domain(mountpoint)?;
        let mut topology = TopologyUpdate::publication(root.domain());
        if !self.contains_mountpoint_locked(mountpoint) {
            return Err(VfsError::InvalidInput);
        }
        mountpoint.change_propagation_locked(change, recursive, &mut topology);
        root.domain().topology_changed();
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
