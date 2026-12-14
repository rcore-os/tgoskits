//! Directory mutation, lookup, and per-open directory-reader adaptation.

use alloc::{borrow::ToOwned, boxed::Box, sync::Arc};

use axfs_ng_vfs::{
    CreateAttr, CreateSpec, DirEntry, DirEntrySink, DirMutOps, DirNode, DirNodeOps,
    DirectoryCursor as VfsDirectoryCursor, DirectoryReadState, FileExtentMap as VfsFileExtentMap,
    FileExtentTarget as VfsFileExtentTarget, FileNode, NodeType, Reference,
    RenameOptions as VfsRenameOptions, VfsError, VfsResult, WeakDirEntry,
};
use rsext4::{
    DeviceNumber, FileName, FilePermissions, InodeFlags, MutationContext, SpecialInodeKind,
};

use super::{
    super::{
        fs::{NamespaceChange, OperationGuard, ZeroLinkTransition},
        util::directory_entry_type_to_vfs,
    },
    Inode, LocatedInode, into_vfs_err,
};

mod cursor;
use cursor::{
    core_to_vfs_directory_cursor, normalize_directory_cursor, vfs_to_core_directory_cursor,
};

const DIRECTORY_READ_BATCH_ENTRIES: usize = 128;

struct Ext4DirectoryReadState {
    reader: rsext4::DirectoryReader,
}

impl DirNodeOps for Inode {
    fn negative_cache_generation(&self) -> VfsResult<Option<u64>> {
        // This mount owns exact-byte names and namespace mutation. Unsupported
        // casefold/encryption features are rejected by the core mount checks.
        self.fs().directory_cache_generation(self.number())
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
        let mut reader = self.open_reader()?;
        self.read_dir_with_core_reader(&mut reader, cursor, sink)
    }

    fn open_directory_read_state(&self) -> VfsResult<Box<dyn DirectoryReadState>> {
        let reader = self.open_reader()?;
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
        let _operation = self.fs().admit_operation()?;
        let cursor = self
            .fs()
            .lock()
            .ext4
            .directory_end_cursor(self.number())
            .map_err(into_vfs_err)?;
        Ok(core_to_vfs_directory_cursor(cursor, None))
    }

    fn lookup(&self, name: axfs_ng_vfs::path::ValidatedName<'_>) -> VfsResult<DirEntry> {
        let name = name.as_str();
        if name == "." {
            return self
                .this
                .as_ref()
                .and_then(WeakDirEntry::upgrade)
                .ok_or(VfsError::NotFound);
        }
        if name == ".." {
            return self
                .this
                .as_ref()
                .and_then(WeakDirEntry::upgrade)
                .and_then(|entry| entry.parent())
                .ok_or(VfsError::NotFound);
        }
        self.lookup_entry(name)
    }

    fn mut_ops(&self) -> VfsResult<&dyn DirMutOps> {
        Ok(self)
    }
}

