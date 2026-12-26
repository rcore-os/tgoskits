//! Materializing held backing objects within the caller's writer.

use alloc::{format, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};

use ax_fs_ng::file::{File, FileDataHandle, OpenOptions};
use axfs_ng_vfs::{
    CreateAttr, CreateSpec, DentryPosition, InstallEffect, Location, MetadataUpdate,
    NamespaceAccess, NamespaceOutcome, NamespaceWrite, NodeType, RemoveEffect, RenameOptions,
    SlotAfter, VfsError, VfsResult, WeakDirEntry, XattrSetMode,
};

use super::{
    OverlayFs,
    backing::{OverlayBacking, OverlayFile},
    directory::{OverlayDir, lookup_native},
    identity::{NativeInode, PrivateBackingLocator},
};

impl OverlayDir {
    pub(super) fn ensure_upper(&self) -> VfsResult<Location> {
        if let Some(upper) = self.upper() {
            return Ok(upper);
        }
        self.ensure_upper_in(&mut self.fs.domain.write_namespace())
    }

    pub(super) fn ensure_upper_in(&self, txn: &mut NamespaceWrite<'_>) -> VfsResult<Location> {
        txn.access().check_domain(&self.fs.domain)?;
        if let Some(upper) = self.upper() {
            return Ok(upper);
        }

        let mut dir = self
            .this
            .upgrade()
            .ok_or(VfsError::BadState)?
            .downcast::<Self>()?;
        let mut pending = Vec::new();
        let mut upper = loop {
            if let Some(upper) = dir.upper() {
                break upper;
            }
            let binding = dir.backing.lock().clone();
            let Some((parent, name)) = checked_parent(txn.access(), &dir.this, &binding)? else {
                return Err(VfsError::ReadOnlyFilesystem);
            };
            pending.push((dir, name));
            dir = parent;
        };

        for (child, name) in pending.into_iter().rev() {
            let lower = child
                .backing
                .lock()
                .selected()
                .cloned()
                .ok_or(VfsError::BadState)?;
            let result = copy_to_slot(txn, &self.fs, &lower, &upper, &name);
            if let InstallEffect::Installed(entry) = &result.effect {
                let installed = Location::new(upper.mountpoint().clone(), entry.clone());
                child.owner.copied(txn, &self.fs, &installed, None, None);
                let mut backing = child.backing.lock();
                let OverlayBacking::Directory { upper: slot, .. } = &mut *backing else {
                    unreachable!("directory backing");
                };
                *slot = Some(installed.clone());
                upper = installed;
            }
            result.status?;
            if !matches!(result.effect, InstallEffect::Installed(_)) {
                return Err(VfsError::Io);
            }
        }
        Ok(upper)
    }
}

impl OverlayFile {
    pub(super) fn ensure_upper(&self) -> VfsResult<Location> {
        if let Some(upper) = self.owner.upper() {
            return Ok(upper);
        }
        self.ensure_upper_in(&mut self.fs.domain.write_namespace(), false)
    }

