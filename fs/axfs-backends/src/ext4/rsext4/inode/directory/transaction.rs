//! Translate lock-owned ext4 effects into operations on the VFS's selected slots.

use alloc::{borrow::ToOwned, sync::Arc};

use axfs_ng_vfs::{
    CanonicalSlot, CreateAttr, CreateSpec, DirEntry, DirNodeOps, InstallEffect, NamespaceAccess,
    NamespaceDirMutOps, NamespaceOutcome, NamespaceWrite, NodeType, Reference, RemoveEffect,
    RenameEffect, RenameOptions, SlotAfter, VfsError, VfsResult,
};
use rsext4::{
    CreateEffect, CreateOutcome, DeviceNumber, Ext4Error, FileName, FilePermissions, InodeNumber,
    RenameMutationEffect, SpecialInodeKind,
};

use super::{Inode, NamespaceChange, ZeroLinkTransition, into_vfs_err};
use crate::ext4::rsext4::MountedExt4;

impl NamespaceDirMutOps for Inode {
    fn create_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> NamespaceOutcome<InstallEffect> {
        let setup = || {
            let permissions = FilePermissions::new(attr.permission.bits()).map_err(into_vfs_err)?;
            let special = match spec {
                CreateSpec::CharacterDevice(device) => Some(SpecialInodeKind::CharacterDevice(
                    DeviceNumber::new(device.major(), device.minor()).map_err(into_vfs_err)?,
                )),
                CreateSpec::BlockDevice(device) => Some(SpecialInodeKind::BlockDevice(
                    DeviceNumber::new(device.major(), device.minor()).map_err(into_vfs_err)?,
                )),
                CreateSpec::Fifo => Some(SpecialInodeKind::Fifo),
                CreateSpec::Socket => Some(SpecialInodeKind::Socket),
                _ => None,
            };
            Ok((permissions, special))
        };
        let (permissions, special) = match setup() {
            Ok(value) => value,
            Err(error) => return NamespaceOutcome::rejected(InstallEffect::Unchanged, error),
        };
        let context = Self::mutation_context(attr.uid, attr.gid);
        let parent = self.number();
        self.install_in(txn, slot, spec.node_type(), |fs, name| {
            if let Some(kind) = special {
                return fs.create_special_inode_with_effect(
                    context,
                    parent,
                    name,
                    permissions,
                    kind,
                );
            }
            match spec {
                CreateSpec::Regular => {
                    fs.create_regular_file_with_effect(context, parent, name, permissions)
                }
                CreateSpec::Directory => {
                    fs.create_directory_with_effect(context, parent, name, permissions)
                }
                CreateSpec::Symlink { target } => {
                    fs.create_symlink_with_effect(context, parent, name, target.as_bytes())
                }
                _ => unreachable!("special types were resolved before the native attempt"),
            }
        })
    }

