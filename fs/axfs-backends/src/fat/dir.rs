use alloc::{string::String, sync::Arc, vec::Vec};
use core::{any::Any, mem, ops::Deref, time::Duration};

use axfs_ng_vfs::{
    CanonicalSlot, CreateAttr, CreateSpec, DeviceId, DirEntry, DirEntrySink, DirNode, DirNodeOps,
    DirectoryCursor, FilesystemOps, InstallEffect, Metadata, MetadataUpdate, NameKey,
    NamespaceAccess, NamespaceDirMutOps, NamespaceOutcome, NamespaceWrite, NodeFlags, NodeOps,
    NodePermission, NodeType, Reference, RemoveEffect, RenameEffect, RenameOptions, SlotAfter,
    VfsDomain, VfsError, VfsResult, WeakDirEntry, path::ValidatedName,
};

use super::{
    FsRef, ff,
    file::FatFileNode,
    fs::FatFilesystem,
    util::{file_metadata, into_vfs_err},
};

pub struct FatDirNode {
    fs: Arc<FatFilesystem>,
    pub(crate) inner: FsRef<ff::Dir<'static>>,
    inode: u64,
    this: WeakDirEntry,
}

impl FatDirNode {
    pub(super) fn into_dir_node(
        fs: Arc<FatFilesystem>,
        dir: ff::Dir,
        inode: u64,
        this: WeakDirEntry,
    ) -> DirNode {
        DirNode::new(Arc::new(Self {
            fs,
            // SAFETY: FsRef guarantees correct lifetime
            inner: FsRef::new(unsafe { mem::transmute::<ff::Dir, ff::Dir>(dir) }),
            inode,
            this,
        }))
    }

    fn create_entry(
        &self,
        entry: ff::DirEntry,
        parent: DirEntry,
        name: String,
        inode: u64,
    ) -> DirEntry {
        let reference = Reference::new(Some(parent), name);
        if entry.is_file() {
            DirEntry::new_file(
                FatFileNode::into_file_node(self.fs.clone(), entry.to_file(), inode),
                reference,
            )
        } else {
            DirEntry::new_dir(
                |this| FatDirNode::into_dir_node(self.fs.clone(), entry.to_dir(), inode, this),
                reference,
            )
        }
    }

    fn check_access(&self, access: NamespaceAccess<'_>) -> VfsResult<()> {
        access.check_domain(self.fs.domain())
    }
}

unsafe impl Send for FatDirNode {}

unsafe impl Sync for FatDirNode {}

impl NodeOps for FatDirNode {
    fn inode(&self) -> u64 {
        self.inode
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        let fs = self.fs.lock();
        let dir = self.inner.borrow(&fs);
        if let Some(file) = dir.as_file() {
            return Ok(file_metadata(&fs, file, NodeType::Directory, self.inode));
        }

        // root directory
        let block_size = fs.inner.bytes_per_sector() as u64;
        Ok(Metadata {
            inode: self.inode(),
            device: 0,
            nlink: 1,
            mode: NodePermission::default(),
            node_type: NodeType::Directory,
            uid: 0,
            gid: 0,
            size: block_size,
            block_size,
            blocks: 1,
            rdev: DeviceId::default(),
            atime: Duration::default(),
            mtime: Duration::default(),
            ctime: Duration::default(),
        })
    }

    fn update_metadata(&self, _update: MetadataUpdate) -> VfsResult<()> {
        // TODO: update metadata on directory
        Ok(())
    }

    fn filesystem(&self) -> &dyn FilesystemOps {
        self.fs.deref()
    }

    fn sync(&self, _data_only: bool) -> VfsResult<()> {
        Ok(())
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::BLOCKING
    }
}

impl DirNodeOps for FatDirNode {
    fn namespace_domain(&self) -> Option<&Arc<VfsDomain>> {
        Some(self.fs.domain())
    }

    fn name_key(&self, access: NamespaceAccess<'_>, name: ValidatedName<'_>) -> VfsResult<NameKey> {
        self.check_access(access)?;
        let fs = self.fs.lock();
        fs.check_namespace()?;
        let dir = self.inner.borrow(&fs);
        let Some(entry) = find_unique_entry(dir, name.as_str())? else {
            // There is no negative caching for transaction names. With LFN
            // support, a successful create preserves this spelling exactly.
            return Ok(NameKey::exact(name));
        };
        let canonical = entry.file_name();
        validate_canonical_name(&entry, &canonical)?;
        if canonical != name.as_str() {
            // The found entry matches the canonical key by construction.
            // Refuse media on which another entry matches that key as well.
            find_unique_entry(dir, &canonical)?;
        }
        Ok(NameKey::exact(ValidatedName::parse(&canonical)?))
    }

