//! TGOSKits binding for the portable ext4 state machine.
//!
//! The mount owns the volume and delegates every operation to one request.
//! Only weak references point back into the VFS tree.

use alloc::{
    boxed::Box,
    collections::BTreeMap,
    sync::{Arc, Weak},
};
use core::sync::atomic::{AtomicBool, Ordering};

use ::kext4::{Error, Ext4Error, Filesystem as Core, Operation, Output};
use ax_block::{BlockDevice, BlockRegion, VolumePermissions, os::sync::Mutex};
use ax_fs_ng::block_filesystem::BlockFilesystemAccess;
use axfs_ng_vfs::{
    CacheHost, DirEntry, DirNode, FileNode, Filesystem, FilesystemId, FilesystemOps, InodeId,
    InodeLock, NodeType, RawSpinLock, Reference, StatFs, TypeMap, VfsDomain, VfsError, VfsFuture,
    VfsResult, WeakDirEntry,
};

mod device;
mod directory;
mod engine;
pub(super) mod grow;
mod inode;
mod lifecycle;
mod runtime;
mod xattr;

use device::Volume;
use engine::Engine;
pub(super) use runtime::wait;

pub(super) async fn mount(
    domain: &Arc<VfsDomain>,
    device: Box<dyn BlockDevice>,
    region: BlockRegion,
    access: BlockFilesystemAccess,
    cache: Arc<dyn CacheHost>,
) -> VfsResult<Filesystem> {
    let readonly = access.is_read_only();
    if !readonly && (device.is_read_only() || access.source_read_only()?) {
        return Err(VfsError::ReadOnlyFilesystem);
    }
    let volume = Arc::new(Volume::new(device, region)?);
    let engine = recover(volume, readonly).await?;
    let Output::Metadata(root) = engine.execute(Some(Operation::Stat { ino: 2 })).await? else {
        return Err(VfsError::InvalidData);
    };
    if NodeType::from((root.mode >> 12) as u8) != NodeType::Directory {
        return Err(VfsError::FilesystemCorrupted);
    }
    if readonly {
        access.restrict_read_only()?;
    }
    log::info!(
        "ext4: kext4 mounted, block size {}, readonly={readonly}",
        engine.core.block_size()
    );
    publish(domain, engine, cache, readonly, access.into_permissions())
}

fn publish(
    domain: &Arc<VfsDomain>,
    engine: Arc<Engine>,
    cache: Arc<dyn CacheHost>,
    readonly: bool,
    permissions: Option<VolumePermissions>,
) -> VfsResult<Filesystem> {
    Filesystem::try_new_with(domain, |id| {
        let fs = Arc::new_cyclic(|weak| Ext4Filesystem {
            id,
            domain: domain.clone(),
            engine,
            cache,
            readonly,
            _permissions: permissions,
            this: weak.clone(),
            root: Mutex::new_initialized(None),
            identities: Mutex::new_initialized(BTreeMap::new()),
        });
        Ok(fs)
    })
}

/// Recovery has sole ownership of the device and cannot publish a partial
/// root. Re-read the superblock after each change to its orphan head.
async fn recover(volume: Arc<Volume>, readonly: bool) -> VfsResult<Arc<Engine>> {
    let mut previous = None;
    loop {
        let bytes = volume.superblock().await?;
        let core = Core::open(&bytes, volume.bytes, readonly).map_err(vfs_error)?;
        volume.check_geometry(core.superblock())?;
        let dirty = core.superblock().features().needs_recovery();
        let orphan = (
            core.superblock().last_orphan(),
            core.superblock().features().has_orphan_present(),
        );
        let engine = Engine::new(core, volume.clone())?;
        if !dirty && orphan == (0, false) {
            return Ok(engine);
        }
        if previous == Some((dirty, orphan)) {
            return Err(VfsError::FilesystemCorrupted);
        }
        previous = Some((dirty, orphan));
        engine
            .execute((!dirty).then_some(Operation::RecoverOrphans))
            .await?;
    }
}

struct Ext4Filesystem {
    id: FilesystemId,
    domain: Arc<VfsDomain>,
    engine: Arc<Engine>,
    cache: Arc<dyn CacheHost>,
    _permissions: Option<VolumePermissions>,
    readonly: bool,
    this: Weak<Self>,
    root: Mutex<Option<WeakDirEntry>>,
    identities: Mutex<BTreeMap<u32, Weak<Identity>>>,
}

impl Ext4Filesystem {
    fn run(&self, operation: Operation) -> VfsResult<Output> {
        wait(self.run_async(operation))
    }

    async fn run_async(&self, operation: Operation) -> VfsResult<Output> {
        self.engine.execute(Some(operation)).await
    }

    fn entry(
        self: &Arc<Self>,
        parent: DirEntry,
        name: &str,
        metadata: ::kext4::Metadata,
    ) -> VfsResult<DirEntry> {
        let reference = Reference::new(Some(parent), name.into());
        let identity = self.retain(metadata.ino);
        let inode = |this| Arc::new(Inode { identity, this });
        Ok(match NodeType::from((metadata.mode >> 12) as u8) {
            NodeType::Directory => {
                DirEntry::new_dir(|this| DirNode::new(inode(Some(this))), reference)
            }
            NodeType::RegularFile => DirEntry::new_file(FileNode::new(inode(None)), reference),
            NodeType::Symlink => DirEntry::new_symlink(inode(None), reference),
            kind => DirEntry::new_special(
                inode(None),
                kind.try_into().map_err(|_| VfsError::FilesystemCorrupted)?,
                reference,
            ),
        })
    }

