//! Selects live native slots, commits once, and publishes exact backend effects.

use alloc::sync::Arc;
use core::{mem, ptr};

use super::{CreateAttr, CreateSpec, DirNode, RenameOptions};
use crate::{DirEntry, NamespaceAccess, NamespaceWrite, VfsError, VfsResult, path::ValidatedName};

/// Canonical component identifying one native directory slot.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct NameKey(Arc<str>);

impl NameKey {
    /// Uses the given validated spelling as the canonical key.
    pub fn exact(name: ValidatedName<'_>) -> Self {
        Self(name.as_str().into())
    }

    /// Returns the canonical name spelling used to identify the native slot.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Identity and cache contract for a canonical name in a transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NamespaceLookupPolicy {
    /// All writers publish directly to this directory's index.
    Permanent,
    /// Another view can mutate the native slot. Check identity on each hit.
    Revalidate,
    /// The result has no reusable cache identity. A held result can prove
    /// its binding only through a backend owner check.
    Ephemeral,
}

impl NamespaceLookupPolicy {
    fn retains_identity(self) -> bool {
        self != Self::Ephemeral
    }
}

/// A native slot selected by the VFS in the current transaction.
pub struct CanonicalSlot<'a> {
    directory: &'a DirNode,
    parent: DirEntry,
    spelling: ValidatedName<'a>,
    key: NameKey,
    policy: NamespaceLookupPolicy,
    entry: Option<DirEntry>,
}

impl CanonicalSlot<'_> {
    /// Returns the directory node that owns this slot.
    pub fn directory(&self) -> &DirNode {
        self.directory
    }

    /// Returns the parent directory entry that owns this slot.
    pub fn parent(&self) -> &DirEntry {
        &self.parent
    }

    /// Returns the canonical name key of this slot.
    pub fn key(&self) -> &NameKey {
        &self.key
    }

    /// The caller's original validated spelling, distinct from the slot key.
    pub fn spelling(&self) -> ValidatedName<'_> {
        self.spelling
    }

    /// Returns the entry occupying this slot, or `None` if the slot is vacant.
    pub fn entry(&self) -> Option<&DirEntry> {
        self.entry.as_ref()
    }
}

/// A native effect and the operation's completion status. An error does not
/// undo a committed effect and must not cause the caller to retry the mutation.
#[derive(Debug)]
#[must_use]
pub struct NamespaceOutcome<E> {
    /// The native slot mutation observed by this transaction step.
    pub effect: E,
    /// Completion of the operation; an error does not undo a committed effect.
    pub status: VfsResult<()>,
}

impl<E> NamespaceOutcome<E> {
    /// Creates an outcome with the given effect and a failed completion.
    pub const fn rejected(effect: E, error: VfsError) -> Self {
        Self {
            effect,
            status: Err(error),
        }
    }

    /// Creates an outcome with the given effect and successful completion.
    pub const fn committed(effect: E) -> Self {
        Self {
            effect,
            status: Ok(()),
        }
    }
}

/// What happened to an initially vacant install slot.
#[derive(Debug)]
pub enum InstallEffect {
    /// No directory entry was installed in the slot.
    Unchanged,
    /// The exact newly installed entry is bound in the slot.
    Installed(DirEntry),
    /// The backend could not prove whether an entry is installed in the slot.
    Indeterminate,
}

impl NamespaceOutcome<InstallEffect> {
    /// Discards the effect and returns the object only on successful completion.
    pub fn into_result(self) -> VfsResult<DirEntry> {
        self.status?;
        match self.effect {
            InstallEffect::Installed(entry) => Ok(entry),
            InstallEffect::Unchanged | InstallEffect::Indeterminate => Err(VfsError::Io),
        }
    }
}

/// What happened to the selected removal slot.
#[derive(Debug)]
pub enum RemoveEffect {
    /// No directory entry was removed from the slot.
    Unchanged,
    /// The selected binding was removed, leaving the slot vacant.
    Removed,
    /// The removed binding exposed a distinct, proven object at the same slot.
    Revealed(DirEntry),
    /// The backend could not prove whether the selected binding remains or what
    /// replaced it.
    Indeterminate,
}

