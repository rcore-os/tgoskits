use super::*;
use crate::MountVisibility;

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
        let mut root = target.mountpoint().clone();
        while let Some(parent) = root.location_locked(topology) {
            root = parent.mountpoint().clone();
        }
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
        if !policy
            .intrinsic_restrictions
            .contains(MountFlags::NO_EXEC | MountFlags::NO_DEV)
        {
            return Err(VfsError::OperationNotPermitted);
        }
        let requested = self.mount_options();
        for (_, _, candidate) in namespace.walk_tree() {
            let MountVisibility::ExistingRoot(candidate_identity) =
                &candidate.filesystem_state.mount_policy().visibility
            else {
                continue;
            };
            if !Arc::ptr_eq(identity, candidate_identity)
                || Some(candidate.root.inode()) != candidate.filesystem_state.root_inode()
            {
                continue;
            }
            let mut locks = candidate.mount_locks();
            if candidate.is_filesystem_readonly() {
                locks.insert(MountLocks::READ_ONLY);
            }
            if locks.contains(MountLocks::READ_ONLY)
                && !requested.flags.contains(MountFlags::READ_ONLY)
                || locks.contains(MountLocks::ATIME)
                    && requested.atime != candidate.mount_options().atime
            {
                continue;
            }
            let hidden = candidate.children().iter().any(|child| {
                child.mount_locks().contains(MountLocks::ATTACHMENT)
                    && !child.location_locked(topology).is_some_and(|location| {
                        location
                            .entry()
                            .as_dir()
                            .is_ok_and(|directory| directory.is_permanently_empty())
                    })
            });
            if !hidden {
                return Ok(locks & (MountLocks::READ_ONLY | MountLocks::ATIME));
            }
        }
        Err(VfsError::OperationNotPermitted)
    }
}
