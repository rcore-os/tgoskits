use super::*;

/// An attachment stores no owning path back to its parent tree.
#[derive(Clone, Debug)]
pub(super) struct WeakLocation {
    mountpoint: Weak<Mountpoint>,
    mount_id: u64,
    entry: DirEntry,
}

impl WeakLocation {
    fn new(location: &Location) -> Self {
        Self {
            mountpoint: Arc::downgrade(location.mountpoint()),
            mount_id: location.mountpoint().mount_id(),
            entry: location.entry.clone(),
        }
    }

    fn upgrade(&self) -> Option<Location> {
        Some(Location::new(
            self.mountpoint.upgrade()?,
            self.entry.clone(),
        ))
    }
}

#[derive(Debug, Default)]
pub(super) struct MountAttachment {
    parent: Option<WeakLocation>,
    lease: Weak<MountTreeLease>,
    anonymous_root: bool,
}

impl MountAttachment {
    pub(super) fn new(parent: Option<&Location>) -> Self {
        Self {
            parent: parent.map(WeakLocation::new),
            lease: Weak::new(),
            anonymous_root: false,
        }
    }
}

/// External paths retain their mount and the current parent chain. A mount
/// caches only a weak lease; its strong children therefore cannot form a cycle.
pub(super) struct MountTreeLease {
    mountpoint: Arc<Mountpoint>,
    parent: RawSpinLock<Option<Arc<Self>>>,
}

impl core::fmt::Debug for MountTreeLease {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("MountTreeLease")
            .field("mount_id", &self.mountpoint.mount_id())
            .finish()
    }
}

impl Mountpoint {
    /// Marks a fresh unpublished handle tree, independently of whether its
    /// descriptor has ever been attached. Descendants derive this from the root.
    pub(super) fn mark_anonymous_root(&self) {
        let mut attachment = self.attachment.lock();
        debug_assert!(attachment.parent.is_none());
        attachment.anonymous_root = true;
    }

    pub(super) fn is_anonymous_tree_locked(&self, topology: &mut TopologyUpdate<'_>) -> bool {
        let mut anonymous = self.attachment.lock().anonymous_root;
        let mut parent = self.location_locked(topology);
        while let Some(location) = parent {
            anonymous = location.mountpoint().attachment.lock().anonymous_root;
            parent = location.mountpoint().location_locked(topology);
        }
        anonymous
    }

    pub(super) fn tree_lease(self: &Arc<Self>) -> Arc<MountTreeLease> {
        // Readers take attachment locks from child to parent. Writers prepare
        // the new parent's lease first and update this child under topology.
        // No path constructor recursively acquires the topology mutex.
        let mut attachment = self.attachment.lock();
        if let Some(lease) = attachment.lease.upgrade() {
            return lease;
        }
        let parent = attachment
            .parent
            .as_ref()
            .and_then(|location| location.mountpoint.upgrade())
            .map(|parent| parent.tree_lease());
        let lease = Arc::new(MountTreeLease {
            mountpoint: self.clone(),
            parent: RawSpinLock::new(parent),
        });
        attachment.lease = Arc::downgrade(&lease);
        lease
    }

    /// Changes the weak edge and every live path's parent retention together.
    /// Displaced owners are released after topology exclusion ends.
    pub(super) fn set_location_locked(
        &self,
        location: Option<&Location>,
        topology: &mut TopologyUpdate<'_>,
    ) {
        let parent = location.map(|location| location._tree_lease.clone());
        let mut attachment = self.attachment.lock();
        if location.is_some() {
            attachment.anonymous_root = false;
        }
        if let Some(previous) =
            core::mem::replace(&mut attachment.parent, location.map(WeakLocation::new))
        {
            topology.defer_attachment(previous);
        }
        if let Some(lease) = attachment.lease.upgrade() {
            topology.defer_lease(lease.clone());
            if let Some(previous) = core::mem::replace(&mut *lease.parent.lock(), parent) {
                topology.defer_lease(previous);
            }
        }
    }

    /// Returns an owning parent path while an external location keeps this
    /// attachment's live lease. A bare mount Arc does not pin its ancestor path.
    pub fn location(&self) -> Option<Location> {
        self.attachment
            .lock()
            .parent
            .as_ref()
            .and_then(WeakLocation::upgrade)
    }

    pub fn is_root(&self) -> bool {
        self.parent_mount_id().is_none()
    }

    pub(super) fn parent_mount_id(&self) -> Option<u64> {
        self.attachment
            .lock()
            .parent
            .as_ref()
            .filter(|parent| parent.mountpoint.strong_count() != 0)
            .map(|parent| parent.mount_id)
    }

    pub(super) fn location_locked(&self, topology: &mut TopologyUpdate<'_>) -> Option<Location> {
        let location = self.location();
        if let Some(location) = &location {
            topology.defer_location(location.clone());
        }
        location
    }
}