    /// `link_slot` is needed by operations which move a particular dentry,
    /// rather than merely changing data shared by its hard-link peers.
    pub(super) fn ensure_upper_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        link_slot: bool,
    ) -> VfsResult<Location> {
        txn.access().check_domain(&self.fs.domain)?;
        let binding = self.binding.lock().clone();
        if let Some(upper) = binding.upper() {
            return Ok(upper.clone());
        }
        let shared_upper = self.owner.upper();
        if !link_slot && let Some(upper) = &shared_upper {
            return Ok(upper.clone());
        }
        let lower = binding.selected().ok_or(VfsError::BadState)?;
        let selected_parent =
            checked_parent(txn.access(), &self.this, &binding).and_then(|parent| {
                if let Some((directory, _)) = &parent {
                    validate_ancestors(txn.access(), directory)?;
                }
                Ok(parent)
            });
        let parent = match selected_parent {
            Ok(Some(parent)) => Some(parent),
            Ok(None) | Err(VfsError::NotFound) if !link_slot => None,
            Ok(None) => return Err(VfsError::NotFound),
            Err(error) => return Err(error),
        };

        if let Some((parent, name)) = parent {
            let upper = parent.ensure_upper_in(txn)?;
            let (result, private_backing) = match shared_upper {
                Some(shared) => (upper.link_in(txn, &name, &shared), None),
                None => {
                    let need_private = self.owner.needs_private_backing_on_copy_up(lower)?;
                    copy_to_slot_with_backing(txn, &self.fs, lower, &upper, &name, need_private)
                }
            };
            let installed = match &result.effect {
                InstallEffect::Installed(entry) => {
                    let installed = Location::new(upper.mountpoint().clone(), entry.clone());
                    let locator = private_backing.map(|private| PrivateBackingLocator {
                        work_name: Arc::from(private.name),
                        upper_key: NativeInode::of(&installed, true),
                    });
                    self.record_upper(txn, installed.clone(), Some(lower.clone()), locator);
                    Some(installed)
                }
                _ => {
                    if let Some(private) = private_backing {
                        let locator = PrivateBackingLocator {
                            work_name: Arc::from(private.name),
                            upper_key: NativeInode::of(&private.location, true),
                        };
                        txn.access().defer_drop(private.location);
                        let cleanup_id = self.fs.register_cleanup_pending(locator.clone());
                        self.fs.remove_private_backing_in(txn, cleanup_id, &locator);
                    }
                    None
                }
            };
            result.status?;
            return installed.ok_or(VfsError::Io);
        }

        // A disconnected lower regular file can be written without reviving
        // its old name. Keep the unlinked temporary through the shared owner,
        // or retain a private work_dir backing link if lower hardlink peers
        // still exist.
        if lower.node_type() != NodeType::RegularFile {
            return Err(VfsError::OperationNotSupported);
        }
        let need_private = self.owner.needs_private_backing_on_copy_up(lower)?;
        let (upper, private_backing) = if need_private {
            let backing = copy_into_private_backing(txn, &self.fs, lower)?;
            let locator = PrivateBackingLocator {
                work_name: Arc::from(backing.name),
                upper_key: NativeInode::of(&backing.location, true),
            };
            (backing.location, Some(locator))
        } else {
            (copy_into_orphan(txn, &self.fs, lower)?, None)
        };
        self.record_upper(txn, upper.clone(), Some(lower.clone()), private_backing);
        Ok(upper)
    }

    fn record_upper(
        &self,
        txn: &mut NamespaceWrite<'_>,
        location: Location,
        lower: Option<Location>,
        private_backing: Option<PrivateBackingLocator>,
    ) {
        self.owner
            .copied(txn, &self.fs, &location, lower, private_backing);
        txn.access().defer_drop(core::mem::replace(
            &mut *self.binding.lock(),
            OverlayBacking::leaf(location, true),
        ));
    }
}

fn checked_parent(
    access: NamespaceAccess<'_>,
    this: &WeakDirEntry,
    expected: &OverlayBacking,
) -> VfsResult<Option<(Arc<OverlayDir>, Arc<str>)>> {
    let entry = this.upgrade().ok_or(VfsError::BadState)?;
    let DentryPosition::Linked { parent, name } = entry.position() else {
        return if matches!(entry.position(), DentryPosition::Root) {
            Ok(None)
        } else {
            Err(VfsError::NotFound)
        };
    };
    let parent = parent.downcast::<OverlayDir>()?;
    let actual = parent.select(access, &name)?.ok_or(VfsError::NotFound)?;
    let matches = expected.same_binding(&actual);
    access.defer_drop(actual);
    if !matches {
        return Err(VfsError::NotFound);
    }
    Ok(Some((parent, name)))
}

fn validate_ancestors(access: NamespaceAccess<'_>, dir: &Arc<OverlayDir>) -> VfsResult<()> {
    let mut dir = dir.clone();
    loop {
        let binding = dir.backing.lock().clone();
        let Some((parent, _)) = checked_parent(access, &dir.this, &binding)? else {
            return Ok(());
        };
        dir = parent;
    }
}