    fn link_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
        source: &DirEntry,
    ) -> NamespaceOutcome<InstallEffect> {
        let Ok(target) = source.downcast::<Self>() else {
            return NamespaceOutcome::rejected(InstallEffect::Unchanged, VfsError::InvalidInput);
        };
        if !Arc::ptr_eq(self.fs(), target.fs()) {
            return NamespaceOutcome::rejected(InstallEffect::Unchanged, VfsError::CrossesDevices);
        }
        self.install_in(txn, slot, source.node_type(), |fs, name| {
            fs.hard_link_with_effect(target.number(), self.number(), name)
        })
    }

    fn unlink_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
    ) -> NamespaceOutcome<RemoveEffect> {
        let mut run = || {
            self.check_namespace_access(txn.access())?;
            let entry = slot.entry().ok_or(VfsError::NotFound)?;
            let name = native_name(slot)?;
            let (outcome, zero_link) = self.lifetime.mutate_namespace(
                if entry.is_dir() {
                    NamespaceChange::Topology
                } else {
                    NamespaceChange::Directory
                },
                |state| {
                    let raw = if entry.is_dir() {
                        state
                            .ext4
                            .remove_empty_directory_with_effect(self.number(), name)
                    } else {
                        state.ext4.unlink_with_effect(self.number(), name)
                    };
                    let (effect, zero_link) = match raw.effect {
                        rsext4::RemoveEffect::Removed(removed) => {
                            let zero_link = if removed.requires_reap() {
                                state.publish_zero_link_transition(removed.inode)
                            } else {
                                ZeroLinkTransition::None
                            };
                            let effect = if entry.inode() == removed.inode.as_u64() {
                                RemoveEffect::Removed
                            } else {
                                RemoveEffect::Indeterminate
                            };
                            (effect, zero_link)
                        }
                        rsext4::RemoveEffect::Unchanged => {
                            return Err(missing_mutation(raw.completion));
                        }
                        rsext4::RemoveEffect::Indeterminate => {
                            (RemoveEffect::Indeterminate, ZeroLinkTransition::None)
                        }
                    };
                    Ok((
                        NamespaceOutcome {
                            effect,
                            status: raw.completion.map_err(into_vfs_err),
                        },
                        zero_link,
                    ))
                },
            )?;
            let mut outcome = outcome;
            self.defer_abort_persistence(txn, outcome.status);
            let retirement = self.finish_transaction_retirement(txn, zero_link);
            outcome.status = outcome
                .status
                .and(retirement)
                .and_then(|()| match outcome.effect {
                    RemoveEffect::Removed => self.finish_directory_change(),
                    _ => Err(VfsError::Io),
                });
            Ok(outcome)
        };
        run().unwrap_or_else(|error| NamespaceOutcome::rejected(RemoveEffect::Unchanged, error))
    }

    fn rename_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        source: &CanonicalSlot<'_>,
        target: &CanonicalSlot<'_>,
        options: RenameOptions,
    ) -> NamespaceOutcome<RenameEffect> {
        let mut run = || {
            self.check_namespace_access(txn.access())?;
            let destination = target.directory().downcast::<Self>()?;
            if !Arc::ptr_eq(self.fs(), destination.fs()) {
                return Err(VfsError::CrossesDevices);
            }
            if options.whiteout() {
                return Err(VfsError::OperationNotSupported);
            }
            let core_options = Self::core_rename_options(options)?;
            let old_name = native_name(source)?;
            let new_name = native_name(target)?;
            let (mut outcome, zero_link) =
                self.lifetime
                    .mutate_namespace(NamespaceChange::Topology, |state| {
                        state.ensure_linked_parent(destination.number())?;
                        let raw = state.ext4.rename_with_effect(
                            self.number(),
                            old_name,
                            destination.number(),
                            new_name,
                            core_options,
                        );
                        let (effect, zero_link) = match raw.effect {
                            RenameMutationEffect::Known(native) => {
                                // Only a proven unchanged attempt can ask JBD2 for progress
                                // and replay. Never collapse a known move into a retry.
                                if native.effect == rsext4::RenameEffect::Unchanged {
                                    raw.completion?;
                                }
                                let zero_link = native
                                    .replaced
                                    .filter(|removed| removed.requires_reap())
                                    .map_or(ZeroLinkTransition::None, |removed| {
                                        state.publish_zero_link_transition(removed.inode)
                                    });
                                (rename_effect(source, target, native), zero_link)
                            }
                            RenameMutationEffect::Indeterminate => {
                                (uncertain_rename(), ZeroLinkTransition::None)
                            }
                        };
                        Ok((
                            NamespaceOutcome {
                                effect,
                                status: raw.completion.map_err(into_vfs_err),
                            },
                            zero_link,
                        ))
                    })?;
            self.defer_abort_persistence(txn, outcome.status);
            let retirement = self.finish_transaction_retirement(txn, zero_link);
            outcome.status = outcome.status.and(retirement).and_then(|()| {
                if matches!(outcome.effect.source, SlotAfter::Indeterminate) {
                    return Err(VfsError::Io);
                }
                self.finish_rename_change(&destination)
            });
            Ok(outcome)
        };
        run().unwrap_or_else(|error| NamespaceOutcome::rejected(unchanged_rename(target), error))
    }
}

impl Inode {
    pub(super) fn check_namespace_access(&self, access: NamespaceAccess<'_>) -> VfsResult<()> {
        access.check_domain(
            self.namespace_domain()
                .ok_or(VfsError::OperationNotSupported)?,
        )
    }