impl DirMutOps for Inode {
    fn create(
        &self,
        name: axfs_ng_vfs::path::ValidatedName<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> VfsResult<DirEntry> {
        let name = name.as_str();
        let raw_name = FileName::new(name.as_bytes()).map_err(into_vfs_err)?;
        let permissions = FilePermissions::new(attr.permission.bits()).map_err(into_vfs_err)?;
        let context = Self::mutation_context(attr.uid, attr.gid);
        let parent = self.number();
        let (_operation, info) =
            self.lifetime
                .mutate_namespace(NamespaceChange::Directory, |state| {
                    let fs = &mut state.ext4;
                    let info = match spec {
                        CreateSpec::Regular => {
                            fs.create_regular_file(context, parent, raw_name, permissions)
                        }
                        CreateSpec::Directory => {
                            fs.create_directory(context, parent, raw_name, permissions)
                        }
                        CreateSpec::Symlink { target } => {
                            fs.create_symlink(context, parent, raw_name, target.as_bytes())
                        }
                        CreateSpec::CharacterDevice(device) => fs.create_special_inode(
                            context,
                            parent,
                            raw_name,
                            permissions,
                            SpecialInodeKind::CharacterDevice(DeviceNumber::new(
                                device.major(),
                                device.minor(),
                            )?),
                        ),
                        CreateSpec::BlockDevice(device) => fs.create_special_inode(
                            context,
                            parent,
                            raw_name,
                            permissions,
                            SpecialInodeKind::BlockDevice(DeviceNumber::new(
                                device.major(),
                                device.minor(),
                            )?),
                        ),
                        CreateSpec::Fifo => fs.create_special_inode(
                            context,
                            parent,
                            raw_name,
                            permissions,
                            SpecialInodeKind::Fifo,
                        ),
                        CreateSpec::Socket => fs.create_special_inode(
                            context,
                            parent,
                            raw_name,
                            permissions,
                            SpecialInodeKind::Socket,
                        ),
                    }?;
                    Ok(LocatedInode {
                        lifetime: state.retain_inode(self.fs(), info.number),
                        file_type: info.file_type(),
                    })
                })?;
        let entry = self.create_entry(info, name)?;
        self.finish_directory_change(None)?;
        Ok(entry)
    }

    fn link(&self, name: &str, node: &DirEntry) -> VfsResult<DirEntry> {
        let target: Arc<Self> = node.downcast().map_err(|_| VfsError::InvalidInput)?;
        if !Arc::ptr_eq(self.fs(), target.fs()) {
            return Err(VfsError::CrossesDevices);
        }
        let raw_name = FileName::new(name.as_bytes()).map_err(into_vfs_err)?;
        let (_operation, info) =
            self.lifetime
                .mutate_namespace(NamespaceChange::Directory, |state| {
                    let info = state
                        .ext4
                        .hard_link(target.number(), self.number(), raw_name)?;
                    Ok(LocatedInode {
                        lifetime: state.retain_inode(self.fs(), info.number),
                        file_type: info.file_type(),
                    })
                })?;
        let entry = self.create_entry(info, name)?;
        self.finish_directory_change(None)?;
        Ok(entry)
    }

    fn unlink(&self, name: &str, is_dir: bool) -> VfsResult<()> {
        #[cfg(feature = "vfs")]
        {
            // Release closed, clean cache owners before another orphan-chain
            // mutation. Drop the state lock before pruning: the final cache
            // owner may reap its inode when dropped.
            let has_orphans = self.fs().lock().has_pending_reaps();
            if has_orphans {
                self.fs().cache.prune_unused();
            }
        }
        let raw_name = FileName::new(name.as_bytes()).map_err(into_vfs_err)?;
        let scope = if is_dir {
            NamespaceChange::Topology
        } else {
            NamespaceChange::Directory
        };
        let (operation, transition) = self.lifetime.mutate_namespace(scope, |state| {
            let info = state
                .ext4
                .lookup_child(self.number(), raw_name)?
                .ok_or_else(rsext4::Ext4Error::not_found)?;
            let target_is_dir = info.is_directory();
            match (target_is_dir, is_dir) {
                (true, false) => return Err(rsext4::Ext4Error::is_dir()),
                (false, true) => return Err(rsext4::Ext4Error::not_dir()),
                _ => {}
            }
            let outcome = if target_is_dir {
                state.ext4.remove_empty_directory(self.number(), raw_name)
            } else {
                state.ext4.unlink(self.number(), raw_name)
            }?;
            Ok(if outcome.requires_reap() {
                state.publish_zero_link_transition(outcome.inode)
            } else {
                ZeroLinkTransition::None
            })
        })?;
        self.finish_removal(operation, transition, None)
    }

    fn rename(
        &self,
        src_name: &str,
        dst_dir: &DirNode,
        dst_name: &str,
        options: VfsRenameOptions,
    ) -> VfsResult<()> {
        #[cfg(feature = "vfs")]
        {
            let has_orphans = self.fs().lock().has_pending_reaps();
            if has_orphans {
                self.fs().cache.prune_unused();
            }
        }
        let dst_dir: Arc<Self> = dst_dir.downcast().map_err(|_| VfsError::InvalidInput)?;
        if !Arc::ptr_eq(self.fs(), dst_dir.fs()) {
            return Err(VfsError::CrossesDevices);
        }
        let src_name = FileName::new(src_name.as_bytes()).map_err(into_vfs_err)?;
        let dst_name = FileName::new(dst_name.as_bytes()).map_err(into_vfs_err)?;
        let core_options = match (options.no_replace(), options.exchange(), options.whiteout()) {
            (false, false, false) => rsext4::RenameOptions::REPLACE,
            (true, false, false) => rsext4::RenameOptions::NO_REPLACE,
            (false, true, false) => rsext4::RenameOptions::EXCHANGE,
            (false, false, true) => rsext4::RenameOptions::WHITEOUT,
            (true, false, true) => rsext4::RenameOptions::WHITEOUT_NO_REPLACE,
            _ => return Err(VfsError::InvalidInput),
        };
        let (operation, transition) =
            self.lifetime
                .mutate_namespace(NamespaceChange::Topology, |state| {
                    state.ensure_linked_parent(dst_dir.number())?;
                    let outcome = state.ext4.rename(
                        self.number(),
                        src_name,
                        dst_dir.number(),
                        dst_name,
                        core_options,
                    )?;
                    Ok(
                        match outcome.replaced.filter(|outcome| outcome.requires_reap()) {
                            Some(outcome) => state.publish_zero_link_transition(outcome.inode),
                            None => ZeroLinkTransition::None,
                        },
                    )
                })?;
        self.finish_removal(operation, transition, Some(&dst_dir))
    }
}

impl Inode {
    fn open_reader(&self) -> VfsResult<rsext4::DirectoryReader> {
        let _operation = self.fs().admit_operation()?;
        self.fs()
            .lock()
            .ext4
            .open_directory_reader(self.number())
            .map_err(into_vfs_err)
    }