/// Authoritative binding of a slot after rename. `Source` and `Target` refer
/// to the exact preselected objects, not inode numbers or fresh lookups.
#[derive(Debug)]
pub enum SlotAfter {
    /// The slot is vacant after the rename.
    Absent,
    /// The slot holds the exact source entry selected before the rename.
    Source,
    /// The slot holds the exact target entry selected before the rename.
    Target,
    /// The slot holds a distinct new binding reported by the backend.
    New(DirEntry),
    /// The backend could not prove the slot's occupant after the rename.
    Indeterminate,
}

/// Authoritative occupants of the source and target slots after a rename.
#[derive(Debug)]
pub struct RenameEffect {
    /// Occupant of the source slot after the rename.
    pub source: SlotAfter,
    /// Occupant of the target slot after the rename.
    pub target: SlotAfter,
}

/// Native directory effects. Implementations must not acquire another domain
/// guard, update the VFS cache directly, or report success for unknown effects.
/// Return newly installed objects even if later metadata work fails.
pub trait NamespaceDirMutOps: Send + Sync {
    /// Creates a new entry in the selected vacant slot.
    ///
    /// Report the exact installed entry even when `status` reports a later failure.
    fn create_in(
        &self,
        _txn: &mut NamespaceWrite<'_>,
        _slot: &CanonicalSlot<'_>,
        _spec: CreateSpec<'_>,
        _attr: CreateAttr,
    ) -> NamespaceOutcome<InstallEffect> {
        NamespaceOutcome::rejected(InstallEffect::Unchanged, VfsError::OperationNotSupported)
    }

    /// Adds a hard-link binding for `source` in the selected vacant slot.
    ///
    /// Report the exact installed entry even when `status` reports a later failure.
    fn link_in(
        &self,
        _txn: &mut NamespaceWrite<'_>,
        _slot: &CanonicalSlot<'_>,
        _source: &DirEntry,
    ) -> NamespaceOutcome<InstallEffect> {
        NamespaceOutcome::rejected(InstallEffect::Unchanged, VfsError::OperationNotSupported)
    }

    /// Removes the selected binding from `slot`.
    ///
    /// Report the exact effect even when `status` reports a later failure.
    fn unlink_in(
        &self,
        _txn: &mut NamespaceWrite<'_>,
        _slot: &CanonicalSlot<'_>,
    ) -> NamespaceOutcome<RemoveEffect> {
        NamespaceOutcome::rejected(RemoveEffect::Unchanged, VfsError::OperationNotSupported)
    }

    /// Applies a rename between the preselected source and target slots.
    ///
    /// Report the exact final occupants even when `status` reports a later failure.
    fn rename_in(
        &self,
        _txn: &mut NamespaceWrite<'_>,
        _source: &CanonicalSlot<'_>,
        target: &CanonicalSlot<'_>,
        _options: RenameOptions,
    ) -> NamespaceOutcome<RenameEffect> {
        NamespaceOutcome::rejected(
            RenameEffect {
                source: SlotAfter::Source,
                target: if target.entry().is_some() {
                    SlotAfter::Target
                } else {
                    SlotAfter::Absent
                },
            },
            VfsError::OperationNotSupported,
        )
    }
    /// Commit a reserved create without re-entering the namespace.
    fn create_async<'a>(
        &'a self,
        _slot: &'a CanonicalSlot<'a>,
        _spec: CreateSpec<'a>,
        _attr: CreateAttr,
    ) -> crate::NamespaceFuture<'a, InstallEffect> {
        alloc::boxed::Box::pin(async move {
            NamespaceOutcome::rejected(InstallEffect::Unchanged, VfsError::OperationNotSupported)
        })
    }

    /// Commit a reserved link without re-entering the namespace.
    fn link_async<'a>(
        &'a self,
        _slot: &'a CanonicalSlot<'a>,
        _source: &'a DirEntry,
    ) -> crate::NamespaceFuture<'a, InstallEffect> {
        alloc::boxed::Box::pin(async move {
            NamespaceOutcome::rejected(InstallEffect::Unchanged, VfsError::OperationNotSupported)
        })
    }

    /// Commit a reserved unlink without re-entering the namespace.
    fn unlink_async<'a>(
        &'a self,
        _slot: &'a CanonicalSlot<'a>,
    ) -> crate::NamespaceFuture<'a, RemoveEffect> {
        alloc::boxed::Box::pin(async move {
            NamespaceOutcome::rejected(RemoveEffect::Unchanged, VfsError::OperationNotSupported)
        })
    }

    /// Commit a reserved rename without re-entering the namespace.
    fn rename_async<'a>(
        &'a self,
        _source: &'a CanonicalSlot<'a>,
        target: &'a CanonicalSlot<'a>,
        _options: RenameOptions,
    ) -> crate::NamespaceFuture<'a, RenameEffect> {
        alloc::boxed::Box::pin(async move {
            NamespaceOutcome::rejected(
                RenameEffect {
                    source: SlotAfter::Source,
                    target: if target.entry().is_some() {
                        SlotAfter::Target
                    } else {
                        SlotAfter::Absent
                    },
                },
                VfsError::OperationNotSupported,
            )
        })
    }
}

