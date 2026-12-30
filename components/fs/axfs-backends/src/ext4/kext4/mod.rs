//! TGOSKits binding for the portable ext4 state machine.
//!
//! The engine owns the volume. File identities retain validated query results.
//! Only weak references point back into the VFS tree.

use alloc::{
    boxed::Box,
    collections::BTreeMap,
    sync::{Arc, Weak},
};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ::kext4::{Error, Ext4Error, Operation, Output};
use ax_block::{BlockDevice, BlockRegion, VolumePermissions, os::sync::Mutex};
use ax_fs_ng::block_filesystem::BlockFilesystemAccess;
use axfs_ng_vfs::{
    CacheHost, DirEntry, DirNode, FileNode, Filesystem, FilesystemId, FilesystemOps, InodeId,
    InodeLock, NodeType, RawSpinLock, Reference, StatFs, TypeMap, VfsDomain, VfsError, VfsFuture,
    VfsResult, WeakDirEntry, WritebackPolicy,
};

mod device;
mod directory;
mod engine;
pub(super) mod grow;
mod inode;
mod lifecycle;
mod reservation;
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
    let mode = if access.is_strict_read_only() {
        MountMode::CleanReadOnly
    } else if readonly {
        MountMode::ReadOnly
    } else {
        MountMode::ReadWrite
    };
    let ready = ReadyVolume::open(volume, mode).await?;
    if readonly {
        access.restrict_read_only()?;
    }
    log::info!(
        "ext4: kext4 mounted, block size {}, readonly={readonly}",
        ready.engine.core.block_size()
    );
    ready.publish(domain, cache, access.into_permissions())
}

enum MountMode {
    ReadWrite,
    ReadOnly,
    CleanReadOnly,
}

// Both normal mounting and online root preparation validate the same
// recovered root before a VFS identity or a timer can escape.
struct ReadyVolume {
    engine: Arc<Engine>,
    root_policy: WritebackPolicy,
}

impl ReadyVolume {
    async fn open(volume: Arc<Volume>, mode: MountMode) -> VfsResult<Self> {
        let engine = recover(volume, !matches!(mode, MountMode::ReadWrite)).await?;
        if matches!(mode, MountMode::CleanReadOnly) {
            engine.execute(Some(Operation::CheckClean)).await?;
        }
        let Output::Metadata(root) = engine.execute(Some(Operation::Stat { ino: 2 })).await? else {
            return Err(VfsError::InvalidData);
        };
        if NodeType::from((root.mode >> 12) as u8) != NodeType::Directory {
            return Err(VfsError::FilesystemCorrupted);
        }
        Ok(Self {
            engine,
            root_policy: writeback_policy(root.flags),
        })
    }

    fn publish(
        self,
        domain: &Arc<VfsDomain>,
        cache: Arc<dyn CacheHost>,
        permissions: Option<VolumePermissions>,
    ) -> VfsResult<Filesystem> {
        let Self {
            engine,
            root_policy,
        } = self;
        let readonly = engine.core.is_readonly();
        let timer = (!readonly && engine.core.superblock().features().has_journal())
            .then(|| runtime::JournalTimer::start(&engine))
            .transpose()?;
        Filesystem::try_new_with(domain, |id| {
            let fs = Arc::new_cyclic(|weak| Ext4Filesystem {
                id,
                domain: domain.clone(),
                engine,
                cache,
                readonly,
                _permissions: permissions,
                _timer: timer,
                cached_writes: Default::default(),
                this: weak.clone(),
                root_policy,
                root: Mutex::new_initialized(None),
                identities: Mutex::new_initialized(BTreeMap::new()),
            });
            Ok(fs)
        })
    }
}