    fn lookup_in(&self, access: NamespaceAccess<'_>, key: &NameKey) -> VfsResult<DirEntry> {
        self.check_access(access)?;
        let parent = self.this.upgrade().ok_or(VfsError::BadState)?;
        let mut fs = self.fs.lock();
        fs.check_namespace()?;
        let dir = self.inner.borrow(&fs);
        let entry = find_unique_entry(dir, key.as_str())?.ok_or(VfsError::NotFound)?;
        if entry.file_name() != key.as_str() {
            return Err(VfsError::InvalidData);
        }
        let inode = fs.alloc_inode();
        Ok(self.create_entry(entry, parent, key.as_str().into(), inode))
    }

    fn namespace_mut_ops(&self) -> VfsResult<&dyn NamespaceDirMutOps> {
        Ok(self)
    }

    fn lookup(&self, _name: ValidatedName<'_>) -> VfsResult<DirEntry> {
        Err(VfsError::OperationNotSupported)
    }

    fn has_children(&self) -> VfsResult<bool> {
        // VFS can ask this while selecting a rename target under a writer.
        // Do not run readdir's standalone lookup path inside that writer.
        let fs = self.fs.lock();
        fs.check_namespace()?;
        for entry in self.inner.borrow(&fs).iter() {
            let name = entry.map_err(into_vfs_err)?.file_name();
            if name != "." && name != ".." {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn read_dir(&self, cursor: DirectoryCursor, sink: &mut dyn DirEntrySink) -> VfsResult<usize> {
        const READ_BATCH: usize = 64;

        let this = self.this.upgrade().ok_or(VfsError::BadState)?;
        let directory = this.as_dir()?;
        let mut count = 0;
        loop {
            let batch = {
                let read = self.fs.domain().read_namespace();
                let offset = cursor
                    .offset()
                    .checked_add(count as u64)
                    .and_then(|offset| usize::try_from(offset).ok())
                    .ok_or(VfsError::ValueOverflow)?;
                let names = {
                    let fs = self.fs.lock();
                    fs.check_namespace()?;
                    let mut entries = self.inner.borrow(&fs).iter();
                    for entry in entries.by_ref().take(offset) {
                        entry.map_err(into_vfs_err)?;
                    }
                    entries
                        .take(READ_BATCH)
                        .map(|entry| {
                            let entry = entry.map_err(into_vfs_err)?;
                            let kind = if entry.is_file() {
                                NodeType::RegularFile
                            } else {
                                NodeType::Directory
                            };
                            Ok((entry.file_name(), kind))
                        })
                        .collect::<VfsResult<Vec<_>>>()?
                };
                names
                    .into_iter()
                    .map(|(name, kind)| {
                        let inode = match name.as_str() {
                            "." => this.inode(),
                            ".." => this.parent().map_or(this.inode(), |parent| parent.inode()),
                            _ => directory.lookup_in(read.access(), &name)?.inode(),
                        };
                        Ok((name, kind, inode))
                    })
                    .collect::<VfsResult<Vec<_>>>()?
            };
            let last_batch = batch.len() < READ_BATCH;
            for (name, kind, inode) in batch {
                if !sink.accept(
                    name.as_bytes(),
                    inode,
                    kind,
                    DirectoryCursor::new(cursor.offset() + count as u64 + 1),
                ) {
                    return Ok(count);
                }
                count += 1;
            }
            if last_batch {
                return Ok(count);
            }
        }
    }
}

impl NamespaceDirMutOps for FatDirNode {
    fn create_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
        spec: CreateSpec<'_>,
        _attr: CreateAttr,
    ) -> NamespaceOutcome<InstallEffect> {
        let validate = || {
            self.check_access(txn.access())?;
            match spec {
                CreateSpec::Regular | CreateSpec::Directory => {}
                _ => return Err(VfsError::OperationNotSupported),
            }
            validate_create_name(slot.spelling())?;
            Ok(())
        };
        if let Err(error) = validate() {
            return NamespaceOutcome::rejected(InstallEffect::Unchanged, error);
        }

        let mut fs = self.fs.lock();
        let name = slot.key().as_str();
        let dir = self.inner.borrow(&fs);
        let preflight = || {
            fs.check_namespace()?;
            if self.fs.is_readonly() {
                return Err(VfsError::ReadOnlyFilesystem);
            }
            // The upstream operations are create-or-open. Exclude another
            // alias under this same native lock before trusting their result.
            if slot.entry().is_some() || find_unique_entry(dir, name)?.is_some() {
                return Err(VfsError::AlreadyExists);
            }
            Ok(())
        };
        if let Err(error) = preflight() {
            return NamespaceOutcome::rejected(InstallEffect::Unchanged, error);
        }

        enum CreatedCursor<'a> {
            File(ff::File<'a>),
            Directory(ff::Dir<'a>),
        }
        let creation = match spec {
            CreateSpec::Regular => dir.create_file(name).map(CreatedCursor::File),
            CreateSpec::Directory => dir.create_dir(name).map(CreatedCursor::Directory),
            _ => unreachable!("only regular files and directories passed preflight"),
        }
        .map_err(into_vfs_err)
        .and_then(|cursor| {
            // The actual cursor and exact parent/name selection come from
            // this attempt. Re-read only to verify both names, never to
            // manufacture a substitute for the returned cursor.
            self.fs.flush_metadata_buffer(&fs)?;
            verify_created_name(dir, name)?;
            Ok(cursor)
        });
        let cursor = match creation {
            Ok(cursor) => cursor,
            Err(error) => {
                // The library can fail after publishing some LFN/SFN records
                // or after linking a directory before initializing `.` and `..`.
                fs.quarantine_namespace();
                return NamespaceOutcome::rejected(InstallEffect::Indeterminate, error);
            }
        };

        let reference = Reference::new(Some(slot.parent().clone()), name.into());
        let inode = fs.alloc_inode();
        let entry = match cursor {
            CreatedCursor::File(file) => DirEntry::new_file(
                FatFileNode::into_file_node(self.fs.clone(), file, inode),
                reference,
            ),
            CreatedCursor::Directory(child) => DirEntry::new_dir(
                |this| Self::into_dir_node(self.fs.clone(), child, inode, this),
                reference,
            ),
        };
        NamespaceOutcome::committed(InstallEffect::Installed(entry))
    }

    fn link_in(
        &self,
        _txn: &mut NamespaceWrite<'_>,
        _slot: &CanonicalSlot<'_>,
        _source: &DirEntry,
    ) -> NamespaceOutcome<InstallEffect> {
        NamespaceOutcome::rejected(InstallEffect::Unchanged, VfsError::PermissionDenied)
    }

    fn unlink_in(
        &self,
        _txn: &mut NamespaceWrite<'_>,
        _slot: &CanonicalSlot<'_>,
    ) -> NamespaceOutcome<RemoveEffect> {
        // remove frees clusters first. The chosen node may still hold a
        // cursor/editor, and the library has no detach/orphan operation.
        NamespaceOutcome::rejected(RemoveEffect::Unchanged, VfsError::OperationNotSupported)
    }

    fn rename_in(
        &self,
        _txn: &mut NamespaceWrite<'_>,
        _source: &CanonicalSlot<'_>,
        target: &CanonicalSlot<'_>,
        _options: RenameOptions,
    ) -> NamespaceOutcome<RenameEffect> {
        // A move invalidates the source cursor's editor offset, including
        // editors held by a live directory or its descendants. The native
        // operation cannot rebind it and may delete the source before failing.
        NamespaceOutcome::rejected(
            RenameEffect {
                source: SlotAfter::Source,
                target: if target.entry().is_some() {
                    SlotAfter::Target
                } else {
                    SlotAfter::Absent
                },
            },
            VfsError::OperationNotSupported,
        )
    }
}

fn find_unique_entry<'a>(dir: &ff::Dir<'a>, name: &str) -> VfsResult<Option<ff::DirEntry<'a>>> {
    let mut found = None;
    for entry in dir.iter() {
        let entry = entry.map_err(into_vfs_err)?;
        if entry.eq_name(name) {
            if found.is_some() {
                return Err(VfsError::InvalidData);
            }
            found = Some(entry);
        }
    }
    Ok(found)
}

fn validate_canonical_name(entry: &ff::DirEntry<'_>, name: &str) -> VfsResult<()> {
    ValidatedName::parse(name).map_err(|_| VfsError::InvalidData)?;
    if !entry.eq_name(name) {
        return Err(VfsError::InvalidData);
    }
    Ok(())
}

fn verify_created_name(dir: &ff::Dir<'_>, name: &str) -> VfsResult<()> {
    let entry = find_unique_entry(dir, name)?.ok_or(VfsError::Io)?;
    if entry.file_name() != name {
        return Err(VfsError::InvalidData);
    }
    let alias = entry.short_file_name();
    validate_canonical_name(&entry, &alias)?;
    find_unique_entry(dir, &alias)?;
    Ok(())
}

fn validate_create_name(name: ValidatedName<'_>) -> VfsResult<()> {
    // The library's LFN validation is private and mkdir can reserve a
    // cluster before reaching it. Reject unsupported input before mutation.
    const FAT_ASCII_PUNCTUATION: &str = "$%'-_@~`!(){}. +,;=[]^#&";
    if name.as_str().chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(c, '\u{80}'..='\u{ffff}')
            || FAT_ASCII_PUNCTUATION.contains(c)
    }) {
        Ok(())
    } else {
        Err(VfsError::InvalidData)
    }
}

impl Drop for FatDirNode {
    fn drop(&mut self) {
        let mut filesystem = self.fs.lock();
        // fatfs can flush a file-backed cursor during drop. Keep the owner
        // alive and serialize the flush with all other FAT operations.
        drop(self.inner.take());
        filesystem.release_inode(self.inode);
    }
}