impl DirNode {
    /// Prepares a single child component before acquiring a namespace read
    /// or write guard. The name must be an ordinary component, not `.` or `..`.
    ///
    /// Preparation only stages an owner; it does not certify that the name
    /// still resolves. The transaction must still select and validate its slot.
    pub fn prepare_namespace_lookup(&self, name: &str) -> VfsResult<()> {
        let name = ValidatedName::parse(name)?;
        if self.pending.active() {
            self.filesystem()
                .wait_namespace(alloc::boxed::Box::pin(self.wait_available()))?;
        }
        self.ops.prepare_namespace_lookup(name)
    }

    pub(super) fn name_key(
        &self,
        access: NamespaceAccess<'_>,
        name: ValidatedName<'_>,
    ) -> VfsResult<NameKey> {
        match self.ops.name_resolver() {
            Some(resolver) => resolver.name_key(access, name),
            None => Ok(NameKey::exact(name)),
        }
    }

    fn namespace_parent(&self, access: NamespaceAccess<'_>) -> VfsResult<DirEntry> {
        access.check_domain(self.filesystem().domain())?;
        self.this
            .as_ref()
            .and_then(crate::WeakDirEntry::upgrade)
            .ok_or(VfsError::BadState)
    }

    /// Looks up one canonical child without re-entering the domain or
    /// rechecking the whole ancestor chain.
    ///
    /// Start from a proven origin or use a directory reached by an earlier
    /// lookup in the same unchanged namespace view. A held directory, jump,
    /// or changed epoch requires a new origin proof. For standalone lookup
    /// from an arbitrary held directory, use [`Self::lookup`]. Dynamic
    /// results are retained until after the guard is released. Call
    /// [`Self::prepare_namespace_lookup`] before acquiring the guard.
    pub fn lookup_in(&self, access: NamespaceAccess<'_>, name: &str) -> VfsResult<DirEntry> {
        let parent = self.namespace_parent(access)?;
        parent.validate_binding()?;
        self.lookup_name_in(access, &parent, name)
    }

    // The convenience API starts from an arbitrary held directory, not a
    // cursor reached by a prior lookup. Check its chain before loading a child.
    pub(super) fn lookup_from_origin_in(
        &self,
        access: NamespaceAccess<'_>,
        name: &str,
    ) -> VfsResult<DirEntry> {
        let parent = self.namespace_parent(access)?;
        parent.validate_binding_chain(access, None)?;
        self.lookup_name_in(access, &parent, name)
    }

    fn lookup_name_in(
        &self,
        access: NamespaceAccess<'_>,
        parent: &DirEntry,
        name: &str,
    ) -> VfsResult<DirEntry> {
        let key = self.name_key(access, ValidatedName::parse(name)?)?;
        let policy = self.ops.namespace_lookup_policy(key.as_str());
        self.lookup_key_in(access, parent, &key, policy)
    }

    fn lookup_key_in(
        &self,
        access: NamespaceAccess<'_>,
        parent: &DirEntry,
        key: &NameKey,
        policy: NamespaceLookupPolicy,
    ) -> VfsResult<DirEntry> {
        self.ensure_available()?;
        let (hit, generation) =
            self.lookup_transaction_cache(key.as_str(), policy.retains_identity())?;
        if let Some(entry) = hit {
            if entry.is_mount_shadow()
                || entry.has_dynamic_cover()
                || policy == NamespaceLookupPolicy::Permanent
            {
                return Ok(entry);
            }
            // A concurrent residency purge can leave this lookup with the
            // last reference, including when the backend comparison errors.
            access.defer_drop(entry.clone());
            if self.ops.revalidate_child_in(access, key, &entry)? {
                return Ok(entry);
            }
            self.disconnect_dynamic_binding(access, key, &entry);
        }
        let entry = self.ops.lookup_in(access, key)?;
        if policy != NamespaceLookupPolicy::Permanent {
            access.defer_drop(entry.clone());
        }
        if policy.retains_identity() {
            if !entry.is_linked_at(parent, key.as_str()) {
                access.defer_drop(entry);
                return Err(VfsError::Io);
            }
            self.publish_transaction_lookup(key.as_str(), &entry, generation);
        }
        Ok(entry)
    }

