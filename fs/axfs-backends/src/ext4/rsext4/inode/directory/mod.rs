//! Directory mutation, lookup, and per-open directory-reader adaptation.

use alloc::{borrow::ToOwned, boxed::Box, sync::Arc};

use axfs_ng_vfs::{
    CreateAttr, CreateSpec, DirEntry, DirEntrySink, DirMutOps, DirNode, DirNodeOps,
    DirectoryCursor as VfsDirectoryCursor, DirectoryReadState, FileExtentMap as VfsFileExtentMap,
    FileExtentTarget as VfsFileExtentTarget, FileNode, InstalledEntry, NameKey, NamespaceAccess,
    NamespaceDirMutOps, NodeOps, NodeType, Reference, RenameCommit,
    RenameOptions as VfsRenameOptions, UnlinkOutcome, VfsError, VfsResult, WeakDirEntry,
};
use rsext4::{
    DeviceNumber, FileName, FilePermissions, InodeFlags, MutationContext, SpecialInodeKind,
};

use super::{
    super::{
        fs::{NamespaceChange, ZeroLinkTransition},
        util::directory_entry_type_to_vfs,
    },
    Inode, LocatedInode, into_vfs_err,
};

mod create;
pub use create::RegularCreateOutcome;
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
    fn ordered_namespace(&self) -> Option<&Arc<axfs_ng_vfs::NamespaceMutex<()>>> {
        if self.namespace_domain().is_some() {
            return None;
        }
        self.fs().ordered_names.as_ref()
    }

    fn namespace_domain(&self) -> Option<&Arc<axfs_ng_vfs::VfsDomain>> {
        self.fs().namespace_domain.as_ref()
    }

    fn lookup_in(&self, access: NamespaceAccess<'_>, key: &NameKey) -> VfsResult<DirEntry> {
        self.check_namespace_access(access)?;
        // The local read/refresh protocol never acquires a VFS domain guard.
        self.lookup_entry(key.as_str())
    }

    fn namespace_mut_ops(&self) -> VfsResult<&dyn NamespaceDirMutOps> {
        self.namespace_domain()
            .ok_or(VfsError::OperationNotSupported)?;
        Ok(self)
    }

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
        if self.namespace_domain().is_some() {
            return Err(VfsError::OperationNotSupported);
        }
        Ok(self)
    }
}

impl DirMutOps for Inode {
    fn prepare_namespace_retirement(&self) {
        if self.fs().ordered_names.is_some() {
            self.prune_namespace_orphans();
        }
    }

