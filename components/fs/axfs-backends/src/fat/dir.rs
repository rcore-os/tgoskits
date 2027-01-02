use alloc::{string::String, sync::Arc, vec::Vec};
use core::{
    any::Any,
    mem,
    ops::Deref,
    sync::atomic::{AtomicBool, Ordering},
};

use axfs_ng_vfs::{
    CanonicalSlot, CreateAttr, CreateSpec, DeviceId, DirEntry, DirEntrySink, DirNode, DirNodeOps,
    DirectoryCursor, FileTime, FilesystemOps, InodeIdentityToken, InodeLock, InstallEffect,
    Metadata, MetadataUpdate, NameKey, NamespaceAccess, NamespaceDirMutOps, NamespaceOutcome,
    NamespaceWrite, NativeNameResolver, NodeFlags, NodeOps, NodePermission, NodeType, Reference,
    RemoveEffect, RenameEffect, RenameOptions, SlotAfter, VfsError, VfsResult, WeakDirEntry,
    path::ValidatedName,
};

use super::{
    FsRef, ff,
    file::FatFileNode,
    fs::{FatFilesystem, FatIdentity},
    util::{file_metadata, into_vfs_err},
};

pub struct FatDirNode {
    fs: Arc<FatFilesystem>,
    inner: FsRef<ff::Dir<'static>>,
    identity: Arc<FatIdentity>,
    this: WeakDirEntry,
    removed: AtomicBool,
    // FAT uses NamespaceLookupPolicy::Permanent without hard links and caches
    // one canonical root/child DirEntry per live directory, so FatDirNode is
    // the sole canonical owner of its inode metadata lock.
    metadata_lock: InodeLock,
}

impl FatDirNode {
    pub(super) fn into_dir_node(
        fs: Arc<FatFilesystem>,
        dir: ff::Dir,
        identity: Arc<FatIdentity>,
        this: WeakDirEntry,
    ) -> DirNode {
        DirNode::new(Arc::new(Self {
            fs,
            // SAFETY: The node owns the pinned filesystem through its Arc.
            // Drop clears the cursor under the filesystem lock before releasing that Arc.
            inner: FsRef::new(unsafe { mem::transmute::<ff::Dir, ff::Dir>(dir) }),
            identity,
            this,
            removed: AtomicBool::new(false),
            metadata_lock: InodeLock::new(),
        }))
    }

    fn mark_removed(&self) {
        self.removed.store(true, Ordering::Release);
        self.fs.detach_identity(&self.identity);
    }

    fn create_entry(
        &self,
        entry: ff::DirEntry,
        parent: DirEntry,
        name: String,
        identity: Arc<FatIdentity>,
    ) -> DirEntry {
        let reference = Reference::new(Some(parent), name);
        if entry.is_file() {
            DirEntry::new_file(
                FatFileNode::into_file_node(self.fs.clone(), entry.to_file(), identity),
                reference,
            )
        } else {
            DirEntry::new_dir(
                |this| FatDirNode::into_dir_node(self.fs.clone(), entry.to_dir(), identity, this),
                reference,
            )
        }
    }

    fn check_access(&self, access: NamespaceAccess<'_>) -> VfsResult<()> {
        access.check_domain(self.fs.domain())
    }
}

// SAFETY: All cursor and disk operations, including drop, are serialized
// by the owning filesystem mutex. No cursor escapes that guard.
unsafe impl Send for FatDirNode {}

// SAFETY: Shared access follows the same filesystem lock protocol.
unsafe impl Sync for FatDirNode {}

impl NodeOps for FatDirNode {
    fn inode(&self) -> u64 {
        self.identity.inode()
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        let fs = self.fs.lock_live()?;
        let dir = self.inner.borrow(&fs)?;
        if let Some(file) = dir.as_file() {
            return Ok(file_metadata(
                &fs,
                file,
                NodeType::Directory,
                self.identity.inode(),
            ));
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
            atime: FileTime::ZERO,
            mtime: FileTime::ZERO,
            ctime: FileTime::ZERO,
        })
    }

    fn update_metadata(&self, _update: MetadataUpdate) -> VfsResult<()> {
        // FAT directories currently have no mutable VFS attributes.
        self.fs.lock_live().map(drop)
    }

    fn filesystem(&self) -> &dyn FilesystemOps {
        self.fs.deref()
    }

    fn sync(&self, _data_only: bool) -> VfsResult<()> {
        self.fs.lock_live().map(drop)
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::BLOCKING
    }

    fn retain_inode_identity(&self) -> Option<InodeIdentityToken> {
        Some(InodeIdentityToken::new(self.identity.clone()))
    }

    fn metadata_lock(&self) -> Option<&InodeLock> {
        Some(&self.metadata_lock)
    }
}