    pub(crate) fn validate_held_child_in(
        &self,
        access: NamespaceAccess<'_>,
        name: &str,
        child: &DirEntry,
    ) -> VfsResult<()> {
        access.check_domain(self.filesystem().domain())?;
        if child.is_mount_shadow() || child.has_dynamic_cover() {
            return Ok(());
        }
        match self.ops.namespace_lookup_policy(name) {
            NamespaceLookupPolicy::Permanent => Ok(()),
            NamespaceLookupPolicy::Ephemeral | NamespaceLookupPolicy::Revalidate => {
                self.check_known_transaction_slot(name)?;
                let key = NameKey::exact(ValidatedName::parse(name)?);
                if self.ops.revalidate_child_in(access, &key, child)? {
                    Ok(())
                } else {
                    self.disconnect_dynamic_binding(access, &key, child);
                    Err(VfsError::NotFound)
                }
            }
        }
    }

    fn disconnect_dynamic_binding(
        &self,
        access: NamespaceAccess<'_>,
        key: &NameKey,
        child: &DirEntry,
    ) {
        let retired = self.remove_transaction_identity(key.as_str(), child);
        child.disconnect();
        let child = child.clone();
        access.defer_owned(move || {
            if let Ok(dir) = child.as_dir() {
                dir.clear_cached_entries();
            }
            drop(retired);
        });
    }

