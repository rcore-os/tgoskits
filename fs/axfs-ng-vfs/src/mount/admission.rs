//! Exclude competing attachments while backend preparation runs outside topology.
use super::{
    Arc, Location, MountAnchor, MountFlags, MountLocks, MountNamespace, MountOptions, Mountpoint,
    ReferenceKey, TopologyUpdate, Vec, Weak,
};
use crate::{FilesystemTypeIdentity, MountVisibility, VfsError, VfsResult};

impl Mountpoint {
    pub(super) fn check_cover_locked(&self, anchor: &MountAnchor) -> VfsResult<()> {
        if self.attach_intents.lock().contains(anchor.key()) {
            return Err(VfsError::ResourceBusy);
        }
        Ok(())
    }
}

/// Each anchor pins its dentry for the entire preparation. The same key
/// therefore identifies both the pending attachment and the published child.
pub(super) struct CoverIntent(Vec<(Arc<Mountpoint>, ReferenceKey)>);

impl CoverIntent {
    pub(super) fn register_locked<'a>(
        sites: impl IntoIterator<Item = (&'a Arc<Mountpoint>, &'a MountAnchor)>,
    ) -> VfsResult<Self> {
        let mut intent = Self(Vec::new());
        for (mount, anchor) in sites {
            let key = anchor.key();
            if !mount.attach_intents.lock().insert(key.clone()) {
                return Err(VfsError::ResourceBusy);
            }
            intent.0.push((mount.clone(), key.clone()));
        }
        Ok(intent)
    }
}

impl Drop for CoverIntent {
    fn drop(&mut self) {
        for (mount, key) in &self.0 {
            mount.attach_intents.lock().remove(key);
        }
    }
}

impl Mountpoint {
    pub(super) fn visibility_locks_at_locked(
        &self,
        target: &Location,
        namespace: Option<&MountNamespace>,
        topology: &mut TopologyUpdate<'_>,
    ) -> VfsResult<MountLocks> {
        if let Some(namespace) = namespace {
            return self.visibility_locks_locked(namespace, topology);
        }
        let lineage_root = topology.pin_lineage(target.mountpoint());
        let root = lineage_root.as_ref().unwrap_or(target.mountpoint());
        let namespace = root.namespaces.lock().iter().find_map(Weak::upgrade);
        if let Some(namespace) = namespace {
            let result = self.visibility_locks_locked(&namespace, topology);
            topology.defer_namespace(namespace);
            result
        } else if root
            .owner_scope_locked(topology)
            .is_some_and(|scope| scope.requires_visibility())
        {
            Err(VfsError::OperationNotPermitted)
        } else {
            Ok(MountLocks::empty())
        }
    }

    /// Combines local options with immutable filesystem restrictions for access
    /// checks. The filesystem restrictions are not reported as local options.
    pub fn effective_mount_flags(&self) -> MountFlags {
        self.mount_options().flags | self.filesystem_state.mount_policy().intrinsic_restrictions
    }

    pub(super) fn visibility_locks_locked(
        &self,
        namespace: &MountNamespace,
        topology: &mut TopologyUpdate<'_>,
    ) -> VfsResult<MountLocks> {
        if !namespace
            .root_mount()
            .owner_scope_locked(topology)
            .is_some_and(|scope| scope.requires_visibility())
        {
            return Ok(MountLocks::empty());
        }
        let policy = self.filesystem_state.mount_policy();
        let MountVisibility::ExistingRoot(identity) = &policy.visibility else {
            return Ok(MountLocks::empty());
        };
        // Filesystem::with_mount_policy validates intrinsic restrictions before
        // the instance can be shared. Only namespace visibility varies here.
        let requested = self.mount_options();
        namespace
            .walk_tree()
            .into_iter()
            .find_map(|(_, _, candidate)| {
                candidate.visible_root_locks(identity, requested, topology)
            })
            .ok_or(VfsError::OperationNotPermitted)
    }

    fn visible_root_locks(
        &self,
        identity: &Arc<FilesystemTypeIdentity>,
        requested: MountOptions,
        topology: &mut TopologyUpdate<'_>,
    ) -> Option<MountLocks> {
        let MountVisibility::ExistingRoot(candidate) =
            &self.filesystem_state.mount_policy().visibility
        else {
            return None;
        };
        if !Arc::ptr_eq(identity, candidate)
            || Some(self.root.inode()) != self.filesystem_state.root_inode()
        {
            return None;
        }

        let mut locks = self.mount_locks() & (MountLocks::READ_ONLY | MountLocks::ATIME);
        if self.is_filesystem_readonly() {
            locks.insert(MountLocks::READ_ONLY);
        }
        if !self.permits_options(locks, requested) || self.has_locked_cover(topology) {
            return None;
        }
        Some(locks)
    }

    fn has_locked_cover(&self, topology: &mut TopologyUpdate<'_>) -> bool {
        self.children().iter().any(|child| {
            child.mount_locks().contains(MountLocks::ATTACHMENT)
                && !child.location_locked(topology).is_some_and(|location| {
                    location
                        .entry()
                        .as_dir()
                        .is_ok_and(|directory| directory.is_permanently_empty())
                })
        })
    }
}