impl NativeNameResolver for FatDirNode {
    fn name_key(&self, access: NamespaceAccess<'_>, name: ValidatedName<'_>) -> VfsResult<NameKey> {
        self.check_access(access)?;
        let fs = self.fs.lock_live()?;
        fs.check_namespace()?;
        let dir = self.inner.borrow(&fs)?;
        let Some(entry) = find_unique_entry(&dir, name.as_str())? else {
            // There is no negative caching for transaction names. With LFN
            // support, a successful create preserves this spelling exactly.
            return Ok(NameKey::exact(name));
        };
        let canonical = entry.file_name();
        validate_canonical_name(&entry, &canonical)?;
        if canonical != name.as_str() {
            // The found entry matches the canonical key by construction.
            // Refuse media on which another entry matches that key as well.
            find_unique_entry(&dir, &canonical)?;
        }
        Ok(NameKey::exact(ValidatedName::parse(&canonical)?))
    }
}

impl DirNodeOps for FatDirNode {
    fn name_resolver(&self) -> Option<&dyn NativeNameResolver> {
        Some(self)
    }

    fn lookup_in(&self, access: NamespaceAccess<'_>, key: &NameKey) -> VfsResult<DirEntry> {
        self.check_access(access)?;
        let parent = self.this.upgrade().ok_or(VfsError::BadState)?;
        let fs = self.fs.lock_live()?;
        fs.check_namespace()?;
        let dir = self.inner.borrow(&fs)?;
        let entry = find_unique_entry(&dir, key.as_str())?.ok_or(VfsError::NotFound)?;
        if entry.file_name() != key.as_str() {
            return Err(VfsError::InvalidData);
        }
        drop(dir);
        let identity = self.fs.resolve_child_identity(&self.identity, key.as_str());
        Ok(self.create_entry(entry, parent, key.as_str().into(), identity))
    }

    fn namespace_mut_ops(&self) -> VfsResult<&dyn NamespaceDirMutOps> {
        Ok(self)
    }