    fn install_in<'a>(
        &self,
        txn: &mut NamespaceWrite<'_>,
        slot: &'a CanonicalSlot<'_>,
        kind: NodeType,
        mut install: impl FnMut(&mut MountedExt4, FileName<'a>) -> CreateOutcome<'a>,
    ) -> NamespaceOutcome<InstallEffect> {
        let mut run = || {
            self.check_namespace_access(txn.access())?;
            let name = native_name(slot)?;
            let (lifetime, status) =
                self.lifetime
                    .mutate_namespace(NamespaceChange::Directory, |state| {
                        let raw = install(&mut state.ext4, name);
                        let pinned = match raw.effect {
                            CreateEffect::Installed(entry) => {
                                state.try_retain_installed_inode(self.fs(), entry.inode)
                            }
                            CreateEffect::Unknown(_) => Err(Ext4Error::io()),
                            CreateEffect::NotInstalled | CreateEffect::RolledBack(_) => {
                                return Err(missing_mutation(raw.completion));
                            }
                        };
                        Ok((pinned, raw.completion.map(|_| ()).map_err(into_vfs_err)))
                    })?;
            self.defer_abort_persistence(txn, status);
            let entry = lifetime.map_err(into_vfs_err).and_then(|lifetime| {
                let reference =
                    Reference::new(Some(slot.parent().clone()), slot.key().as_str().to_owned());
                Self::create_bound_entry(lifetime, kind, reference)
            });
            Ok(match entry {
                Ok(entry) => NamespaceOutcome {
                    effect: InstallEffect::Installed(entry),
                    status: status.and_then(|()| self.finish_directory_change()),
                },
                Err(error) => NamespaceOutcome {
                    effect: InstallEffect::Indeterminate,
                    // Installation already happened or could not be excluded.
                    status: status.and(Err(error)),
                },
            })
        };
        run().unwrap_or_else(|error| NamespaceOutcome::rejected(InstallEffect::Unchanged, error))
    }

    fn defer_abort_persistence(&self, txn: &mut NamespaceWrite<'_>, status: VfsResult<()>) {
        if status.is_err() {
            let filesystem = self.fs().clone();
            txn.defer(move || filesystem.persist_latched_abort());
        }
    }

    fn finish_transaction_retirement(
        &self,
        txn: &mut NamespaceWrite<'_>,
        transition: ZeroLinkTransition,
    ) -> VfsResult<()> {
        if let ZeroLinkTransition::MarkCacheUnlinked(inode) = transition {
            // Cache notification can release owners. Do not run it while the
            // VFS writer is held. The native tracker already owns the orphan.
            let filesystem = self.fs().clone();
            txn.defer(move || {
                let _ = filesystem.finish_zero_link(ZeroLinkTransition::MarkCacheUnlinked(inode));
            });
            Ok(())
        } else {
            // In the normal case the selected DirEntry pins the inode, and
            // only its final release can claim the reap.
            self.fs().finish_zero_link(transition)
        }
    }
}

fn native_name<'a>(slot: &'a CanonicalSlot<'_>) -> VfsResult<FileName<'a>> {
    FileName::new(slot.key().as_str().as_bytes()).map_err(into_vfs_err)
}

fn missing_mutation<T>(completion: rsext4::Ext4Result<T>) -> Ext4Error {
    completion
        .err()
        .unwrap_or_else(|| Ext4Error::corrupted().with_operation("namespace:missing_effect"))
}

fn unchanged_rename(target: &CanonicalSlot<'_>) -> RenameEffect {
    RenameEffect {
        source: SlotAfter::Source,
        target: if target.entry().is_some() {
            SlotAfter::Target
        } else {
            SlotAfter::Absent
        },
    }
}

fn uncertain_rename() -> RenameEffect {
    RenameEffect {
        source: SlotAfter::Indeterminate,
        target: SlotAfter::Indeterminate,
    }
}

fn rename_effect(
    source: &CanonicalSlot<'_>,
    target: &CanonicalSlot<'_>,
    native: rsext4::RenameOutcome,
) -> RenameEffect {
    // These checks guard the transaction invariant; inode numbers must never
    // be used to construct a substitute for either preselected dentry.
    let matches_inode = |slot: &CanonicalSlot<'_>, inode: InodeNumber| {
        slot.entry()
            .is_some_and(|entry| entry.inode() == inode.as_u64())
    };
    match native.effect {
        rsext4::RenameEffect::Unchanged => unchanged_rename(target),
        rsext4::RenameEffect::Moved { source: inode }
            if matches_inode(source, inode)
                && target.entry().map(DirEntry::inode)
                    == native.replaced.map(|old| old.inode.as_u64()) =>
        {
            RenameEffect {
                source: SlotAfter::Absent,
                target: SlotAfter::Source,
            }
        }
        rsext4::RenameEffect::Exchanged {
            source: from,
            target: to,
        } if matches_inode(source, from) && matches_inode(target, to) => RenameEffect {
            source: SlotAfter::Target,
            target: SlotAfter::Source,
        },
        _ => uncertain_rename(),
    }
}
