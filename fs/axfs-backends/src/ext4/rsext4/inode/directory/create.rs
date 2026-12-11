//! Lossless regular-create boundary pending a shared VFS uncertain-effect carrier.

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
/// This is intentionally not converted into `VfsResult<InstalledEntry>`:
/// that legacy carrier cannot distinguish uncertainty or failed post-install
/// pin acquisition from a failure known to leave no entry.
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