    fn has_children(&self) -> VfsResult<bool> {
        // VFS can ask this while selecting a rename target under a writer.
        // Do not run readdir's standalone lookup path inside that writer.
        let fs = self.fs.lock_live()?;
        fs.check_namespace()?;
        for entry in self.inner.borrow(&fs)?.iter() {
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
                    let fs = self.fs.lock_live()?;
                    fs.check_namespace()?;
                    let dir = self.inner.borrow(&fs)?;
                    let mut entries = dir.iter();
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

        let mut fs = match self.fs.lock_live() {
            Ok(fs) => fs,
            Err(error) => return NamespaceOutcome::rejected(InstallEffect::Unchanged, error),
        };
        let name = slot.key().as_str();
        let dir = match self.inner.borrow(&fs) {
            Ok(dir) => dir,
            Err(error) => return NamespaceOutcome::rejected(InstallEffect::Unchanged, error),
        };
        let preflight = || {
            fs.check_namespace()?;
            if self.fs.is_readonly() {
                return Err(VfsError::ReadOnlyFilesystem);
            }
            // The upstream operations are create-or-open. Exclude another
            // alias under this same native lock before trusting their result.
            if slot.entry().is_some() || find_unique_entry(&dir, name)?.is_some() {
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
            verify_created_name(&dir, name)?;
            Ok(cursor)
        });
        drop(dir);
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
        let identity = self.fs.resolve_child_identity(&self.identity, name);
        let entry = match cursor {
            CreatedCursor::File(file) => DirEntry::new_file(
                FatFileNode::into_file_node(self.fs.clone(), file, identity),
                reference,
            ),
            CreatedCursor::Directory(child) => DirEntry::new_dir(
                |this| Self::into_dir_node(self.fs.clone(), child, identity, this),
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
        txn: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
    ) -> NamespaceOutcome<RemoveEffect> {
        if let Some(entry) = slot.entry().filter(|entry| entry.is_dir()) {
            match entry
                .as_dir()
                .and_then(|dir| dir.has_children_in(txn.access()))
            {
                Ok(false) => {}
                Ok(true) => {
                    return NamespaceOutcome::rejected(
                        RemoveEffect::Unchanged,
                        VfsError::DirectoryNotEmpty,
                    );
                }
                Err(error) => return NamespaceOutcome::rejected(RemoveEffect::Unchanged, error),
            }
        }
        let mut fs = match self.fs.lock_live() {
            Ok(fs) => fs,
            Err(error) => return NamespaceOutcome::rejected(RemoveEffect::Unchanged, error),
        };
        let mut effect = RemoveEffect::Unchanged;
        let status = (|| {
            self.check_access(txn.access())?;
            fs.check_namespace()?;
            if self.fs.is_readonly() {
                return Err(VfsError::ReadOnlyFilesystem);
            }
            let parent = self.inner.borrow(&fs)?;
            let victim = Cursor::for_removal(txn, slot, &fs)?;
            effect = RemoveEffect::Indeterminate;
            victim.replace(&fs, None)?;
            parent.remove(slot.key().as_str()).map_err(into_vfs_err)?;
            victim.mark_removed();
            effect = RemoveEffect::Removed;
            self.fs.flush_metadata_buffer(&fs)
        })();
        if matches!(effect, RemoveEffect::Indeterminate) {
            fs.quarantine_namespace();
        }
        NamespaceOutcome { effect, status }
    }

    fn rename_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        source: &CanonicalSlot<'_>,
        target: &CanonicalSlot<'_>,
        options: RenameOptions,
    ) -> NamespaceOutcome<RenameEffect> {
        let mut effect = RenameEffect {
            source: SlotAfter::Source,
            target: if target.entry().is_some() {
                SlotAfter::Target
            } else {
                SlotAfter::Absent
            },
        };
        let mut fs = match self.fs.lock_live() {
            Ok(fs) => fs,
            Err(error) => return NamespaceOutcome::rejected(effect, error),
        };
        let status = (|| {
            self.check_access(txn.access())?;
            fs.check_namespace()?;
            if self.fs.is_readonly() {
                return Err(VfsError::ReadOnlyFilesystem);
            }
            if options.exchange() || options.whiteout() {
                return Err(VfsError::OperationNotSupported);
            }
            let entry = source.entry().ok_or(VfsError::NotFound)?;
            if target.entry().is_some_and(|to| entry.ptr_eq(to)) {
                // fatfs treats alternate spellings of one record as a no-op.
                effect.target = SlotAfter::Source;
                return Ok(());
            }
            validate_create_name(target.spelling())?;
            let destination = target.parent().downcast::<Self>()?;
            let from = self.inner.borrow(&fs)?;
            let to = destination.inner.borrow(&fs)?;
            let moving = Cursor::prepare(entry, &fs)?;
            if target.entry().is_some() {
                let victim = Cursor::for_removal(txn, target, &fs)?;
                effect.target = SlotAfter::Indeterminate;
                victim.replace(&fs, None)?;
                to.remove(target.key().as_str()).map_err(into_vfs_err)?;
                victim.mark_removed();
                effect.target = SlotAfter::Absent;
                self.fs.flush_metadata_buffer(&fs)?;
            }
            let name = target.key().as_str();
            // fatfs deletes the source before it knows the destination fits.
            // Retain the clean cursor until the new record is visible and
            // verified in the private directory view.
            self.fs.disk_flusher.stage_directory_writes(|| {
                from.rename(source.key().as_str(), &to, name)
                    .map_err(into_vfs_err)?;
                let installed = find_unique_entry(&to, name)?.ok_or(VfsError::Io)?;
                if installed.file_name() != name {
                    return Err(VfsError::Io);
                }
                moving.replace(&fs, Some(installed))
            })?;
            self.fs
                .rebind_identity(moving.identity(), &destination.identity, name);
            effect.source = SlotAfter::Absent;
            effect.target = SlotAfter::Source;
            self.fs.flush_metadata_buffer(&fs)
        })();
        if matches!(effect.target, SlotAfter::Indeterminate) {
            fs.quarantine_namespace();
        }
        NamespaceOutcome { effect, status }
    }
}

/// A native editor belongs to a node, not to the pathname used to open it.
enum Cursor {
    File(Arc<FatFileNode>),
    Directory(Arc<FatDirNode>),
}

impl Cursor {
    fn prepare(entry: &DirEntry, fs: &super::FatFilesystemInner) -> VfsResult<Self> {
        use fatfs::Write;
        if entry.is_dir() {
            Ok(Self::Directory(entry.downcast()?))
        } else {
            let node = entry.downcast::<FatFileNode>()?;
            node.inner.borrow_mut(fs)?.flush().map_err(into_vfs_err)?;
            Ok(Self::File(node))
        }
    }

    fn for_removal(
        txn: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
        fs: &super::FatFilesystemInner,
    ) -> VfsResult<Self> {
        let entry = slot.entry().ok_or(VfsError::NotFound)?;
        entry.exclude_users_for_removal()?;
        let cursor = Self::prepare(entry, fs)?;
        if let Self::File(file) = &cursor {
            file.fs.retire_file(txn, entry.clone());
        }
        Ok(cursor)
    }

    fn identity(&self) -> &Arc<FatIdentity> {
        match self {
            Self::File(node) => node.identity(),
            Self::Directory(node) => &node.identity,
        }
    }

    fn mark_removed(&self) {
        match self {
            Self::File(node) => node.mark_removed(),
            Self::Directory(node) => node.mark_removed(),
        }
    }

    fn replace(
        &self,
        fs: &super::FatFilesystemInner,
        next: Option<ff::DirEntry<'static>>,
    ) -> VfsResult<()> {
        match self {
            Self::File(node) if next.as_ref().is_none_or(ff::DirEntry::is_file) => {
                node.inner.replace(fs, next.map(|entry| entry.to_file()))
            }
            Self::Directory(node) if next.as_ref().is_none_or(ff::DirEntry::is_dir) => {
                node.inner.replace(fs, next.map(|entry| entry.to_dir()))
            }
            _ => return Err(VfsError::Io),
        }
        Ok(())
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
        let removed = self.removed.load(Ordering::Acquire);
        {
            let filesystem = self.fs.lock();
            // fatfs can flush a file-backed cursor during drop. Keep the owner
            // alive and serialize the flush with all other FAT operations.
            self.inner.replace(&filesystem, None);
        }
        if removed {
            self.fs.notify_inode_retired(self.identity.inode());
        }
    }
}
