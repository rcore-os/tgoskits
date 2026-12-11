//! Owned inode references spanning VFS publication and independent reads.

use alloc::sync::Arc;

use axfs_ng_vfs::VfsResult;
use rsext4::{CreateEffect, FileName, FilePermissions, InodeNumber, MutationContext};

use super::{AccessGate, Ext4Filesystem, Ext4State, into_vfs_err, namespace::NamespaceChange};

/// A registered reference to one allocated inode on one mount. This owner can
/// exist before its VFS wrapper: an independent metadata read must not rely on
/// a bare inode number while unlink/reap can run on another task.
///
/// Drop outside the mount lock. Release may claim the final orphan and perform
/// sleepable reap; the mount's existing admission and retry rules still apply.
pub(crate) struct InodeLifetime {
    filesystem: Arc<Ext4Filesystem>,
    number: InodeNumber,
    access: Arc<AccessGate>,
}

/// An authoritative namespace result with an already retained allocation.
pub(crate) struct LocatedInode {
    pub(crate) lifetime: InodeLifetime,
    pub(crate) file_type: rsext4::DirectoryEntryType,
}

/// Kept outside generic retry errors so a published/uncertain name is terminal.
pub(crate) struct RetainedRegularCreate<'a> {
    pub(crate) effect: CreateEffect<'a>,
    pub(crate) lifetime: Option<VfsResult<InodeLifetime>>,
    pub(crate) completion: VfsResult<()>,
}

impl<'a> RetainedRegularCreate<'a> {
    fn failed(effect: CreateEffect<'a>, error: axfs_ng_vfs::VfsError) -> Self {
        Self {
            effect,
            lifetime: None,
            completion: Err(error),
        }
    }
}

impl Ext4State {
    /// A retained directory cannot be reaped, but rmdir can have detached it.
    /// The lifetime tracker is the existing authority for that publication;
    /// do not reload inode tables or create another parent-version registry.
    pub(crate) fn ensure_linked_parent(&self, number: InodeNumber) -> rsext4::Ext4Result<()> {
        if self.lifetimes.zero_link.contains(&number) {
            Err(rsext4::Ext4Error::not_found().with_operation("namespace:removed_parent"))
        } else {
            Ok(())
        }
    }

    /// Acquire while the caller still owns the authoritative lookup/create
    /// result. Return the owner out of this critical section before performing
    /// fallible work, invoking callbacks, or constructing VFS directory entries.
    /// `filesystem` must own this state; the caller already holds its guard.
    pub(crate) fn retain_inode(
        &mut self,
        filesystem: &Arc<Ext4Filesystem>,
        number: InodeNumber,
    ) -> InodeLifetime {
        let access = filesystem.inode_access(number);
        self.lifetimes.inc_ref(number);
        InodeLifetime {
            filesystem: filesystem.clone(),
            number,
            access,
        }
    }

    /// Retain a proven allocation, without turning pin failure into absence.
    pub(crate) fn try_retain_installed_inode(
        &mut self,
        filesystem: &Arc<Ext4Filesystem>,
        number: InodeNumber,
    ) -> rsext4::Ext4Result<InodeLifetime> {
        #[cfg(test)]
        super::tests::observe_create_pin()?;
        if self.lifetimes.live_refs.get(&number) == Some(&usize::MAX) {
            return Err(rsext4::Ext4Error::overflow().with_operation("create:pin_reference"));
        }
        // State ownership excludes refcount changes between the check and pin.
        // Existing allocator OOM remains aborting, not a recoverable error.
        Ok(self.retain_inode(filesystem, number))
    }
}

impl InodeLifetime {
    /// Replays only atomic namespace operations, never partial file mutations.
    /// Every attempt re-resolves names under fresh namespace exclusion. The
    /// closure must retain any successful child before releasing mount state.
    pub(crate) fn mutate_namespace<T>(
        &self,
        scope: NamespaceChange,
        mut operation: impl FnMut(&mut Ext4State) -> rsext4::Ext4Result<T>,
    ) -> VfsResult<T> {
        let filesystem = &self.filesystem;
        let _admission = filesystem.admission.enter().map_err(into_vfs_err)?;
        loop {
            let attempt = {
                let _namespace = filesystem.namespace.change(self.number, scope)?;
                filesystem.attempt_admitted_mutation(|state| {
                    state.ensure_linked_parent(self.number)?;
                    operation(state)
                })
            };
            // All namespace and mount guards are gone before committing or
            // persisting an abort. Admission and allocation references remain.
            if let Some(value) = filesystem
                .finish_mutation_attempt(attempt)
                .map_err(into_vfs_err)?
            {
                return Ok(value);
            }
        }
    }

