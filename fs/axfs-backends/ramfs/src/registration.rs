//! Kernel-created special nodes retain their opaque inode capabilities.

use axfs_ng_vfs::{SpecialNodeKind, path::ValidatedName};

use super::*;

impl MemoryFs {
    /// Installs special-node metadata and inode state before publishing its name.
    ///
    /// The backing filesystem retains no I/O implementation: the embedding
    /// kernel resolves device operations from the copied opaque inode state.
    /// Existing names are never replaced, including user-created entries.
    pub fn install_special_node(
        &self,
        directory: &DirEntry,
        name: &str,
        source: &DirEntry,
    ) -> VfsResult<DirEntry> {
        ValidatedName::parse(name)?;
        let kind = source.special_kind().ok_or(VfsError::InvalidInput)?;
        let metadata = source.metadata()?;
        let initial_state = source.user_data().clone();
        let spec = match kind {
            SpecialNodeKind::CharacterDevice => CreateSpec::CharacterDevice(metadata.rdev),
            SpecialNodeKind::BlockDevice => CreateSpec::BlockDevice(metadata.rdev),
            SpecialNodeKind::Fifo => CreateSpec::Fifo,
            SpecialNodeKind::Socket => CreateSpec::Socket,
        };
        let parent = self.registration_parent(directory)?;
        let dir = parent.inode.as_dir()?;
        let mut entries = dir.entries.lock_irqsave();
        if entries.contains_key(name) {
            return Err(VfsError::AlreadyExists);
        }
        let inode = Inode::new(
            &parent.fs,
            Some(parent.inode.ino),
            spec,
            CreateAttr::new(metadata.mode, metadata.uid, metadata.gid),
            TMPFS_NESTED_DIR_ENTRIES_SUBCLASS,
        )?;
        *inode.user_data.lock() = initial_state;
        let entry = parent.new_entry(name, spec.node_type(), inode.clone())?;
        let cookie = dir.next_cookie.fetch_add(1, AtomicOrdering::Relaxed);
        entries.insert(
            name.into(),
            InodeRef::new(parent.fs.clone(), inode.ino, spec.node_type(), cookie),
        );
        // Commit and invalidate under the same backend lock. Publishing a
        // positive cache entry after unlocking could resurrect a removed name.
        let cached = directory.as_dir()?.remove_cache_after_mutation(name);
        drop(entries);
        drop(cached);
        Ok(entry)
    }

    /// Retires a device registration only if the name still identifies its inode.
    ///
    /// A renamed device or a user replacement is left untouched. The retained
    /// registration prevents inode-number reuse while checking its identity.
    /// Like devtmpfs, retirement clears access permissions and resets ownership
    /// on remaining aliases before unlinking the kernel-created device name.
    pub fn retire_device_node(
        &self,
        directory: &DirEntry,
        name: &str,
        registered: &DirEntry,
    ) -> VfsResult<()> {
        ValidatedName::parse(name)?;
        let parent = self.registration_parent(directory)?;
        let target = registered.downcast::<MemoryNode>()?;
        if !Arc::ptr_eq(&parent.fs, &target.fs)
            || !matches!(
                registered.special_kind(),
                Some(SpecialNodeKind::CharacterDevice | SpecialNodeKind::BlockDevice)
            )
        {
            return Err(VfsError::InvalidInput);
        }
        let dir = parent.inode.as_dir()?;
        let mut entries = dir.entries.lock_irqsave();
        if entries
            .get(name)
            .is_none_or(|entry| entry.ino != target.inode.ino)
        {
            return Err(VfsError::NotFound);
        }
        {
            let mut metadata = target.inode.metadata.lock_irqsave();
            metadata
                .mode
                .remove(NodePermission::from_bits_truncate(0o777));
            metadata.uid = 0;
            metadata.gid = 0;
        }
        let removed = entries.remove(name);
        let cached = directory.as_dir()?.remove_cache_after_mutation(name);
        drop(entries);
        drop(cached);
        drop(removed);
        Ok(())
    }

    fn registration_parent(&self, directory: &DirEntry) -> VfsResult<Arc<MemoryNode>> {
        let parent = directory.as_dir()?.downcast::<MemoryNode>()?;
        if !core::ptr::eq(self, parent.fs.as_ref()) {
            return Err(VfsError::CrossesDevices);
        }
        Ok(parent)
    }
}
