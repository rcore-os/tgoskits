//! Mount-aware lookups and mutations in a single namespace version.

use alloc::sync::Arc;

use super::{DOT, DOTDOT, Location};
use crate::{
    AccessPolicy, AllowAllPolicy, CreateAttr, CreateSpec, DentryPosition, DirEntry, FilesystemId,
    InodeId, InstallEffect, NamespaceAccess, NamespaceOutcome, NamespaceWrite, NodePermission,
    NodeType, RemoveEffect, RenameEffect, RenameOptions, VfsError, VfsResult,
    namespace::BindingCheck,
};

fn entry_name_or(entry: &DirEntry, fallback: &str) -> Arc<str> {
    match entry.position() {
        DentryPosition::Linked { name, .. }
        | DentryPosition::Disconnected { name, .. }
        | DentryPosition::Indeterminate { name, .. }
        | DentryPosition::Anonymous { name }
            if !name.is_empty() =>
        {
            name
        }
        _ => Arc::from(fallback),
    }
}

/// Generic snapshot of a directory entry selected for removal before mutation.
#[derive(Clone, Debug)]
pub struct RemovedEntry {
    /// Filesystem owning the removed entry.
    pub filesystem: FilesystemId,
    /// Inode identity of the removed entry.
    pub inode: InodeId,
    /// Node type of the removed entry.
    pub node_type: NodeType,
    /// Filesystem owning the parent directory.
    pub parent_filesystem: FilesystemId,
    /// Inode identity of the parent directory.
    pub parent_inode: InodeId,
    /// Entry name within the parent directory.
    pub name: Arc<str>,
}

/// Unified result of a path removal transaction, combining the native effect
/// with the pre-removal entry snapshot when a target slot was selected.
#[derive(Debug)]
#[must_use]
pub struct RemoveReport {
    /// Published native removal effect and completion status.
    pub outcome: NamespaceOutcome<RemoveEffect>,
    /// Snapshot of the entry selected before mutation, if authorization reached it.
    pub removed: Option<RemovedEntry>,
    /// Temporary reference keeping the unlinked entry alive until the caller
    /// releases it outside namespace locks (allowing pre-retirement events such
    /// as `IN_ATTRIB` to precede final-drop `IN_DELETE_SELF` / `IN_IGNORED`).
    removed_entry: Option<DirEntry>,
}

impl RemoveReport {
    /// Releases the temporary reference to the removed entry outside VFS locks.
    pub fn release_removed_entry(&mut self) {
        let _ = self.removed_entry.take();
    }
}

/// Snapshot of an existing destination entry replaced or exchanged by rename.
#[derive(Clone, Debug)]
pub struct ReplacedEntry {
    /// Filesystem owning the destination entry.
    pub filesystem: FilesystemId,
    /// Inode identity of the destination entry.
    pub inode: InodeId,
    /// Node type of the destination entry.
    pub node_type: NodeType,
}

/// Generic snapshot of directory entries selected for rename before mutation.
#[derive(Clone, Debug)]
pub struct RenamedEntry {
    /// Filesystem owning both parent directories and moved entries.
    pub filesystem: FilesystemId,
    /// Inode identity of the source parent directory.
    pub old_parent: InodeId,
    /// Final component name in the source parent directory.
    pub old_name: Arc<str>,
    /// Inode identity of the destination parent directory.
    pub new_parent: InodeId,
    /// Final component name in the destination parent directory.
    pub new_name: Arc<str>,
    /// Inode identity of the source entry.
    pub source_inode: InodeId,
    /// Node type of the source entry.
    pub source_type: NodeType,
    /// Destination entry replaced or exchanged, if any.
    pub target: Option<ReplacedEntry>,
    /// Whether POSIX treats the rename as a no-op (same slot or same inode).
    pub no_op: bool,
    /// Whether `RENAME_EXCHANGE` was requested.
    pub exchange: bool,
}

/// Unified result of a path rename transaction, combining the native effect
/// with the pre-rename entry snapshot when authorization reached both slots.
#[derive(Debug)]
#[must_use]
pub struct RenameReport {
    /// Published native rename effect and completion status.
    pub outcome: NamespaceOutcome<RenameEffect>,
    /// Snapshot of the entries selected before mutation, if authorization reached them.
    pub renamed: Option<RenamedEntry>,
    /// Temporary reference keeping a replaced destination entry alive until the
    /// caller releases it outside namespace locks (allowing `IN_ATTRIB` to
    /// precede final-drop `IN_DELETE_SELF` / `IN_IGNORED`).
    replaced_entry: Option<DirEntry>,
}