    fn select_slot<'a>(
        &'a self,
        access: NamespaceAccess<'_>,
        name: &'a str,
    ) -> VfsResult<CanonicalSlot<'a>> {
        let parent = self.namespace_parent(access)?;
        parent.validate_binding_chain(access, None)?;
        let spelling = ValidatedName::parse(name)?;
        let key = self.name_key(access, spelling)?;
        self.check_transaction_slot(key.as_str())?;
        let policy = self.ops.namespace_lookup_policy(key.as_str());
        let entry = match self.lookup_key_in(access, &parent, &key, policy) {
            Ok(entry) => Some(entry),
            Err(VfsError::NotFound) => None,
            Err(err) => return Err(err),
        };
        if entry
            .as_ref()
            .is_some_and(|entry| !entry.is_linked_at(&parent, key.as_str()))
        {
            return Err(VfsError::OperationNotSupported);
        }
        Ok(CanonicalSlot {
            directory: self,
            parent,
            spelling,
            key,
            policy,
            entry,
        })
    }

    /// Creates in an exact vacant slot and publishes before returning.
    pub fn create_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        name: &str,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> NamespaceOutcome<InstallEffect> {
        self.create_authorized_in(txn, name, spec, attr, || Ok(()))
    }

    pub(crate) fn create_authorized_in<G>(
        &self,
        txn: &mut NamespaceWrite<'_>,
        name: &str,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
        authorize: impl FnOnce() -> VfsResult<G>,
    ) -> NamespaceOutcome<InstallEffect> {
        self.install_in(txn, name, authorize, |ops, txn, slot| {
            ops.create_in(txn, slot, spec, attr)
        })
    }

    /// Creates another binding of an already held non-directory inode.
    pub fn link_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        name: &str,
        source: &DirEntry,
    ) -> NamespaceOutcome<InstallEffect> {
        self.link_authorized_in(txn, name, source, || Ok(()))
    }

    pub(crate) fn link_authorized_in<G>(
        &self,
        txn: &mut NamespaceWrite<'_>,
        name: &str,
        source: &DirEntry,
        authorize: impl FnOnce() -> VfsResult<G>,
    ) -> NamespaceOutcome<InstallEffect> {
        self.install_in(txn, name, authorize, |ops, txn, slot| {
            if !ptr::addr_eq(source.filesystem(), slot.parent.filesystem()) {
                return NamespaceOutcome::rejected(
                    InstallEffect::Unchanged,
                    VfsError::CrossesDevices,
                );
            }
            if source.is_dir() {
                return NamespaceOutcome::rejected(
                    InstallEffect::Unchanged,
                    VfsError::OperationNotPermitted,
                );
            }
            let outcome = ops.link_in(txn, slot, source);
            if let InstallEffect::Installed(entry) = &outcome.effect
                && !entry.ptr_eq(source)
                && entry.0.node.inode_user_data().is_none()
            {
                // Hard links share file data even when the inode supplies no storage for it.
                let shared = source.user_data().clone();
                let retired = mem::replace(&mut *entry.user_data(), shared);
                txn.defer(move || drop(retired));
            }
            outcome
        })
    }

    fn install_in<G>(
        &self,
        txn: &mut NamespaceWrite<'_>,
        name: &str,
        authorize: impl FnOnce() -> VfsResult<G>,
        commit: impl FnOnce(
            &dyn NamespaceDirMutOps,
            &mut NamespaceWrite<'_>,
            &CanonicalSlot<'_>,
        ) -> NamespaceOutcome<InstallEffect>,
    ) -> NamespaceOutcome<InstallEffect> {
        let run = || {
            let slot = self.select_slot(txn.access(), name)?;
            if slot.entry.is_some() {
                return Err(VfsError::AlreadyExists);
            }
            let _admission = authorize()?;
            let mut outcome = commit(self.ops.namespace_mut_ops()?, txn, &slot);
            publish_install(txn, &slot, &mut outcome);
            Ok(outcome)
        };
        run().unwrap_or_else(|err| NamespaceOutcome::rejected(InstallEffect::Unchanged, err))
    }

    /// Removes an exact live slot, leaving any held data object intact.
    pub fn unlink_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        name: &str,
        is_dir: bool,
    ) -> NamespaceOutcome<RemoveEffect> {
        self.unlink_authorized_in(txn, name, is_dir, false, |_| Ok(()))
    }

    pub(crate) fn unlink_authorized_in<G>(
        &self,
        txn: &mut NamespaceWrite<'_>,
        name: &str,
        is_dir: bool,
        trailing_slash: bool,
        authorize: impl FnOnce(&DirEntry) -> VfsResult<G>,
    ) -> NamespaceOutcome<RemoveEffect> {
        let run = || {
            let slot = self.select_slot(txn.access(), name)?;
            let entry = slot.entry.as_ref().ok_or(VfsError::NotFound)?;
            if trailing_slash && !entry.is_dir() {
                return Err(VfsError::NotADirectory);
            }
            if entry.is_dir() != is_dir {
                return Err(if is_dir {
                    VfsError::NotADirectory
                } else {
                    VfsError::IsADirectory
                });
            }
            let _admission = authorize(entry)?;
            let _change = entry.begin_name_change()?;
            let mut outcome = self.ops.namespace_mut_ops()?.unlink_in(txn, &slot);
            publish_remove(txn, &slot, entry, &mut outcome);
            Ok(outcome)
        };
        run().unwrap_or_else(|err| NamespaceOutcome::rejected(RemoveEffect::Unchanged, err))
    }

    /// Renames two canonical slots in the same filesystem.
    ///
    /// Validation failures are returned separately: no backend was invoked.
    pub fn rename_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        source: &str,
        target_dir: &Self,
        target: &str,
        options: RenameOptions,
    ) -> VfsResult<NamespaceOutcome<RenameEffect>> {
        self.rename_authorized_in(txn, source, (target_dir, target), options, |_, _, _| Ok(()))
    }

    /// Keep the admission owner live through native completion and publication.
    pub(crate) fn rename_authorized_in<G>(
        &self,
        txn: &mut NamespaceWrite<'_>,
        source: &str,
        destination: (&Self, &str),
        options: RenameOptions,
        authorize: impl FnOnce(&DirEntry, Option<&DirEntry>, bool) -> VfsResult<G>,
    ) -> VfsResult<NamespaceOutcome<RenameEffect>> {
        let source = self.select_slot(txn.access(), source)?;
        let target = destination.0.select_slot(txn.access(), destination.1)?;
        let no_op = check_rename(&source, &target, options)?;
        let from = source.entry.as_ref().ok_or(VfsError::NotFound)?;
        let to = target.entry.as_ref();
        let _admission = authorize(from, to, no_op)?;
        if no_op {
            return Ok(NamespaceOutcome::committed(RenameEffect {
                source: SlotAfter::Source,
                target: if to.is_some_and(|to| from.ptr_eq(to)) {
                    SlotAfter::Source
                } else {
                    SlotAfter::Target
                },
            }));
        }
        if !options.exchange()
            && let Some(to) = to
            && !from.ptr_eq(to)
        {
            match (from.is_dir(), to.is_dir()) {
                (true, false) => return Err(VfsError::NotADirectory),
                (false, true) => return Err(VfsError::IsADirectory),
                (true, true) if to.as_dir()?.has_children_in(txn.access())? => {
                    return Err(VfsError::DirectoryNotEmpty);
                }
                _ => {}
            }
        }
        if from.is_dir() && from.is_ancestor_of(&target.parent)?
            || (options.exchange()
                && to
                    .filter(|to| to.is_dir())
                    .map(|to| to.is_ancestor_of(&source.parent))
                    .transpose()?
                    .unwrap_or(false))
        {
            return Err(VfsError::InvalidInput);
        }
        let _source_change = from.begin_name_change()?;
        let _target_change = to
            .filter(|to| !from.ptr_eq(to))
            .map(DirEntry::begin_name_change)
            .transpose()?;
        let mut outcome = self
            .ops
            .namespace_mut_ops()?
            .rename_in(txn, &source, &target, options);
        publish_rename(txn, &source, &target, &mut outcome);
        Ok(outcome)
    }
}

