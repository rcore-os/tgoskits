//! Mount-aware entry points for callers that already own the domain gate.

use super::{DOT, DOTDOT, Location};
use crate::{
    AccessPolicy, AllowAllPolicy, CreateAttr, CreateSpec, InstallEffect, NamespaceAccess,
    NamespaceOutcome, NamespaceWrite, NodePermission, RemoveEffect, RenameEffect, RenameOptions,
    VfsError, VfsResult,
};

impl Location {
    /// Checks a selected final object. A typed jump may select an open file
    /// whose name has been removed; its data owner remains valid, but it
    /// cannot be used as the origin of a pathname lookup.
    pub fn validate_namespace_object_in(&self, access: NamespaceAccess<'_>) -> VfsResult<()> {
        if !self.entry.is_dir()
            && matches!(
                self.entry.position(),
                crate::DentryPosition::Disconnected { .. }
            )
        {
            access.check_domain(self.mountpoint.domain())?;
            return self.validate_namespace_attachments_in(access);
        }
        self.validate_namespace_origin_in(access)
    }

    /// Proves the live ancestry of a held origin in this namespace view.
    ///
    /// Validate once at a walk's start, after an out-of-band jump and at
    /// final admission when using a previously prepared location. The caller
    /// must keep the view unchanged (same transaction or verified epoch).
    /// This checks object relations only: containment in a caller-selected
    /// root, mount crossing restrictions and access policy remain separate.
    pub fn validate_namespace_origin_in(&self, access: NamespaceAccess<'_>) -> VfsResult<()> {
        access.check_domain(self.mountpoint.domain())?;
        self.entry
            .validate_binding_chain(access, Some(&self.mountpoint.root))?;
        self.validate_namespace_attachments_in(access)
    }

    fn validate_namespace_attachments_in(&self, access: NamespaceAccess<'_>) -> VfsResult<()> {
        let mut mount = self.mountpoint.clone();
        while let Some((parent, anchor)) = mount.binding() {
            access.check_domain(parent.domain())?;
            // Location::parent skips the covered object. Validate that
            // object as well as its containing mount's ancestor segment.
            anchor
                .covered
                .validate_binding_chain(access, Some(&parent.root))?;
            mount = parent;
        }
        Ok(())
    }

    /// Prepares an owner for one lookup before acquiring a namespace read or
    /// write guard. `.` and `..` need no preparation.
    ///
    /// This does not check reachability, follow mounts, or certify the result.
    /// After acquiring the guard, validate the held origin when required and
    /// do the real lookup with [`Self::lookup_no_follow_in`].
    pub fn prepare_namespace_lookup(&self, name: &str) -> VfsResult<()> {
        match name {
            DOT | DOTDOT => Ok(()),
            _ => self.entry.as_dir()?.prepare_namespace_lookup(name),
        }
    }

    /// Tries one ordinary component after search permission and preparation.
    /// As with `lookup_no_follow_in`, the origin must already be proven in
    /// this epoch. A miss requires a guarded lookup, never a negative answer.
    pub fn lookup_cached_at(&self, name: &str, epoch: u64) -> Option<Self> {
        let domain = self.mountpoint.domain();
        if epoch & 1 != 0 || domain.namespace_epoch() != epoch {
            return None;
        }
        let dir = self.entry.as_dir().ok()?;
        if !alloc::sync::Arc::ptr_eq(dir.filesystem().domain(), domain) {
            return None;
        }
        self.entry.validate_binding().ok()?;
        // Local locks protect the data itself. Clone the strong reference
        // before releasing the cache lock, and leave mount traversal to the
        // guarded path. No backend lookup or cache publication happens here.
        let child = self.wrap(dir.lookup_cache(name)?);
        if child.is_mountpoint() {
            return None;
        }
        // Order the binding, cache and mount observations before the final
        // sequence sample. A concurrent publication invalidates the hit.
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
        (domain.namespace_epoch() == epoch).then_some(child)
    }

    /// Resolves a child without following symlinks or reacquiring the namespace.
    /// As with `lookup_no_follow`, covering mounts are followed.
    ///
    /// This only checks the current binding and domain. First prove held
    /// starts and jump targets with [`Self::validate_namespace_origin_in`],
    /// then use the returned locations within the same unchanged view.
    /// This is not final admission. Dynamic results are retained until after
    /// the guard is released. Call [`Self::prepare_namespace_lookup`] before
    /// acquiring the guard.
    pub fn lookup_no_follow_in(&self, access: NamespaceAccess<'_>, name: &str) -> VfsResult<Self> {
        access.check_domain(self.mountpoint.domain())?;
        match name {
            DOT | DOTDOT => {
                self.entry.validate_binding()?;
                if name == DOT {
                    Ok(self.clone())
                } else {
                    Ok(self.parent().unwrap_or_else(|| self.clone()))
                }
            }
            _ => Ok(self
                .wrap(self.entry.as_dir()?.lookup_in(access, name)?)
                .resolve_mountpoint()),
        }
    }

    /// Creates using the held writer. The installed dentry belongs to this
    /// mount even if completion failed; it does not follow covering mounts.
    pub fn create_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        name: &str,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> NamespaceOutcome<InstallEffect> {
        self.create_checked_in(txn, name, spec, attr, &AllowAllPolicy)
            .unwrap_or_else(|err| NamespaceOutcome::rejected(InstallEffect::Unchanged, err))
    }