impl RenameReport {
    /// Releases the temporary reference to the replaced destination entry outside VFS locks.
    pub fn release_replaced_entry(&mut self) {
        let _ = self.replaced_entry.take();
    }
}

impl Location {
    /// Validates a held final object, including a file reached by a typed jump.
    /// Anonymous regular files never had a name, and unlinked files lost theirs.
    /// Neither can serve as an origin for further pathname lookup.
    pub fn validate_namespace_object_in(&self, access: NamespaceAccess<'_>) -> VfsResult<()> {
        let nameless = match self.entry.position() {
            DentryPosition::Anonymous { .. } => self.node_type() == NodeType::RegularFile,
            DentryPosition::Disconnected { .. } => !self.entry.is_dir(),
            _ => false,
        };
        if nameless {
            if !core::ptr::addr_eq(self.entry.filesystem(), self.mountpoint.root.filesystem()) {
                return Err(VfsError::CrossesDevices);
            }
            access.check_domain(self.mountpoint.domain())?;
            return self.check_attachments(BindingCheck::Guarded(access));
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
        self.check_origin(BindingCheck::Guarded(access))
    }

    /// Checks a held origin using local locks only. A false result requires
    /// a guarded proof, including for dynamic ancestors and detached objects.
    pub fn has_stable_origin(&self, domain: &crate::VfsDomain, epoch: u64) -> bool {
        epoch & 1 == 0
            && self
                .check_origin(BindingCheck::Sampled(domain, epoch))
                .is_ok()
            && domain.confirms_epoch(epoch)
    }

    fn check_origin(&self, check: BindingCheck<'_>) -> VfsResult<()> {
        check.check_domain(self.mountpoint.domain())?;
        self.entry
            .check_binding_chain(check, Some(&self.mountpoint.root))?;
        self.check_attachments(check)
    }

    fn check_attachments(&self, check: BindingCheck<'_>) -> VfsResult<()> {
        let mut mount = self.mountpoint.clone();
        loop {
            if mount.active_uses.lock().normally_unmounted {
                return Err(VfsError::NotFound);
            }
            let Some((parent, anchor)) = mount.binding() else {
                break;
            };
            check.check_domain(parent.domain())?;
            // Location::parent skips the covered object. Validate that
            // object as well as its containing mount's ancestor segment.
            anchor
                .covered
                .check_binding_chain(check, Some(&parent.root))?;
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
        // Hold the dentry and each covering mount before dropping its
        // local lock. Never walk a mixed chain during a concurrent move.
        let mut child = self.wrap(dir.lookup_cache(name)?);
        loop {
            let key = child.mount_key();
            let next = child.mountpoint.children.lock().get(&key).cloned();
            let Some(mount) = next else { break };
            // The prefix already proves the covered dentry. Check only the
            // attachment we just crossed, including stacked and bind roots.
            if domain.namespace_epoch() != epoch
                || !alloc::sync::Arc::ptr_eq(domain, mount.domain())
                || !mount.anchor.lock().as_ref()?.covered.ptr_eq(&child.entry)
            {
                return None;
            }
            mount.root.validate_binding().ok()?;
            child = mount.root_location();
        }
        domain.confirms_epoch(epoch).then_some(child)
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
                policy.check_create(self, spec)?;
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
                policy.check_link(source, self)?;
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
        self.unlink_checked_impl(txn, name, is_dir, false, &AllowAllPolicy, false)
            .map(|report| report.outcome)
            .unwrap_or_else(|err| NamespaceOutcome::rejected(RemoveEffect::Unchanged, err))
    }

    /// Removes the slot selected by this writer after checking permission on
    /// the actual parent and entry.
    ///
    /// Callers must drop `txn` before dropping the returned [`RemoveReport`] so
    /// any retained entry reference is released outside namespace locks.
    pub fn unlink_checked_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        name: &str,
        is_dir: bool,
        trailing_slash: bool,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<RemoveReport> {
        self.unlink_checked_impl(txn, name, is_dir, trailing_slash, policy, true)
    }

    fn unlink_checked_impl(
        &self,
        txn: &mut NamespaceWrite<'_>,
        name: &str,
        is_dir: bool,
        trailing_slash: bool,
        policy: &dyn AccessPolicy,
        retain_removed_entry: bool,
    ) -> VfsResult<RemoveReport> {
        self.validate_namespace_origin_in(txn.access())?;
        policy.check_access(self, NodePermission::OTHER_EXEC)?;
        let mut removed = None;
        let mut removed_entry = None;
        let outcome =
            self.entry
                .as_dir()?
                .unlink_authorized_in(txn, name, is_dir, trailing_slash, |entry| {
                    let selected = self.wrap(entry.clone());
                    policy.check_access(self, NodePermission::OTHER_WRITE)?;
                    policy.check_sticky_delete(self, &selected)?;
                    let reservation = self.mountpoint.reserve_namespace_write()?;
                    let fs_id = self.mountpoint.filesystem_id();
                    let entry_name = entry_name_or(entry, name);
                    removed = Some(RemovedEntry {
                        filesystem: fs_id,
                        inode: InodeId::new(entry.inode()),
                        node_type: entry.node_type(),
                        parent_filesystem: fs_id,
                        parent_inode: InodeId::new(self.entry.inode()),
                        name: entry_name,
                    });
                    if retain_removed_entry {
                        removed_entry = Some(entry.clone());
                    }
                    Ok(reservation)
                });
        Ok(RemoveReport {
            outcome,
            removed,
            removed_entry,
        })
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
        self.rename_checked_impl(txn, source, destination, options, policy, false)
            .map(|report| report.outcome)
    }

    /// Authorizes rename on the exact slots selected by the current writer and
    /// returns the native outcome together with the pre-rename entry snapshot.
    ///
    /// Callers must drop `txn` before dropping the returned [`RenameReport`] so
    /// any retained replaced entry is released outside namespace locks.
    pub fn rename_checked_report_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        source: &str,
        destination: (&Self, &str),
        options: RenameOptions,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<RenameReport> {
        self.rename_checked_impl(txn, source, destination, options, policy, true)
    }

    fn rename_checked_impl(
        &self,
        txn: &mut NamespaceWrite<'_>,
        source: &str,
        destination: (&Self, &str),
        options: RenameOptions,
        policy: &dyn AccessPolicy,
        retain_replaced_entry: bool,
    ) -> VfsResult<RenameReport> {
        let (target_dir, target) = destination;
        txn.access().check_domain(self.mountpoint.domain())?;
        if !alloc::sync::Arc::ptr_eq(&self.mountpoint, &target_dir.mountpoint) {
            return Err(VfsError::CrossesDevices);
        }
        self.validate_namespace_origin_in(txn.access())?;
        if !self.ptr_eq(target_dir) {
            target_dir.validate_namespace_origin_in(txn.access())?;
        }
        policy.check_access(self, NodePermission::OTHER_EXEC)?;
        policy.check_access(target_dir, NodePermission::OTHER_EXEC)?;
        let mut renamed = None;
        let mut replaced_entry = None;
        let result = self.entry.as_dir()?.rename_authorized_in(
            txn,
            source,
            (target_dir.entry.as_dir()?, target),
            options,
            |from, to, no_op| {
                policy.check_access(self, NodePermission::OTHER_WRITE)?;
                policy.check_access(target_dir, NodePermission::OTHER_WRITE)?;
                let from_loc = self.wrap(from.clone());
                let to_loc = to.map(|entry| target_dir.wrap(entry.clone()));
                if !no_op {
                    policy.check_sticky_delete(self, &from_loc)?;
                    if let Some(to_loc) = &to_loc {
                        policy.check_sticky_delete(target_dir, to_loc)?;
                    }
                }
                policy.check_rename(self, &from_loc, target_dir, to_loc.as_ref(), options)?;
                let reservation = self.mountpoint.reserve_namespace_write()?;
                let fs_id = self.mountpoint.filesystem_id();
                let exchange = options.exchange();
                renamed = Some(RenamedEntry {
                    filesystem: fs_id,
                    old_parent: InodeId::new(self.entry.inode()),
                    old_name: entry_name_or(from, source),
                    new_parent: InodeId::new(target_dir.entry.inode()),
                    new_name: Arc::from(target),
                    source_inode: InodeId::new(from.inode()),
                    source_type: from.node_type(),
                    target: to.map(|entry| ReplacedEntry {
                        filesystem: fs_id,
                        inode: InodeId::new(entry.inode()),
                        node_type: entry.node_type(),
                    }),
                    no_op,
                    exchange,
                });
                if retain_replaced_entry && !no_op && !exchange {
                    replaced_entry = to.cloned();
                }
                Ok(reservation)
            },
        );
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(err) => {
                if let Some(entry) = replaced_entry {
                    txn.access().defer_drop(entry);
                }
                return Err(err);
            }
        };
        Ok(RenameReport {
            outcome,
            renamed,
            replaced_entry,
        })
    }
}