    fn retain(self: &Arc<Self>, ino: u32) -> Arc<Identity> {
        let mut entries = self.identities.lock();
        if let Some(identity) = entries.get(&ino).and_then(Weak::upgrade) {
            return identity;
        }
        let identity = Arc::new(Identity {
            fs: self.clone(),
            ino,
            lock: InodeLock::new(),
            extensions: RawSpinLock::new_initialized(TypeMap::new()),
            removed: AtomicBool::new(false),
        });
        entries.insert(ino, Arc::downgrade(&identity));
        identity
    }
}

impl FilesystemOps for Ext4Filesystem {
    fn domain(&self) -> &Arc<VfsDomain> {
        &self.domain
    }
    fn name(&self) -> &str {
        "ext4"
    }
    fn is_readonly(&self) -> bool {
        self.readonly || self.engine.aborted.load(Ordering::Acquire)
    }

    fn root_dir(&self) -> DirEntry {
        let mut root = self.root.lock();
        if let Some(entry) = root.as_ref().and_then(WeakDirEntry::upgrade) {
            return entry;
        }
        let identity = self.this.upgrade().expect("live mount owns root").retain(2);
        let entry = DirEntry::new_dir(
            |this| {
                DirNode::new(Arc::new(Inode {
                    identity,
                    this: Some(this),
                }))
            },
            Reference::root(),
        );
        *root = Some(entry.downgrade());
        entry
    }

    fn stat(&self) -> VfsResult<StatFs> {
        wait(self.stat_async())
    }
    fn stat_async(&self) -> VfsFuture<'_, StatFs> {
        Box::pin(async move {
            let Output::Space {
                free_blocks,
                free_inodes,
            } = self.run_async(Operation::Space).await?
            else {
                return Err(VfsError::Io);
            };
            let sb = self.engine.core.superblock();
            Ok(StatFs {
                fs_type: 0xef53,
                block_size: sb.block_size(),
                blocks: sb.blocks_count(),
                blocks_free: free_blocks,
                blocks_available: free_blocks.saturating_sub(sb.reserved_blocks_count()),
                file_count: sb.inodes_count().into(),
                free_file_count: free_inodes.into(),
                name_length: 255,
                fragment_size: sb.block_size(),
            })
        })
    }

    fn wait_namespace(&self, future: VfsFuture<'_, ()>) -> VfsResult<()> {
        wait(future)
    }

    fn flush(&self) -> VfsResult<()> {
        wait(self.flush_async())
    }
    fn flush_async(&self) -> VfsFuture<'_, ()> {
        Box::pin(async move {
            self.cache
                .writeback_filesystem_async(self.id, axfs_ng_vfs::CacheWriteback::Sync)
                .await?;
            self.run_async(Operation::Sync).await.map(|_| ())
        })
    }

    fn shutdown(&self) -> VfsResult<()> {
        self.flush()?;
        wait(self.engine.shutdown())?;
        self.cache.retire_filesystem(self.id)
    }
}

struct Inode {
    identity: Arc<Identity>,
    this: Option<WeakDirEntry>,
}

impl Inode {
    fn fs(&self) -> &Arc<Ext4Filesystem> {
        &self.identity.fs
    }
    fn number(&self) -> u32 {
        self.identity.ino
    }
}

/// Hard links share extensions, metadata exclusion and last-close ownership.
struct Identity {
    fs: Arc<Ext4Filesystem>,
    ino: u32,
    lock: InodeLock,
    extensions: RawSpinLock<TypeMap>,
    removed: AtomicBool,
}

impl Drop for Identity {
    fn drop(&mut self) {
        let mut identities = self.fs.identities.lock();
        if identities
            .get(&self.ino)
            .is_some_and(|weak| core::ptr::eq(weak.as_ptr(), self))
        {
            identities.remove(&self.ino);
        }
        drop(identities);
        if !self.removed.load(Ordering::Acquire) {
            return;
        }
        let ino = self.ino;
        let mount = self.fs.clone();
        let Ok(admission) = mount.engine.admit() else {
            return;
        };
        self.fs.engine.reaper.enqueue(Box::new(move || {
            let _admission = admission;
            let result = wait(mount.engine.run_admitted(Some(Operation::Evict { ino })));
            if let Err(error) = result {
                log::error!("kext4 orphan {ino} retained: {error}");
            }
            mount.cache.forget_inode(mount.id, InodeId::new(ino.into()));
        }));
    }
}

fn vfs_error(error: Error) -> VfsError {
    match error {
        Error::Disk(
            Ext4Error::Unsupported(_)
            | Ext4Error::UnsupportedFeature { .. }
            | Ext4Error::UnsupportedJournalFeature { .. },
        )
        | Error::Unsupported => VfsError::OperationNotSupported,
        Error::Disk(Ext4Error::Io | Ext4Error::JournalAborted) | Error::Io => VfsError::Io,
        Error::Disk(_) | Error::Corrupt => VfsError::FilesystemCorrupted,
        Error::Pending | Error::Busy => VfsError::WouldBlock,
        Error::Invalid => VfsError::InvalidInput,
        Error::NotFound => VfsError::NotFound,
        Error::NoAttribute => VfsError::DataMissing,
        Error::Exists => VfsError::AlreadyExists,
        Error::NotDirectory => VfsError::NotADirectory,
        Error::IsDirectory => VfsError::IsADirectory,
        Error::NotEmpty => VfsError::DirectoryNotEmpty,
        Error::NoSpace => VfsError::StorageFull,
        Error::QuotaExceeded => VfsError::QuotaExceeded,
        Error::CrossProject => VfsError::CrossesDevices,
        Error::ReadOnly => VfsError::ReadOnlyFilesystem,
        Error::Cancelled => VfsError::Interrupted,
        Error::Overflow => VfsError::ValueOverflow,
    }
}

#[cfg(all(test, feature = "host-test", feature = "vfs"))]
mod tests;
