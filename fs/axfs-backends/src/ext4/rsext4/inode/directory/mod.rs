//! Directory mutation, lookup, and per-open directory-reader adaptation.

use alloc::{borrow::ToOwned, boxed::Box, sync::Arc};

use axfs_ng_vfs::{
    DirEntry, DirEntrySink, DirNode, DirNodeOps, DirectoryCursor as VfsDirectoryCursor,
    DirectoryReadState, FileExtentMap as VfsFileExtentMap, FileExtentTarget as VfsFileExtentTarget,
    FileNode, FilesystemOps, NameKey, NamespaceAccess, NamespaceDirMutOps, NodeOps, NodeType,
    Reference, RenameOptions as VfsRenameOptions, VfsError, VfsResult, WeakDirEntry,
};
use rsext4::{FileName, InodeFlags, MutationContext};

use super::{super::util::directory_entry_type_to_vfs, Inode, LocatedInode, into_vfs_err};

mod cursor;
mod transaction;
use cursor::{
    core_to_vfs_directory_cursor, normalize_directory_cursor, vfs_to_core_directory_cursor,
};

const DIRECTORY_READ_BATCH_ENTRIES: usize = 128;

struct Ext4DirectoryReadState {
    reader: rsext4::DirectoryReader,
}

impl DirNodeOps for Inode {
    fn namespace_domain(&self) -> Option<&Arc<axfs_ng_vfs::VfsDomain>> {
        Some(self.fs().domain())
    }

    fn lookup_in(&self, access: NamespaceAccess<'_>, key: &NameKey) -> VfsResult<DirEntry> {
        self.check_namespace_access(access)?;
        // The local read/refresh protocol never acquires a VFS domain guard.
        self.lookup_entry(key.as_str())
    }

    fn namespace_mut_ops(&self) -> VfsResult<&dyn NamespaceDirMutOps> {
        Ok(self)
    }

    fn map_extents(
        &self,
        offset: u64,
        len: u64,
        target: VfsFileExtentTarget,
        extent_limit: usize,
    ) -> VfsResult<VfsFileExtentMap> {
        self.inspect_extents(offset, len, target, extent_limit)
    }

    fn read_dir(
        &self,
        cursor: VfsDirectoryCursor,
        sink: &mut dyn DirEntrySink,
    ) -> VfsResult<usize> {
        let mut reader = self
            .fs()
            .lock()
            .ext4
            .open_directory_reader(self.number())
            .map_err(into_vfs_err)?;
        self.read_dir_with_core_reader(&mut reader, cursor, sink)
    }

    fn open_directory_read_state(&self) -> VfsResult<Box<dyn DirectoryReadState>> {
        let reader = self
            .fs()
            .lock()
            .ext4
            .open_directory_reader(self.number())
            .map_err(into_vfs_err)?;
        Ok(Box::new(Ext4DirectoryReadState { reader }))
    }

    fn read_dir_with_state(
        &self,
        state: &mut dyn DirectoryReadState,
        cursor: VfsDirectoryCursor,
        sink: &mut dyn DirEntrySink,
    ) -> VfsResult<usize> {
        let state = state
            .as_any_mut()
            .downcast_mut::<Ext4DirectoryReadState>()
            .ok_or(VfsError::InvalidInput)?;
        if state.reader.directory() != self.number() {
            return Err(VfsError::InvalidInput);
        }
        self.read_dir_with_core_reader(&mut state.reader, cursor, sink)
    }

    fn directory_end_cursor(&self) -> VfsResult<VfsDirectoryCursor> {
        let cursor = self
            .fs()
            .lock()
            .ext4
            .directory_end_cursor(self.number())
            .map_err(into_vfs_err)?;
        Ok(core_to_vfs_directory_cursor(cursor, None))
    }

    fn lookup(&self, _name: axfs_ng_vfs::path::ValidatedName<'_>) -> VfsResult<DirEntry> {
        // The transitional VFS trait still requires a legacy hook. An ext4
        // lookup must carry NamespaceAccess rather than bypass the domain.
        Err(VfsError::OperationNotSupported)
    }
}