    fn create(
        &self,
        name: axfs_ng_vfs::path::ValidatedName<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> VfsResult<DirEntry> {
        self.create_with_outcome(name, spec, attr)?.into_result()
    }

    fn create_regular_with_outcome(
        &self,
        name: axfs_ng_vfs::path::ValidatedName<'_>,
        attr: CreateAttr,
    ) -> axfs_ng_vfs::CreateOutcome {
        let outcome: super::RegularCreateOutcome<'_> = self.create_regular_with_effect(name, attr);
        outcome.into_vfs_outcome()
    }

    fn create_with_outcome(
        &self,
        name: axfs_ng_vfs::path::ValidatedName<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> VfsResult<InstalledEntry> {
        if matches!(spec, CreateSpec::Regular) {
            return self
                .create_regular_with_outcome(name, attr)
                .into_legacy_result();
        }
        let name = name.as_str();
        let raw_name = FileName::new(name.as_bytes()).map_err(into_vfs_err)?;
        let permissions = FilePermissions::new(attr.permission.bits()).map_err(into_vfs_err)?;
        let context = Self::mutation_context(attr.uid, attr.gid);
        let parent = self.number();
        let info = self
            .lifetime
            .mutate_namespace(NamespaceChange::Directory, |state| {
                let fs = &mut state.ext4;
                let info = match spec {
                    CreateSpec::Regular => unreachable!("regular create uses its effect boundary"),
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
        Ok(InstalledEntry {
            entry,
            status: self.finish_directory_change(),
        })
    }

    fn link(&self, name: &str, node: &DirEntry) -> VfsResult<DirEntry> {
        self.link_with_outcome(name, node)?.into_result()
    }

    fn link_with_outcome(&self, name: &str, node: &DirEntry) -> VfsResult<InstalledEntry> {
        let target: Arc<Self> = node.downcast().map_err(|_| VfsError::InvalidInput)?;
        if !Arc::ptr_eq(self.fs(), target.fs()) {
            return Err(VfsError::CrossesDevices);
        }
        let raw_name = FileName::new(name.as_bytes()).map_err(into_vfs_err)?;
        let info = self
            .lifetime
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
        Ok(InstalledEntry {
            entry,
            status: self.finish_directory_change(),
        })
    }

    fn unlink(&self, name: &str, is_dir: bool) -> VfsResult<()> {
        self.unlink_with_outcome(name, is_dir).into_result()
    }

    fn unlink_with_outcome(&self, name: &str, is_dir: bool) -> UnlinkOutcome {
        if self.fs().ordered_names.is_none() {
            self.prune_namespace_orphans();
        }
        let raw_name = match FileName::new(name.as_bytes()) {
            Ok(raw_name) => raw_name,
            Err(error) => return UnlinkOutcome::Unchanged(into_vfs_err(error)),
        };
        let scope = if is_dir {
            NamespaceChange::Topology
        } else {
            NamespaceChange::Directory
        };
        let committed = self.lifetime.mutate_namespace(scope, |state| {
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
        });
        let transition = match committed {
            Ok(transition) => transition,
            Err(error) => return UnlinkOutcome::Unchanged(error),
        };

        // Removal is already committed. Cache marking, reap, or persistence
        // failures change completion, never the observed namespace effect.
        let completion = self
            .fs()
            .finish_zero_link(transition)
            .and_then(|()| self.finish_directory_change());
        UnlinkOutcome::Removed(completion)
    }

    fn rename(
        &self,
        src_name: &str,
        dst_dir: &DirNode,
        dst_name: &str,
        options: VfsRenameOptions,
    ) -> VfsResult<()> {
        self.rename_with_effect(src_name, dst_dir, dst_name, options, |_| {})
    }

    fn rename_with_publication(
        &self,
        src_name: &str,
        dst_dir: &DirNode,
        dst_name: &str,
        options: VfsRenameOptions,
        publish: &mut dyn FnMut(RenameCommit),
    ) -> VfsResult<Option<RenameCommit>> {
        self.rename_with_effect(src_name, dst_dir, dst_name, options, publish)
            .map(|()| None)
    }
}

impl Inode {
    fn prune_namespace_orphans(&self) {
        #[cfg(feature = "vfs")]
        {
            // Global reclaim can drop owners of other filesystems. Do this
            // before acquiring the ordered namespace gate, if any.
            let has_orphans = self.fs().lock().has_pending_reaps();
            if has_orphans {
                self.fs().cache.prune_unused();
            }
        }
    }

    /// Publish the live result before cleanup or persistence can fail.
    pub(crate) fn rename_with_effect(
        &self,
        src_name: &str,
        dst_dir: &DirNode,
        dst_name: &str,
        options: VfsRenameOptions,
        mut publish: impl FnMut(RenameCommit),
    ) -> VfsResult<()> {
        if self.fs().ordered_names.is_none() {
            self.prune_namespace_orphans();
        }
        let dst_dir: Arc<Self> = dst_dir.downcast().map_err(|_| VfsError::InvalidInput)?;
        if !Arc::ptr_eq(self.fs(), dst_dir.fs()) {
            return Err(VfsError::CrossesDevices);
        }
        let src_name = FileName::new(src_name.as_bytes()).map_err(into_vfs_err)?;
        let dst_name = FileName::new(dst_name.as_bytes()).map_err(into_vfs_err)?;
        let core_options = Self::core_rename_options(options)?;
        let transition = self
            .lifetime
            .mutate_namespace(NamespaceChange::Topology, |state| {
                state.ensure_linked_parent(dst_dir.number())?;
                let outcome = state.ext4.rename(
                    self.number(),
                    src_name,
                    dst_dir.number(),
                    dst_name,
                    core_options,
                )?;
                let transition = match outcome.replaced.filter(|outcome| outcome.requires_reap()) {
                    Some(outcome) => state.publish_zero_link_transition(outcome.inode),
                    None => ZeroLinkTransition::None,
                };
                // The successful transaction and the VFS cache edit are
                // ordered by ext4's existing namespace exclusion.
                publish(match outcome.effect {
                    rsext4::RenameEffect::Unchanged => RenameCommit::Unchanged,
                    rsext4::RenameEffect::Moved { source } => RenameCommit::Moved {
                        source: source.as_u64(),
                        replaced: outcome.replaced.map(|old| old.inode.as_u64()),
                    },
                    rsext4::RenameEffect::Exchanged { source, target } => RenameCommit::Exchanged {
                        source: source.as_u64(),
                        target: target.as_u64(),
                    },
                });
                Ok(transition)
            })?;
        self.fs().finish_zero_link(transition)?;
        self.finish_rename_change(&dst_dir)
    }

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