// The binding exposes no mutation of persistent inode flags. All aliases
// can use this policy for the lifetime of the inode without a stat query.
fn writeback_policy(flags: u32) -> WritebackPolicy {
    use ::kext4::disk::inode::{EXT4_DIRSYNC_FL, EXT4_SYNC_FL};

    let mut policy = WritebackPolicy::empty();
    policy.set(WritebackPolicy::SYNCHRONOUS, flags & EXT4_SYNC_FL != 0);
    policy.set(
        WritebackPolicy::DIRECTORY_SYNC,
        flags & EXT4_DIRSYNC_FL != 0,
    );
    policy
}

/// Recovery has sole ownership of the device and cannot publish a partial
/// root. Re-read the superblock after each change to its orphan head.
async fn recover(volume: Arc<Volume>, readonly: bool) -> VfsResult<Arc<Engine>> {
    let mut previous = None;
    loop {
        let bytes = volume.superblock().await?;
        let core = volume.open(&bytes, readonly).await?;
        volume.check_geometry(core.superblock())?;
        let dirty = core.superblock().features().needs_recovery();
        let orphan = (
            core.superblock().last_orphan(),
            core.superblock().features().has_orphan_present(),
        );
        let mut engine = Engine::new(core, volume.clone())?;
        if !dirty {
            check_groups(&mut engine).await?;
        }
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

/// Screen every group before orphan cleanup or publication. At most sixteen
/// descriptor blocks are retained at a time, even for large volumes.
async fn check_groups(engine: &mut Arc<Engine>) -> VfsResult<()> {
    loop {
        let Output::GroupLayout(window) = engine.execute(Some(Operation::ReadGroupLayout)).await?
        else {
            return Err(VfsError::Io);
        };
        // No root identity or journal worker can share this mount yet.
        let core = &mut Arc::get_mut(engine).ok_or(VfsError::BadState)?.core;
        if core.add_group_layout(window).map_err(vfs_error)? {
            return Ok(());
        }
    }
}

struct Ext4Filesystem {
    id: FilesystemId,
    domain: Arc<VfsDomain>,
    engine: Arc<Engine>,
    cache: Arc<dyn CacheHost>,
    _permissions: Option<VolumePermissions>,
    _timer: Option<runtime::JournalTimer>,
    cached_writes: lifecycle::CachedWrites,
    readonly: bool,
    this: Weak<Self>,
    root_policy: WritebackPolicy,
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
        identity.size_hint.store(metadata.size, Ordering::Relaxed);
        let policy = writeback_policy(metadata.flags);
        let inode = |this| {
            Arc::new(Inode {
                identity: identity.clone(),
                policy,
                this,
            })
        };
        Ok(match NodeType::from((metadata.mode >> 12) as u8) {
            NodeType::Directory => {
                DirEntry::new_dir(|this| DirNode::new(inode(Some(this))), reference)
            }
            NodeType::RegularFile => {
                DirEntry::new_file(FileNode::new(identity.regular_file(policy)), reference)
            }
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
            snapshots: engine::Snapshots::new(),
            times: Default::default(),
            size_hint: AtomicU64::new(0),
            writes: lifecycle::Lifecycle::new(),
            reservations: lifecycle::Lifecycle::new(),
            file: Mutex::new_initialized(Weak::new()),
            extensions: RawSpinLock::new_initialized(TypeMap::new()),
            removed: AtomicBool::new(false),
        });
        entries.insert(ino, Arc::downgrade(&identity));
        identity
    }
}

impl axfs_ng_vfs::CachedWriteAdmission for Ext4Filesystem {
    fn acquire(&self) -> VfsResult<()> {
        if self.readonly {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        self.engine.volume.check_lease()?;
        if self.engine.aborted.load(Ordering::Acquire) {
            return Err(VfsError::Io);
        }
        self.cached_writes.acquire()
    }

    fn release(&self) {
        self.cached_writes.release();
    }
}

impl FilesystemOps for Ext4Filesystem {
    fn cached_write_admission(&self) -> Option<&dyn axfs_ng_vfs::CachedWriteAdmission> {
        Some(self)
    }

    fn domain(&self) -> &Arc<VfsDomain> {
        &self.domain
    }
    fn capabilities(&self) -> axfs_ng_vfs::FilesystemCapabilities {
        use axfs_ng_vfs::FilesystemCapabilities;
        FilesystemCapabilities::SHARED_INODE_CACHE.union(FilesystemCapabilities::RENAME_EXCHANGE)
    }

    fn is_sole_unlinked_inode(&self, inode: InodeId) -> bool {
        let Ok(ino) = u32::try_from(inode.get()) else {
            return false;
        };
        let identity = self.identities.lock().get(&ino).and_then(Weak::upgrade);
        identity.is_some_and(|identity| identity.removed.load(Ordering::Acquire))
    }

    fn name(&self) -> &str {
        "ext4"
    }
    fn is_readonly(&self) -> bool {
        self.readonly
            || self.engine.volume.check_lease().is_err()
            || self.engine.aborted.load(Ordering::Acquire)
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
                    policy: self.root_policy,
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
            let Output::Overhead(overhead) = self.run_async(Operation::Overhead).await? else {
                return Err(VfsError::Io);
            };
            let sb = self.engine.core.superblock();
            Ok(StatFs {
                fs_type: 0xef53,
                block_size: sb.block_size(),
                blocks: sb
                    .blocks_count()
                    .checked_sub(overhead)
                    .ok_or(VfsError::FilesystemCorrupted)?,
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
        wait(self.cached_writes.close())?;
        if let Err(error) = self.flush() {
            self.cached_writes.reopen();
            return Err(error);
        }
        wait(self.engine.shutdown())?;
        self.cache.retire_filesystem(self.id)?;
        self.engine.volume.release_mmp()
    }
}

struct Inode {
    identity: Arc<Identity>,
    policy: WritebackPolicy,
    this: Option<WeakDirEntry>,
}

impl Inode {
    fn fs(&self) -> &Arc<Ext4Filesystem> {
        &self.identity.fs
    }
    async fn access_file(&self, operation: Operation) -> VfsResult<Output> {
        self.fs()
            .engine
            .execute_file(operation, self.identity.clone(), false)
            .await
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
    snapshots: engine::Snapshots,
    times: axfs_ng_vfs::BufferedFileTimes,
    // Chooses a lookup only. Every physical address and size change must
    // still be validated by the engine under the inode layout admission.
    size_hint: AtomicU64,
    writes: Arc<lifecycle::Lifecycle>,
    reservations: Arc<lifecycle::Lifecycle>,
    file: Mutex<Weak<Inode>>,
    extensions: RawSpinLock<TypeMap>,
    removed: AtomicBool,
}

impl Identity {
    // All aliases must contribute to the backing FileNode reference count
    // used by the cache to distinguish last close from a detached live path.
    fn regular_file(self: &Arc<Self>, policy: WritebackPolicy) -> Arc<Inode> {
        let mut slot = self.file.lock();
        if let Some(file) = slot.upgrade() {
            return file;
        }
        let file = Arc::new(Inode {
            identity: self.clone(),
            policy,
            this: None,
        });
        *slot = Arc::downgrade(&file);
        file
    }

    fn mark_removed(&self) {
        self.removed.store(true, Ordering::Release);
        self.fs
            .cache
            .mark_inode_unlinked(self.fs.id, InodeId::new(self.ino.into()));
    }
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
            // Forget before releasing the on-disk number for reuse.
            mount.cache.forget_inode(mount.id, InodeId::new(ino.into()));
            let result = wait(mount.engine.run_admitted(Some(Operation::Evict { ino })));
            if let Err(error) = result {
                log::error!("kext4 orphan {ino} retained: {error}");
            }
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
        Error::Pending | Error::Conflict => VfsError::WouldBlock,
        Error::Busy => VfsError::ResourceBusy,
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