pub(super) struct Temporary {
    pub(super) dir: Location,
    pub(super) name: String,
    pub(super) location: Location,
}

impl Temporary {
    pub(super) fn new(
        txn: &mut NamespaceWrite<'_>,
        fs: &OverlayFs,
        install: impl Fn(&mut NamespaceWrite<'_>, &Location, &str) -> NamespaceOutcome<InstallEffect>,
    ) -> VfsResult<Self> {
        Self::new_with_prefix(txn, fs, ".overlay-copy-", install)
    }

    fn new_with_prefix(
        txn: &mut NamespaceWrite<'_>,
        fs: &OverlayFs,
        prefix: &str,
        install: impl Fn(&mut NamespaceWrite<'_>, &Location, &str) -> NamespaceOutcome<InstallEffect>,
    ) -> VfsResult<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let work = fs.work_dir.as_ref().ok_or(VfsError::ReadOnlyFilesystem)?;
        for _ in 0..32 {
            let name = format!("{prefix}{:016x}", NEXT.fetch_add(1, Ordering::Relaxed));
            let result = install(txn, work, &name);
            match result.effect {
                InstallEffect::Installed(entry) => {
                    let location = Location::new(work.mountpoint().clone(), entry);
                    txn.access().defer_drop(location.clone());
                    let object = Self {
                        dir: work.clone(),
                        name,
                        location,
                    };
                    if let Err(error) = result.status {
                        object.discard(txn);
                        return Err(error);
                    }
                    return Ok(object);
                }
                InstallEffect::Unchanged if result.status == Err(VfsError::AlreadyExists) => {
                    continue;
                }
                _ => return result.status.and(Err(VfsError::Io)),
            }
        }
        Err(VfsError::ResourceBusy)
    }

    pub(super) fn remove(&self, txn: &mut NamespaceWrite<'_>) -> VfsResult<()> {
        // The writer is shared with all native mutations. Still require the
        // exact work binding; a newly reused slot is never cleanup's object.
        let Some(found) = lookup_native(txn.access(), &self.dir, &self.name)? else {
            return Ok(());
        };
        if !found.ptr_eq(&self.location) {
            return Ok(());
        }
        let outcome = self.dir.unlink_in(txn, &self.name, self.location.is_dir());
        outcome.status?;
        if !matches!(outcome.effect, RemoveEffect::Removed) {
            return Err(VfsError::Io);
        }
        Ok(())
    }

    pub(super) fn discard(&self, txn: &mut NamespaceWrite<'_>) {
        if let Err(error) = self.remove(txn) {
            log::warn!("cannot release overlay work entry: {error:?}");
        }
    }

    pub(super) fn publish(
        &self,
        txn: &mut NamespaceWrite<'_>,
        fs: &OverlayFs,
        dir: &Location,
        name: &str,
        options: RenameOptions,
    ) -> NamespaceOutcome<InstallEffect> {
        match lookup_native(txn.access(), &self.dir, &self.name) {
            Ok(Some(entry)) if entry.ptr_eq(&self.location) => {}
            Ok(_) => {
                return NamespaceOutcome::rejected(InstallEffect::Unchanged, VfsError::NotFound);
            }
            Err(error) => return NamespaceOutcome::rejected(InstallEffect::Unchanged, error),
        }
        let report =
            super::mutation::rename_native(txn, fs, &self.dir, &self.name, dir, name, options);
        match report {
            Ok(outcome) => {
                let effect = match outcome.effect.target {
                    SlotAfter::Source => InstallEffect::Installed(self.location.entry().clone()),
                    SlotAfter::Absent | SlotAfter::Target => InstallEffect::Unchanged,
                    SlotAfter::Indeterminate | SlotAfter::New(_) => InstallEffect::Indeterminate,
                };
                if !matches!(
                    outcome.effect.source,
                    SlotAfter::Absent | SlotAfter::Indeterminate
                ) {
                    self.discard(txn);
                }
                NamespaceOutcome {
                    effect,
                    status: outcome.status,
                }
            }
            Err(error) => {
                self.discard(txn);
                NamespaceOutcome::rejected(InstallEffect::Unchanged, error)
            }
        }
    }
}

fn copy_to_slot(
    txn: &mut NamespaceWrite<'_>,
    fs: &OverlayFs,
    lower: &Location,
    parent: &Location,
    name: &str,
) -> NamespaceOutcome<InstallEffect> {
    copy_to_slot_with_backing(txn, fs, lower, parent, name, false).0
}

fn copy_to_slot_with_backing(
    txn: &mut NamespaceWrite<'_>,
    fs: &OverlayFs,
    lower: &Location,
    parent: &Location,
    name: &str,
    need_private_backing: bool,
) -> (NamespaceOutcome<InstallEffect>, Option<Temporary>) {
    let temporary = match prepare_copy(txn, fs, lower) {
        Ok(temporary) => temporary,
        Err(error) => {
            return (
                NamespaceOutcome::rejected(InstallEffect::Unchanged, error),
                None,
            );
        }
    };
    if let Err(error) = copy_contents(txn, lower, &temporary.location) {
        temporary.discard(txn);
        return (
            NamespaceOutcome::rejected(InstallEffect::Unchanged, error),
            None,
        );
    }
    let private_backing = if need_private_backing {
        match create_private_backing_link(txn, fs, &temporary.location) {
            Ok(private) => Some(private),
            Err(error) => {
                temporary.discard(txn);
                return (
                    NamespaceOutcome::rejected(InstallEffect::Unchanged, error),
                    None,
                );
            }
        }
    } else {
        None
    };
    let outcome = temporary.publish(txn, fs, parent, name, RenameOptions::NO_REPLACE);
    (outcome, private_backing)
}

fn create_private_backing_link(
    txn: &mut NamespaceWrite<'_>,
    fs: &OverlayFs,
    target: &Location,
) -> VfsResult<Temporary> {
    Temporary::new_with_prefix(txn, fs, ".overlay-backing-", |txn, work, name| {
        work.link_in(txn, name, target)
    })
}

fn copy_into_private_backing(
    txn: &mut NamespaceWrite<'_>,
    fs: &OverlayFs,
    lower: &Location,
) -> VfsResult<Temporary> {
    let meta = lower.metadata()?;
    let temporary = Temporary::new_with_prefix(txn, fs, ".overlay-backing-", |txn, work, name| {
        work.create_in(
            txn,
            name,
            CreateSpec::Regular,
            CreateAttr::new(meta.mode, meta.uid, meta.gid),
        )
    })?;
    if let Err(error) = copy_contents(txn, lower, &temporary.location) {
        temporary.discard(txn);
        return Err(error);
    }
    Ok(temporary)
}

fn copy_into_orphan(
    txn: &mut NamespaceWrite<'_>,
    fs: &OverlayFs,
    lower: &Location,
) -> VfsResult<Location> {
    let temporary = prepare_copy(txn, fs, lower)?;
    temporary.remove(txn)?;
    copy_contents(txn, lower, &temporary.location)?;
    Ok(temporary.location)
}

fn prepare_copy(
    txn: &mut NamespaceWrite<'_>,
    fs: &OverlayFs,
    lower: &Location,
) -> VfsResult<Temporary> {
    let meta = lower.metadata()?;
    let target;
    let spec = match meta.node_type {
        NodeType::RegularFile => CreateSpec::Regular,
        NodeType::Directory => CreateSpec::Directory,
        NodeType::Symlink => {
            target = lower.read_link()?;
            CreateSpec::Symlink { target: &target }
        }
        NodeType::Fifo => CreateSpec::Fifo,
        NodeType::Socket => CreateSpec::Socket,
        NodeType::CharacterDevice => CreateSpec::CharacterDevice(meta.rdev),
        NodeType::BlockDevice => CreateSpec::BlockDevice(meta.rdev),
        NodeType::Unknown => return Err(VfsError::InvalidData),
    };
    Temporary::new(txn, fs, |txn, work, name| {
        work.create_in(
            txn,
            name,
            spec,
            CreateAttr::new(meta.mode, meta.uid, meta.gid),
        )
    })
}

fn native_object(
    txn: &mut NamespaceWrite<'_>,
    original: &Location,
    write: bool,
) -> VfsResult<Location> {
    let mut location = original.clone();
    while let Some(next) = if let Ok(file) = location.entry().downcast::<OverlayFile>() {
        Some(if write {
            file.ensure_upper_in(txn, false)?
        } else {
            file.current()
        })
    } else if let Ok(dir) = location.entry().downcast::<OverlayDir>() {
        if write {
            Some(dir.ensure_upper_in(txn)?)
        } else {
            None
        }
    } else {
        None
    } {
        txn.access().defer_drop(location);
        location = next;
    }
    Ok(location)
}

fn copy_contents(
    txn: &mut NamespaceWrite<'_>,
    lower: &Location,
    temporary: &Location,
) -> VfsResult<()> {
    let dst = native_object(txn, temporary, true)?;
    if lower.node_type() == NodeType::RegularFile {
        let src = native_object(txn, lower, false)?;
        let src = Arc::new(open_read(src)?);
        txn.access().defer_drop(src.clone());
        let writer = Arc::new(open_write(dst.clone())?);
        txn.access().defer_drop(writer.clone());
        let read = FileDataHandle::from_prepared_backing(&src)?;
        txn.access().defer_drop(read.clone());
        let write = FileDataHandle::from_prepared_backing(&writer)?;
        txn.access().defer_drop(write.clone());
        let mut offset = 0;
        let mut buf = [0u8; 4096];
        loop {
            let n = read.read_at(&mut buf, offset)?;
            if n == 0 {
                break;
            }
            let mut remaining = &buf[..n];
            while !remaining.is_empty() {
                let n = write.write_at(remaining, offset)?;
                if n == 0 {
                    return Err(VfsError::Io);
                }
                remaining = &remaining[n..];
                offset = offset.checked_add(n as u64).ok_or(VfsError::InvalidData)?;
            }
        }
        writer.set_len(read.len()?)?;
    }
    copy_xattrs(lower, &dst)?;
    let meta = lower.metadata()?;
    apply_upper_metadata_raw(
        &dst,
        MetadataUpdate {
            mode: Some(meta.mode),
            owner: Some((meta.uid, meta.gid)),
            atime: Some(meta.atime),
            mtime: Some(meta.mtime),
            ctime: Some(meta.ctime),
        },
    )
}

/// Applies metadata directly to a materialized upper backing without
/// re-acquiring an inner [`axfs_ng_vfs::InodeLock`].
///
/// Callers must already hold the outer overlay inode's metadata transaction or
/// own an unpublished copy-up temporary, preserving the strict lock order
/// `inode transaction -> namespace (overlay copy-up) -> backing/content -> admission -> fs`.
pub(super) fn apply_upper_metadata_raw(upper: &Location, update: MetadataUpdate) -> VfsResult<()> {
    if upper.is_readonly() {
        return Err(VfsError::ReadOnlyFilesystem);
    }
    upper.entry().apply_metadata_raw(update)
}

fn copy_xattrs(src: &Location, dst: &Location) -> VfsResult<()> {
    let names = match src.list_xattrs() {
        Ok(names) => names,
        Err(VfsError::OperationNotSupported | VfsError::Unsupported) => return Ok(()),
        Err(error) => return Err(error),
    };
    for name in names {
        let value = src.get_xattr(&name)?;
        match dst.set_xattr(&name, &value, XattrSetMode::Upsert) {
            Err(VfsError::OperationNotSupported | VfsError::Unsupported)
                if name.starts_with(b"user.") => {}
            result => result?,
        }
    }
    Ok(())
}

pub(super) fn open_read(loc: Location) -> VfsResult<File> {
    OpenOptions::new().read(true).open_loc(loc)?.into_file()
}
pub(super) fn open_write(loc: Location) -> VfsResult<File> {
    OpenOptions::new().write(true).open_loc(loc)?.into_file()
}