    /// Exact regular-create path. Only proven absence/restoration may enter
    /// journal-pressure replay. Installed/Unknown never become retry errors.
    pub(crate) fn create_regular_with_effect<'a>(
        &self,
        context: MutationContext,
        name: FileName<'a>,
        permissions: FilePermissions,
    ) -> RetainedRegularCreate<'a> {
        use super::mutation::MutationAttempt;

        let filesystem = &self.filesystem;
        let _admission = match filesystem.admission.enter() {
            Ok(admission) => admission,
            Err(error) => {
                return RetainedRegularCreate::failed(
                    CreateEffect::NotInstalled,
                    into_vfs_err(error),
                );
            }
        };
        loop {
            let mut effect = CreateEffect::NotInstalled;
            let attempt = {
                let _namespace = match filesystem
                    .namespace
                    .change(self.number, NamespaceChange::Directory)
                {
                    Ok(namespace) => namespace,
                    Err(error) => return RetainedRegularCreate::failed(effect, error),
                };
                filesystem.attempt_admitted_mutation(|state| {
                    state.ensure_linked_parent(self.number)?;
                    let outcome = state.ext4.create_regular_file_with_effect(
                        context,
                        self.number,
                        name,
                        permissions,
                    );
                    effect = outcome.effect;
                    match effect {
                        CreateEffect::Installed(entry) => {
                            // The authoritative create result and allocation
                            // pin share the namespace/state owner interval.
                            let lifetime = state
                                .try_retain_installed_inode(filesystem, entry.inode)
                                .map_err(into_vfs_err);
                            Ok(RetainedRegularCreate {
                                effect,
                                lifetime: Some(lifetime),
                                completion: outcome.completion.map(|_| ()).map_err(into_vfs_err),
                            })
                        }
                        CreateEffect::Unknown(_) => Ok(RetainedRegularCreate::failed(
                            effect,
                            outcome
                                .completion
                                .err()
                                .map(into_vfs_err)
                                .unwrap_or(axfs_ng_vfs::VfsError::BadState),
                        )),
                        CreateEffect::NotInstalled | CreateEffect::RolledBack(_) => {
                            // This is the only core result admitted to the
                            // existing typed journal-progress retry protocol.
                            Err(outcome.completion.err().unwrap_or_else(|| {
                                rsext4::Ext4Error::corrupted()
                                    .with_operation("create:missing_effect")
                            }))
                        }
                    }
                })
            };
            // No namespace or mount guard survives into recovery, pin drop,
            // device completion, or the caller's VFS wrapper construction.
            match attempt {
                MutationAttempt::Finished(Ok(outcome)) => {
                    if outcome.completion.is_err() {
                        filesystem.persist_latched_abort();
                    }
                    return outcome;
                }
                attempt => match filesystem.finish_mutation_attempt(attempt) {
                    Ok(None) => {}
                    Ok(Some(outcome)) => return outcome,
                    Err(error) => {
                        return RetainedRegularCreate::failed(effect, into_vfs_err(error));
                    }
                },
            }
        }
    }

    /// Lookup and reference acquisition share one namespace publication point.
    /// Later unlink may remove the name, but cannot recycle the selected inode
    /// during its independent metadata load. The VFS cache separately checks
    /// its mutation generation before publishing an in-flight lookup result.
    pub(crate) fn lookup(&self, name: rsext4::FileName<'_>) -> VfsResult<Option<LocatedInode>> {
        let _admission = self.filesystem.admission.enter().map_err(into_vfs_err)?;
        let lifetime = {
            let _namespace = self.filesystem.namespace.lookup(self.number)?;
            let Some(lifetime) = self
                .filesystem
                .lookup_admitted_child(self.number, name)
                .map_err(into_vfs_err)?
            else {
                return Ok(None);
            };
            lifetime
        };
        // On any error this owner is dropped after the mount guard, so its
        // destructor can safely enter the existing zero-link reap protocol.
        let info = self
            .filesystem
            .read_admitted_live_inode_info(lifetime.number)
            .map_err(into_vfs_err)?;
        Ok(Some(LocatedInode {
            lifetime,
            file_type: info.file_type(),
        }))
    }

    /// Inspect while retaining the same allocation across any cold table read.
    pub(crate) fn metadata(&self) -> rsext4::Ext4Result<rsext4::InodeInfo> {
        self.filesystem.read_live_inode_info(self.number)
    }

    pub(crate) fn filesystem(&self) -> &Arc<Ext4Filesystem> {
        &self.filesystem
    }

    pub(crate) fn number(&self) -> InodeNumber {
        self.number
    }

    pub(crate) fn content_access(&self) -> &Arc<AccessGate> {
        &self.access
    }
}

impl Drop for InodeLifetime {
    fn drop(&mut self) {
        let transition = self.filesystem.lock().release_ref_transition(self.number);
        if let Err(error) = self.filesystem.finish_zero_link(transition) {
            log::error!("failed to reap zero-link ext4 inode: {error:?}");
        }
    }
}
