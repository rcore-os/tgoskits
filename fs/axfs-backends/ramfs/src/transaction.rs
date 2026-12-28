//! Native memory directory operations under the VFS domain writer.

use alloc::sync::Arc;

use axfs_ng_vfs::{
    CanonicalSlot, InstallEffect, NamespaceDirMutOps, NamespaceOutcome, NamespaceWrite,
    RemoveEffect, RenameEffect, RenameOptions, SlotAfter,
};

use super::{
    AtomicOrdering, CreateAttr, CreateSpec, DirEntry, FileName, Inode, InodeRef, MemoryFs,
    MemoryNode, NodeContent, TMPFS_NESTED_DIR_ENTRIES_SUBCLASS, VfsError, VfsResult, release_inode,
};

impl NamespaceDirMutOps for MemoryNode {
    fn create_in(
        &self,
        _txn: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> NamespaceOutcome<InstallEffect> {
        let install = || {
            let dir = self.inode.as_dir()?;
            if dir.entries.lock_irqsave().retiring {
                return Err(VfsError::NotFound);
            }
            let name = slot.key().as_str();
            let key: FileName = name.into();
            let (entry, native) = self.prepare_link(name, spec, attr)?;
            let retired = dir.entries.lock_irqsave().insert(key, native);
            debug_assert!(retired.is_none());
            self.record_directory_change(None);
            Ok(entry)
        };
        match install() {
            Ok(entry) => NamespaceOutcome::committed(InstallEffect::Installed(entry)),
            Err(err) => NamespaceOutcome::rejected(InstallEffect::Unchanged, err),
        }
    }

    fn link_in(
        &self,
        _txn: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
        source: &DirEntry,
    ) -> NamespaceOutcome<InstallEffect> {
        match self.install_link(slot.key().as_str(), source) {
            Ok(entry) => {
                self.record_directory_change(None);
                NamespaceOutcome::committed(InstallEffect::Installed(entry))
            }
            Err(err) => NamespaceOutcome::rejected(InstallEffect::Unchanged, err),
        }
    }

    fn unlink_in(
        &self,
        _txn: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
    ) -> NamespaceOutcome<RemoveEffect> {
        let Some(entry) = slot.entry() else {
            return NamespaceOutcome::rejected(RemoveEffect::Unchanged, VfsError::NotFound);
        };
        match self.remove_link(slot.key().as_str(), entry.is_dir()) {
            Ok(()) => {
                self.record_directory_change(None);
                NamespaceOutcome::committed(RemoveEffect::Removed)
            }
            Err(err) => NamespaceOutcome::rejected(RemoveEffect::Unchanged, err),
        }
    }

    fn rename_in(
        &self,
        _txn: &mut NamespaceWrite<'_>,
        source: &CanonicalSlot<'_>,
        target: &CanonicalSlot<'_>,
        options: RenameOptions,
    ) -> NamespaceOutcome<RenameEffect> {
        let rename = || {
            if options.exchange() || options.whiteout() {
                return Err(VfsError::OperationNotSupported);
            }
            let destination = target.directory().downcast::<Self>()?;
            let (moved, _replaced) =
                self.move_link(source.key().as_str(), &destination, target.key().as_str())?;
            self.record_directory_change(Some(&destination));
            self.advance_inode_ctime(moved);
            Ok(())
        };
        match rename() {
            Ok(()) => NamespaceOutcome::committed(RenameEffect {
                source: SlotAfter::Absent,
                target: SlotAfter::Source,
            }),
            Err(err) => NamespaceOutcome::rejected(
                RenameEffect {
                    source: SlotAfter::Source,
                    target: if target.entry().is_some() {
                        SlotAfter::Target
                    } else {
                        SlotAfter::Absent
                    },
                },
                err,
            ),
        }
    }
}

// Only the operation's unlinked preparation is reclaimed, never its publication.
struct PreparedInode {
    fs: Arc<MemoryFs>,
    inode: Arc<Inode>,
}

impl Drop for PreparedInode {
    fn drop(&mut self) {
        release_inode(&self.fs, &self.inode, 0);
    }
}

impl MemoryNode {
    /// Advances the `ctime` of the inode moved by a successful rename.
    ///
    /// Linux marks the renamed inode's status-change time on rename while
    /// leaving its `mtime` untouched; the parent directories are handled by
    /// [`Self::record_directory_change`].
    fn advance_inode_ctime(&self, ino: u64) {
        let inode = self.fs.get(ino);
        let mut metadata = inode.metadata.lock_irqsave();
        self.fs.record_inode_change(&mut metadata);
    }

    fn record_directory_change(&self, destination: Option<&Self>) {
        let Some(now) = self.fs.current_file_time() else {
            return;
        };
        let update = |inode: &Inode| {
            let mut metadata = inode.metadata.lock_irqsave();
            metadata.mtime = now;
            metadata.ctime = now;
        };
        update(&self.inode);
        if let Some(other) = destination
            && !Arc::ptr_eq(&self.inode, &other.inode)
        {
            update(&other.inode);
        }
    }

    pub(super) fn prepare_link(
        &self,
        name: &str,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> VfsResult<(DirEntry, InodeRef)> {
        let dir = self.inode.as_dir()?;
        let node_type = spec.node_type();
        let prepared = PreparedInode {
            fs: self.fs.clone(),
            inode: Inode::new(
                &self.fs,
                Some(self.inode.ino),
                spec,
                attr,
                TMPFS_NESTED_DIR_ENTRIES_SUBCLASS,
            )?,
        };
        let entry = self.new_entry(name, node_type, prepared.inode.clone())?;
        let cookie = dir.next_cookie.fetch_add(1, AtomicOrdering::Relaxed);
        let native = InodeRef::new(self.fs.clone(), prepared.inode.ino, node_type, cookie);
        Ok((entry, native))
    }
}

pub(super) fn retire_directory(inode: &Inode) -> VfsResult<()> {
    if let NodeContent::Dir(dir) = &inode.content {
        let mut names = dir
            .entries
            .lock_irqsave_nested(TMPFS_NESTED_DIR_ENTRIES_SUBCLASS);
        if names.len() > 2 {
            return Err(VfsError::DirectoryNotEmpty);
        }
        names.retiring = true;
    }
    Ok(())
}