    fn finish_removal(
        &self,
        operation: OperationGuard<'_>,
        transition: ZeroLinkTransition,
        destination: Option<&Self>,
    ) -> VfsResult<()> {
        if let ZeroLinkTransition::Reap(claim) = transition {
            self.fs().reap_admitted(claim)?;
        }
        let result = self.finish_directory_change(destination);
        // Cache retirement can synchronously drop the final inode and start
        // another reap. Do not nest admission across a remount pause. Publish
        // the zero link even if synchronous persistence failed.
        drop(operation);
        if let ZeroLinkTransition::MarkCacheUnlinked(_) = transition {
            self.fs().finish_zero_link(transition)?;
        }
        result
    }

    fn create_entry(&self, located: LocatedInode, name: &str) -> VfsResult<DirEntry> {
        let name = name.to_owned();
        let reference = Reference::new(
            self.this.as_ref().and_then(WeakDirEntry::upgrade),
            name.clone(),
        );
        Ok(
            if located.file_type == rsext4::DirectoryEntryType::Directory {
                DirEntry::new_dir(
                    |this| DirNode::new(Inode::new(located.lifetime, Some(this))),
                    reference,
                )
            } else {
                let node = Inode::new(located.lifetime, None);
                match directory_entry_type_to_vfs(located.file_type) {
                    NodeType::Symlink => DirEntry::new_symlink(node, reference),
                    NodeType::RegularFile => DirEntry::new_file(FileNode::new(node), reference),
                    special => DirEntry::new_special(
                        node,
                        special
                            .try_into()
                            .map_err(|_| VfsError::FilesystemCorrupted)?,
                        reference,
                    ),
                }
            },
        )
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
                // Admit each I/O batch, never a caller-provided sink callback.
                let _operation = self.fs().admit_operation()?;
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
