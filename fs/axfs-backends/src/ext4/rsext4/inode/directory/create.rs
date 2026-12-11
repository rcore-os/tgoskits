//! Lossless regular-create evidence and its shared VFS effect conversion.

use alloc::sync::Arc;

use axfs_ng_vfs::{CreateAttr, DirEntry, VfsResult, path::ValidatedName};
use rsext4::{CreateEffect, DirectoryEntryType, FileName, FilePermissions};

use super::{Inode, LocatedInode};
use crate::ext4::rsext4::{Ext4Filesystem, util::into_vfs_err};

/// Exact evidence from one regular create on the retained filesystem owner.
///
/// `Installed` always retains its identity, including when pin acquisition or
/// completion failed. `entry` is `Some(Ok(_))` only with an allocation pin,
/// `Some(Err(_))` if pin acquisition failed, and `None` for other effects.
/// `Unknown` must not update an exact-name cache or be retried as uncommitted.
/// The core generations are snapshots, not newly invented allocation epochs.
///
/// The shared conversion uses `CreateOutcome`, not a bare legacy
/// `VfsResult<InstalledEntry>`, preserving uncertainty and post-install pin
/// failure until the VFS has synchronized its cache and terminal status.
#[must_use]
pub struct RegularCreateOutcome<'a> {
    pub owner: Arc<Ext4Filesystem>,
    pub effect: CreateEffect<'a>,
    pub entry: Option<VfsResult<DirEntry>>,
    /// Core completion followed, when successful, by directory sync policy.
    /// Neither success nor failure changes the already observed effect.
    pub completion: VfsResult<()>,
}

impl Inode {
    /// Executes regular create with exact core evidence and a stable inode pin.
    ///
    /// This is an ext4-specific boundary, not native-missing admission. It
    /// acquires the existing namespace owner only for each mutation attempt;
    /// it does not retain a name claim across completion or perform DAC checks.
    /// The caller must retain its own name/policy scope for cache publication.
    /// No name/inode lookup is used to recover a missing effect.
    pub fn create_regular_with_effect<'a>(
        &self,
        name: ValidatedName<'a>,
        attr: CreateAttr,
    ) -> RegularCreateOutcome<'a> {
        let owner = self.fs().clone();
        let prepared = FileName::new(name.as_str().as_bytes()).and_then(|name| {
            FilePermissions::new(attr.permission.bits()).map(|permissions| (name, permissions))
        });
        let (raw_name, permissions) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                return RegularCreateOutcome {
                    owner,
                    effect: CreateEffect::NotInstalled,
                    entry: None,
                    completion: Err(into_vfs_err(error)),
                };
            }
        };
        let retained = self.lifetime.create_regular_with_effect(
            Self::mutation_context(attr.uid, attr.gid),
            raw_name,
            permissions,
        );
        // Creating/dropping VFS wrappers and all sync work stay outside state.
        let entry = retained.lifetime.map(|lifetime| {
            lifetime.and_then(|lifetime| {
                self.create_entry(
                    LocatedInode {
                        lifetime,
                        file_type: DirectoryEntryType::RegularFile,
                    },
                    name.as_str(),
                )
            })
        });
        let completion = retained
            .completion
            .and_then(|()| self.finish_directory_change());
        RegularCreateOutcome {
            owner,
            effect: retained.effect,
            entry,
            completion,
        }
    }
}

impl RegularCreateOutcome<'_> {
    /// Consume retained evidence, never look up a name/inode to repair a
    /// missing handle. Core journal-pressure retries have already finished.
    pub(crate) fn into_vfs_outcome(self) -> axfs_ng_vfs::CreateOutcome {
        use axfs_ng_vfs::{CreateOutcome, InstalledEntry, VfsError};
        match self.effect {
            CreateEffect::NotInstalled => {
                CreateOutcome::NotInstalled(self.completion.err().unwrap_or(VfsError::BadState))
            }
            CreateEffect::RolledBack(_) => {
                CreateOutcome::RolledBack(self.completion.err().unwrap_or(VfsError::BadState))
            }
            CreateEffect::Installed(_) => match self.entry {
                Some(Ok(entry)) => {
                    if !core::ptr::addr_eq(entry.filesystem(), Arc::as_ptr(&self.owner)) {
                        return CreateOutcome::InstalledWithoutEntry(VfsError::BadState);
                    }
                    CreateOutcome::Installed(InstalledEntry {
                        entry,
                        status: self.completion,
                    })
                }
                Some(Err(error)) => CreateOutcome::InstalledWithoutEntry(error),
                None => CreateOutcome::InstalledWithoutEntry(VfsError::BadState),
            },
            CreateEffect::Unknown(_) => {
                CreateOutcome::Indeterminate(self.completion.err().unwrap_or(VfsError::BadState))
            }
        }
    }
}