impl CanonicalSlot<'_> {
    fn is_fresh_binding(&self, entry: &DirEntry) -> bool {
        ptr::addr_eq(entry.filesystem(), self.parent.filesystem())
            && entry.is_linked_at(&self.parent, self.key.as_str())
            && self.entry.as_ref().is_none_or(|old| !old.ptr_eq(entry))
    }

    fn publish(&self, txn: &mut NamespaceWrite<'_>, entry: Option<DirEntry>, unknown: bool) {
        let entry = if self.policy.retains_identity() {
            entry
        } else {
            txn.access().defer_drop(entry);
            None
        };
        let retired = self
            .directory
            .publish_transaction_slot(self.key.as_str(), entry, unknown);
        txn.defer(move || drop(retired));
    }
}

fn publish_rename(
    txn: &mut NamespaceWrite<'_>,
    source: &CanonicalSlot<'_>,
    target: &CanonicalSlot<'_>,
    outcome: &mut NamespaceOutcome<RenameEffect>,
) {
    let same_slot = source.parent.ptr_eq(&target.parent) && source.key == target.key;
    let select = |slot: &CanonicalSlot<'_>, after: &SlotAfter| match after {
        SlotAfter::Source => source.entry.clone().map(Some).ok_or(()),
        SlotAfter::Target => target.entry.clone().map(Some).ok_or(()),
        SlotAfter::New(entry)
            if slot.is_fresh_binding(entry)
                && [source, target]
                    .iter()
                    .all(|old| old.entry.as_ref().is_none_or(|old| !old.ptr_eq(entry))) =>
        {
            Ok(Some(entry.clone()))
        }
        SlotAfter::Absent | SlotAfter::Indeterminate => Ok(None),
        SlotAfter::New(_) => Err(()),
    };
    let first = select(source, &outcome.effect.source);
    let second = select(target, &outcome.effect.target);
    let (first, second) = match (first, second) {
        (Ok(first), Ok(second))
            if if same_slot {
                match (&first, &second) {
                    (Some(a), Some(b)) => a.ptr_eq(b),
                    (None, None) => true,
                    _ => false,
                }
            } else {
                !first
                    .as_ref()
                    .zip(second.as_ref())
                    .is_some_and(|(a, b)| a.ptr_eq(b))
            } =>
        {
            (first, second)
        }
        (first, second) => {
            let retired = mem::replace(
                &mut outcome.effect,
                RenameEffect {
                    source: SlotAfter::Indeterminate,
                    target: SlotAfter::Indeterminate,
                },
            );
            txn.defer(move || drop((retired, first, second)));
            (None, None)
        }
    };
    let mut unknown_source = matches!(outcome.effect.source, SlotAfter::Indeterminate);
    let mut unknown_target = matches!(outcome.effect.target, SlotAfter::Indeterminate);
    if same_slot && (unknown_source || unknown_target) {
        unknown_source = true;
        unknown_target = true;
    }
    let (first, second) = if same_slot && unknown_source {
        (None, None)
    } else {
        (first, second)
    };
    if unknown_source || unknown_target {
        outcome.status = Err(VfsError::Io);
    }

    for (old, unknown) in [(source, unknown_source), (target, unknown_target)] {
        let Some(entry) = &old.entry else { continue };
        let destination = [(source, &first), (target, &second)]
            .into_iter()
            .find(|(_, winner)| winner.as_ref().is_some_and(|winner| winner.ptr_eq(entry)));
        if let Some((destination, _)) = destination {
            if !entry.is_linked_at(&destination.parent, destination.key.as_str()) {
                let retired = entry.relocate(
                    destination.parent.clone(),
                    destination.key.0.clone(),
                    destination.policy,
                );
                txn.defer(move || drop(retired));
            }
        } else {
            // An unconfirmed slot might still contain the old binding.
            entry.end_binding(unknown || unknown_source || unknown_target);
            retire_directory(txn, entry);
        }
    }
    let publish = |txn: &mut NamespaceWrite<'_>,
                   slot: &CanonicalSlot<'_>,
                   next: Option<DirEntry>,
                   unknown| {
        if !unknown
            && match (&slot.entry, &next) {
                (Some(old), Some(next)) => old.ptr_eq(next),
                (None, None) => true,
                _ => false,
            }
        {
            return;
        }
        slot.publish(txn, next, unknown);
    };
    publish(txn, source, first, unknown_source);
    if !same_slot {
        publish(txn, target, second, unknown_target);
    }
}