impl Inode {
    fn core_rename_options(options: VfsRenameOptions) -> VfsResult<rsext4::RenameOptions> {
        Ok(
            match (options.no_replace(), options.exchange(), options.whiteout()) {
                (false, false, false) => rsext4::RenameOptions::REPLACE,
                (true, false, false) => rsext4::RenameOptions::NO_REPLACE,
                (false, true, false) => rsext4::RenameOptions::EXCHANGE,
                (false, false, true) => rsext4::RenameOptions::WHITEOUT,
                (true, false, true) => rsext4::RenameOptions::WHITEOUT_NO_REPLACE,
                _ => return Err(VfsError::InvalidInput),
            },
        )
    }

    fn finish_rename_change(&self, dst_dir: &Self) -> VfsResult<()> {
        if !self.fs().background_writeback_enabled()
            || self.writeback_policy()?.syncs_directory()
            || dst_dir.writeback_policy()?.syncs_directory()
        {
            self.fs().sync_to_disk()?;
        }
        Ok(())
    }

    fn create_entry(&self, located: LocatedInode, name: &str) -> VfsResult<DirEntry> {
        let name = name.to_owned();
        let reference = Reference::new(
            self.this.as_ref().and_then(WeakDirEntry::upgrade),
            name.clone(),
        );
        Self::create_bound_entry(
            located.lifetime,
            directory_entry_type_to_vfs(located.file_type),
            reference,
        )
    }

    fn create_bound_entry(
        lifetime: super::InodeLifetime,
        node_type: NodeType,
        reference: Reference,
    ) -> VfsResult<DirEntry> {
        Ok(match node_type {
            NodeType::Directory => DirEntry::new_dir(
                |this| DirNode::new(Inode::new(lifetime, Some(this))),
                reference,
            ),
            NodeType::Symlink => DirEntry::new_symlink(Inode::new(lifetime, None), reference),
            NodeType::RegularFile => {
                DirEntry::new_file(FileNode::new(Inode::new(lifetime, None)), reference)
            }
            special => {
                let kind = special
                    .try_into()
                    .map_err(|_| VfsError::FilesystemCorrupted)?;
                DirEntry::new_special(Inode::new(lifetime, None), kind, reference)
            }
        })
    }

    const fn mutation_context(uid: u32, gid: u32) -> MutationContext {
        MutationContext::new(uid, gid, 0, 0)
    }

    fn lookup_entry(&self, name: &str) -> VfsResult<DirEntry> {
        let raw_name = FileName::new(name.as_bytes()).map_err(into_vfs_err)?;
        let located = self.lifetime.lookup(raw_name)?.ok_or(VfsError::NotFound)?;
        self.create_entry(located, name)
    }

    fn read_dir_with_core_reader(
        &self,
        reader: &mut rsext4::DirectoryReader,
        cursor: VfsDirectoryCursor,
        sink: &mut dyn DirEntrySink,
    ) -> VfsResult<usize> {
        let mut next_cursor = cursor;
        let mut count = 0usize;
        loop {
            let (entries, change_attribute) = {
                let mut state = self.fs().lock();
                let inode = state.ext4.inode(self.number()).map_err(into_vfs_err)?;
                next_cursor = normalize_directory_cursor(next_cursor, inode.change_attribute);
                let core_cursor = vfs_to_core_directory_cursor(
                    next_cursor,
                    inode.flags.contains(InodeFlags::DIRECTORY_INDEX),
                )?;
                let entries = state
                    .ext4
                    .read_directory_with_reader(reader, core_cursor, DIRECTORY_READ_BATCH_ENTRIES)
                    .map_err(into_vfs_err)?;
                (entries, inode.change_attribute)
            };
            if entries.is_empty() {
                return Ok(count);
            }
            for entry in entries {
                next_cursor =
                    core_to_vfs_directory_cursor(entry.next_cursor, Some(change_attribute));
                if !sink.accept(
                    &entry.name,
                    entry.inode.as_u64(),
                    directory_entry_type_to_vfs(entry.file_type),
                    next_cursor,
                ) {
                    return Ok(count);
                }
                count += 1;
            }
        }
    }
}