    /// Installs a name after checking the actual parent and vacant slot.
    /// The policy must only inspect held objects and must not reenter the gate.
    pub fn create_checked_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        name: &str,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<NamespaceOutcome<InstallEffect>> {
        self.validate_namespace_origin_in(txn.access())?;
        policy.check_access(self, NodePermission::OTHER_EXEC)?;
        Ok(self
            .entry
            .as_dir()?
            .create_authorized_in(txn, name, spec, attr, || {
                policy.check_access(self, NodePermission::OTHER_WRITE)?;
                self.mountpoint.reserve_namespace_write()
            }))
    }

    /// Links a held object without reopening the namespace guard.
    pub fn link_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        name: &str,
        source: &Self,
    ) -> NamespaceOutcome<InstallEffect> {
        self.link_checked_in(txn, name, source, &AllowAllPolicy)
            .unwrap_or_else(|err| NamespaceOutcome::rejected(InstallEffect::Unchanged, err))
    }

    /// Links a selected data object at the vacant destination in this writer.
    /// A held source need not have a name, but cannot be a directory.
    pub fn link_checked_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        name: &str,
        source: &Self,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<NamespaceOutcome<InstallEffect>> {
        self.validate_namespace_origin_in(txn.access())?;
        policy.check_access(self, NodePermission::OTHER_EXEC)?;
        Ok(self
            .entry
            .as_dir()?
            .link_authorized_in(txn, name, &source.entry, || {
                // Linux finishes destination lookup and write admission before
                // comparing the two mounts (filename_create in do_linkat).
                let admission = self.mountpoint.reserve_namespace_write()?;
                if !alloc::sync::Arc::ptr_eq(&self.mountpoint, &source.mountpoint) {
                    return Err(VfsError::CrossesDevices);
                }
                policy.check_hard_link(source)?;
                policy.check_access(self, NodePermission::OTHER_WRITE)?;
                Ok(admission)
            }))
    }

    /// Unlinks using the held writer and returns the published native effect.
    pub fn unlink_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        name: &str,
        is_dir: bool,
    ) -> NamespaceOutcome<RemoveEffect> {
        self.unlink_checked_in(txn, name, is_dir, false, &AllowAllPolicy, |_| {})
            .unwrap_or_else(|err| NamespaceOutcome::rejected(RemoveEffect::Unchanged, err))
    }

    /// Removes the slot selected by this writer after checking permission on
    /// the actual parent and entry. `observe` must not reenter the namespace.
    pub fn unlink_checked_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        name: &str,
        is_dir: bool,
        trailing_slash: bool,
        policy: &dyn AccessPolicy,
        observe: impl FnOnce(&Self),
    ) -> VfsResult<NamespaceOutcome<RemoveEffect>> {
        self.validate_namespace_origin_in(txn.access())?;
        policy.check_access(self, NodePermission::OTHER_EXEC)?;
        Ok(self
            .entry
            .as_dir()?
            .unlink_authorized_in(txn, name, is_dir, trailing_slash, |entry| {
                let selected = self.wrap(entry.clone());
                policy.check_access(self, NodePermission::OTHER_WRITE)?;
                policy.check_sticky_delete(self, &selected)?;
                let reservation = self.mountpoint.reserve_namespace_write()?;
                observe(&selected);
                Ok(reservation)
            }))
    }

    /// Renames using one held writer. An outer error is a rejection before
    /// mutation; a returned outcome describes the effects even on failure.
    pub fn rename_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        source: &str,
        target_dir: &Self,
        target: &str,
        options: RenameOptions,
    ) -> VfsResult<NamespaceOutcome<RenameEffect>> {
        self.rename_checked_in(txn, source, (target_dir, target), options, &AllowAllPolicy)
    }

    /// Authorizes rename on the exact slots selected by the current writer.
    ///
    /// Path traversal to the two parents must already have been authorized.
    /// The policy rechecks only held objects here and must not resolve a name,
    /// run a factory, or reenter the namespace. On rejection no name is changed.
    pub fn rename_checked_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        source: &str,
        destination: (&Self, &str),
        options: RenameOptions,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<NamespaceOutcome<RenameEffect>> {
        let (target_dir, target) = destination;
        txn.access().check_domain(self.mountpoint.domain())?;
        if !alloc::sync::Arc::ptr_eq(&self.mountpoint, &target_dir.mountpoint) {
            return Err(VfsError::CrossesDevices);
        }
        self.validate_namespace_origin_in(txn.access())?;
        target_dir.validate_namespace_origin_in(txn.access())?;
        policy.check_access(self, NodePermission::OTHER_EXEC)?;
        policy.check_access(target_dir, NodePermission::OTHER_EXEC)?;
        self.entry.as_dir()?.rename_authorized_in(
            txn,
            source,
            (target_dir.entry.as_dir()?, target),
            options,
            |from, to, no_op| {
                policy.check_access(self, NodePermission::OTHER_WRITE)?;
                policy.check_access(target_dir, NodePermission::OTHER_WRITE)?;
                if !no_op {
                    policy.check_sticky_delete(self, &self.wrap(from.clone()))?;
                    if let Some(to) = to {
                        policy.check_sticky_delete(target_dir, &target_dir.wrap(to.clone()))?;
                    }
                }
                self.mountpoint.reserve_namespace_write()
            },
        )
    }
}
