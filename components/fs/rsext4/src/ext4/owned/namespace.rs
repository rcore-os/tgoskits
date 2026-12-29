//! Atomic directory-entry creation, linking, removal and rename.

use super::*;
use crate::file::{
    CreateEffect, NamespaceOutcome, RemoveEffect, RenameMutationEffect, link_inode_at_with_effect,
    rename_inode_at_with_effect, unlink_empty_directory_at_with_effect,
    unlink_inode_at_with_effect,
};

/// Completion and exact installation evidence from one create or hard link.
pub type CreateOutcome<'a> = NamespaceOutcome<CreateEffect<'a>, InodeInfo>;

impl<D, E, O, W> Ext4<D, MountedServices<E, O, W>>
where
    D: BlockIo,
    E: crate::runtime::EntropySource,
    O: Observer,
    W: crate::runtime::Delay,
{
    /// Creates an empty regular file below an already resolved directory.
    pub fn create_regular_file(
        &mut self,
        context: MutationContext,
        parent: InodeNumber,
        name: FileName<'_>,
        permissions: FilePermissions,
    ) -> Ext4Result<InodeInfo> {
        self.create_regular_file_with_effect(context, parent, name, permissions)
            .completion
    }

    /// Creates an empty regular file and reports the actual installed entry.
    ///
    /// The effect is captured under the mounted owner's exclusive access.
    /// The embedding filesystem must retain its own namespace exclusion and
    /// any required inode lifetime pins after this call returns.
    pub fn create_regular_file_with_effect<'a>(
        &mut self,
        context: MutationContext,
        parent: InodeNumber,
        name: FileName<'a>,
        permissions: FilePermissions,
    ) -> CreateOutcome<'a> {
        self.install_with_effect("inode:create", |fs, device| {
            create_inode_at_with_effect(
                device,
                fs,
                CreateEntryRequest {
                    parent,
                    name,
                    mode: Ext4Inode::S_IFREG | permissions.masked_by(context.umask),
                    uid: context.uid,
                    gid: context.gid,
                },
                CreateInodePayload::Empty,
                Ext4DirEntry2::EXT4_FT_REG_FILE,
            )
        })
    }

    /// Creates a character device, block device, FIFO, or socket inode.
    pub fn create_special_inode(
        &mut self,
        context: MutationContext,
        parent: InodeNumber,
        name: FileName<'_>,
        permissions: FilePermissions,
        kind: SpecialInodeKind,
    ) -> Ext4Result<InodeInfo> {
        self.create_special_inode_with_effect(context, parent, name, permissions, kind)
            .completion
    }

    /// Creates a special inode and reports the actual installed entry.
    pub fn create_special_inode_with_effect<'a>(
        &mut self,
        context: MutationContext,
        parent: InodeNumber,
        name: FileName<'a>,
        permissions: FilePermissions,
        kind: SpecialInodeKind,
    ) -> CreateOutcome<'a> {
        self.install_with_effect("inode:create_special", |fs, device| {
            create_inode_at_with_effect(
                device,
                fs,
                CreateEntryRequest {
                    parent,
                    name,
                    mode: kind.inode_type() | permissions.masked_by(context.umask),
                    uid: context.uid,
                    gid: context.gid,
                },
                kind.payload(),
                kind.directory_entry_type(),
            )
        })
    }

    /// Creates a symbolic link below a resolved directory.
    pub fn create_symlink(
        &mut self,
        context: MutationContext,
        parent: InodeNumber,
        name: FileName<'_>,
        target: &[u8],
    ) -> Ext4Result<InodeInfo> {
        self.create_symlink_with_effect(context, parent, name, target)
            .completion
    }

    /// Creates a symbolic link and reports the actual installed entry.
    pub fn create_symlink_with_effect<'a>(
        &mut self,
        context: MutationContext,
        parent: InodeNumber,
        name: FileName<'a>,
        target: &[u8],
    ) -> CreateOutcome<'a> {
        self.install_with_effect("symlink:create", |fs, device| {
            create_inode_at_with_effect(
                device,
                fs,
                CreateEntryRequest {
                    parent,
                    name,
                    mode: Ext4Inode::S_IFLNK | 0o777,
                    uid: context.uid,
                    gid: context.gid,
                },
                CreateInodePayload::Data(target),
                Ext4DirEntry2::EXT4_FT_SYMLINK,
            )
        })
    }

    /// Creates a directory below an already resolved directory.
    pub fn create_directory(
        &mut self,
        context: MutationContext,
        parent: InodeNumber,
        name: FileName<'_>,
        permissions: FilePermissions,
    ) -> Ext4Result<InodeInfo> {
        self.create_directory_with_effect(context, parent, name, permissions)
            .completion
    }

    /// Creates a directory and reports the actual installed entry.
    pub fn create_directory_with_effect<'a>(
        &mut self,
        context: MutationContext,
        parent: InodeNumber,
        name: FileName<'a>,
        permissions: FilePermissions,
    ) -> CreateOutcome<'a> {
        self.install_with_effect("directory:create", |fs, device| {
            create_directory_at_with_effect(
                device,
                fs,
                CreateEntryRequest {
                    parent,
                    name,
                    mode: Ext4Inode::S_IFDIR | permissions.masked_by(context.umask),
                    uid: context.uid,
                    gid: context.gid,
                },
            )
        })
    }

    /// Adds a hard link to a non-directory inode.
    pub fn hard_link(
        &mut self,
        target: InodeNumber,
        parent: InodeNumber,
        name: FileName<'_>,
    ) -> Ext4Result<InodeInfo> {
        self.hard_link_with_effect(target, parent, name).completion
    }

    /// Adds a hard link and reports the installed name of the given inode.
    pub fn hard_link_with_effect<'a>(
        &mut self,
        target: InodeNumber,
        parent: InodeNumber,
        name: FileName<'a>,
    ) -> CreateOutcome<'a> {
        self.install_with_effect("inode:link", |fs, device| {
            link_inode_at_with_effect(
                fs,
                device,
                LinkEntryRequest {
                    parent,
                    name,
                    target,
                },
            )
        })
    }

    fn install_with_effect<'a>(
        &mut self,
        operation: &'static str,
        install: impl FnOnce(
            &mut Ext4FileSystem,
            &mut Jbd2Dev<D>,
        ) -> NamespaceOutcome<CreateEffect<'a>, Ext4Inode>,
    ) -> CreateOutcome<'a> {
        if let Err(error) = self.ensure_writable(operation) {
            return CreateOutcome {
                effect: CreateEffect::NotInstalled,
                completion: Err(error),
            };
        }
        install(&mut self.filesystem, &mut self.device).and_then_completion(|effect, inode| {
            let CreateEffect::Installed(entry) = effect else {
                return Err(Ext4Error::corrupted().with_operation("inode:install_effect"));
            };
            self.inspect_inode(entry.inode, inode)
        })
    }

    /// Removes one non-directory name without reclaiming its inode.
    pub fn unlink(&mut self, parent: InodeNumber, name: FileName<'_>) -> Ext4Result<UnlinkOutcome> {
        self.unlink_with_effect(parent, name).into_unlink_result()
    }

    /// Removes one non-directory name and reports whether it was removed.
    ///
    /// The zero-link inode, if any, remains on the orphan chain. The caller
    /// must only reap it after the final live reference has been released.
    pub fn unlink_with_effect(
        &mut self,
        parent: InodeNumber,
        name: FileName<'_>,
    ) -> NamespaceOutcome<RemoveEffect> {
        self.remove_with_effect("inode:unlink", parent, name, unlink_inode_at_with_effect)
    }

    /// Removes an empty directory without reclaiming its inode.
    pub fn remove_empty_directory(
        &mut self,
        parent: InodeNumber,
        name: FileName<'_>,
    ) -> Ext4Result<UnlinkOutcome> {
        self.remove_empty_directory_with_effect(parent, name)
            .into_unlink_result()
    }

    /// Removes an empty directory and reports the effect on its name.
    ///
    /// Like [`Self::unlink_with_effect`], this does not reap the inode.
    pub fn remove_empty_directory_with_effect(
        &mut self,
        parent: InodeNumber,
        name: FileName<'_>,
    ) -> NamespaceOutcome<RemoveEffect> {
        self.remove_with_effect(
            "directory:remove",
            parent,
            name,
            unlink_empty_directory_at_with_effect,
        )
    }

    fn remove_with_effect(
        &mut self,
        operation: &'static str,
        parent: InodeNumber,
        name: FileName<'_>,
        remove: impl FnOnce(
            &mut Ext4FileSystem,
            &mut Jbd2Dev<D>,
            InodeNumber,
            FileName<'_>,
        ) -> NamespaceOutcome<RemoveEffect>,
    ) -> NamespaceOutcome<RemoveEffect> {
        if let Err(error) = self.ensure_writable(operation) {
            return NamespaceOutcome {
                effect: RemoveEffect::Unchanged,
                completion: Err(error),
            };
        }
        remove(&mut self.filesystem, &mut self.device, parent, name)
    }

    /// Renames or exchanges two raw directory names below resolved parents.
    pub fn rename(
        &mut self,
        old_parent: InodeNumber,
        old_name: FileName<'_>,
        new_parent: InodeNumber,
        new_name: FileName<'_>,
        options: RenameOptions,
    ) -> Ext4Result<RenameOutcome> {
        self.rename_with_effect(old_parent, old_name, new_parent, new_name, options)
            .into_rename_result()
    }

    /// Reports the effect on both names without reaping a replaced inode.
    ///
    /// Confirmed moves and exchanges refer to the original entries resolved
    /// by this operation, never to a second lookup after the transaction.
    pub fn rename_with_effect(
        &mut self,
        old_parent: InodeNumber,
        old_name: FileName<'_>,
        new_parent: InodeNumber,
        new_name: FileName<'_>,
        options: RenameOptions,
    ) -> NamespaceOutcome<RenameMutationEffect> {
        if let Err(error) = self.ensure_writable("inode:rename") {
            return NamespaceOutcome {
                effect: RenameMutationEffect::Known(RenameOutcome::default()),
                completion: Err(error),
            };
        }
        rename_inode_at_with_effect(
            &mut self.filesystem,
            &mut self.device,
            RenameEntryRequest {
                old_parent,
                old_name,
                new_parent,
                new_name,
                options,
            },
        )
    }

    /// Reclaims an orphaned zero-link inode after the VFS releases its final
    /// live reference.
    pub fn reap_unlinked_inode(&mut self, inode: InodeNumber) -> Ext4Result<()> {
        self.ensure_writable("inode:reap_unlinked")?;
        self.writes.ensure_inode_idle(inode)?;
        reap_unlinked_inode(&mut self.filesystem, &mut self.device, inode)
    }
}