fn retire_directory(txn: &mut NamespaceWrite<'_>, entry: &DirEntry) {
    let entry = entry.clone();
    txn.defer(move || {
        if let Ok(dir) = entry.as_dir() {
            dir.clear_cached_entries();
        }
    });
}

fn publish_install(
    txn: &mut NamespaceWrite<'_>,
    slot: &CanonicalSlot<'_>,
    outcome: &mut NamespaceOutcome<InstallEffect>,
) {
    match &outcome.effect {
        InstallEffect::Installed(entry) if slot.is_fresh_binding(entry) => {
            slot.publish(txn, Some(entry.clone()), false);
        }
        InstallEffect::Installed(_) | InstallEffect::Indeterminate => {
            slot.publish(txn, None, true);
            let retired = mem::replace(&mut outcome.effect, InstallEffect::Indeterminate);
            txn.defer(move || drop(retired));
            outcome.status = Err(VfsError::Io);
        }
        InstallEffect::Unchanged if outcome.status.is_ok() => {
            outcome.status = Err(VfsError::Io);
        }
        InstallEffect::Unchanged => {}
    }
}

fn publish_remove(
    txn: &mut NamespaceWrite<'_>,
    slot: &CanonicalSlot<'_>,
    entry: &DirEntry,
    outcome: &mut NamespaceOutcome<RemoveEffect>,
) {
    match &outcome.effect {
        RemoveEffect::Removed => {
            entry.disconnect();
            slot.publish(txn, None, false);
            retire_directory(txn, entry);
        }
        RemoveEffect::Revealed(next) if slot.is_fresh_binding(next) => {
            entry.disconnect();
            slot.publish(txn, Some(next.clone()), false);
            retire_directory(txn, entry);
        }
        RemoveEffect::Indeterminate | RemoveEffect::Revealed(_) => {
            entry.end_binding(true);
            slot.publish(txn, None, true);
            retire_directory(txn, entry);
            let retired = mem::replace(&mut outcome.effect, RemoveEffect::Indeterminate);
            txn.access().defer_drop(retired);
            outcome.status = Err(VfsError::Io);
        }
        RemoveEffect::Unchanged if outcome.status.is_ok() => {
            outcome.status = Err(VfsError::Io);
        }
        RemoveEffect::Unchanged => {}
    }
}

fn check_rename(
    source: &CanonicalSlot<'_>,
    target: &CanonicalSlot<'_>,
    options: RenameOptions,
) -> VfsResult<bool> {
    if !ptr::addr_eq(source.parent.filesystem(), target.parent.filesystem()) {
        return Err(VfsError::CrossesDevices);
    }
    let from = source.entry.as_ref().ok_or(VfsError::NotFound)?;
    let to = target.entry.as_ref();
    if options.no_replace() && to.is_some() {
        return Err(VfsError::AlreadyExists);
    }
    if options.exchange() && to.is_none() {
        return Err(VfsError::NotFound);
    }
    let no_op = !options.whiteout()
        && to.is_some_and(|to| {
            if from.ptr_eq(to) {
                source.spelling == target.spelling || options.exchange()
            } else {
                !options.exchange() && !from.is_dir() && !to.is_dir() && from.inode() == to.inode()
            }
        });
    Ok(no_op)
}

mod asynchronous;
