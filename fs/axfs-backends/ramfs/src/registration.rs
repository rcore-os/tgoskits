//! Kernel-created special nodes retain their opaque inode capabilities.

use axfs_ng_vfs::SpecialNodeKind;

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
        let kind = source.special_kind().ok_or(VfsError::InvalidInput)?;
        let metadata = source.metadata()?;
        let initial_state = source.user_data().clone();
        let spec = match kind {
            SpecialNodeKind::CharacterDevice => CreateSpec::CharacterDevice(metadata.rdev),
            SpecialNodeKind::BlockDevice => CreateSpec::BlockDevice(metadata.rdev),
            SpecialNodeKind::Fifo => CreateSpec::Fifo,
            SpecialNodeKind::Socket => CreateSpec::Socket,
        };
        let dir = self.registration_parent(directory)?;
        dir.prepare_namespace_lookup(name)?;
        let mut txn = self.domain.write_namespace();
        let entry = dir
            .create_in(
                &mut txn,
                name,
                spec,
                CreateAttr::new(metadata.mode, metadata.uid, metadata.gid),
            )
            .into_result()?;
        // The namespace writer excludes lookup until the capability is installed.
        *entry.user_data() = initial_state;
        Ok(entry)
    }

    /// Retires a device registration only if the name still identifies its inode.
    ///
    /// A renamed device or a user replacement is left untouched. The retained
    /// registration prevents inode-number reuse while checking its identity.
    /// Like devtmpfs, retirement clears access permissions and resets ownership
    /// on remaining aliases in the same transaction as unlinking the name.
    pub fn retire_device_node(
        &self,
        directory: &DirEntry,
        name: &str,
        registered: &DirEntry,
    ) -> VfsResult<()> {
        let dir = self.registration_parent(directory)?;
        let target = registered.downcast::<MemoryNode>()?;
        if !core::ptr::eq(self, target.fs.as_ref())
            || !matches!(
                registered.special_kind(),
                Some(SpecialNodeKind::CharacterDevice | SpecialNodeKind::BlockDevice)
            )
        {
            return Err(VfsError::InvalidInput);
        }
        dir.prepare_namespace_lookup(name)?;
        let mut txn = self.domain.write_namespace();
        let current = dir.lookup_in(txn.access(), name)?;
        if current.inode() != target.inode.ino {
            return Err(VfsError::NotFound);
        }
        dir.unlink_in(&mut txn, name, false).status?;
        {
            let mut metadata = target.inode.metadata.lock_irqsave();
            metadata
                .mode
                .remove(NodePermission::from_bits_truncate(0o777));
            metadata.uid = 0;
            metadata.gid = 0;
        }
        Ok(())
    }

    fn registration_parent<'a>(&self, directory: &'a DirEntry) -> VfsResult<&'a DirNode> {
        let dir = directory.as_dir()?;
        let parent = dir.downcast::<MemoryNode>()?;
        if !core::ptr::eq(self, parent.fs.as_ref()) {
            return Err(VfsError::CrossesDevices);
        }
        Ok(dir)
    }
}
