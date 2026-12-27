use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
};
use core::marker::PhantomPinned;

use ax_block::{BlockDevice, block::BlockRegion, os::waiters::TaskWaiters};
use ax_sync::{Mutex, MutexGuard};
use axfs_ng_vfs::{
    CacheHost, CacheWriteback, CachedWriteAdmission, DirEntry, Filesystem, FilesystemCapabilities,
    FilesystemId, FilesystemMountLease, FilesystemOps, InodeId, NamespaceWrite, Reference, StatFs,
    VfsDomain, VfsError, VfsResult, WeakDirEntry, path::MAX_NAME_LEN,
};
use slab::Slab;

use super::{
    dir::FatDirNode,
    disk::{SeekableDisk, SeekableDiskFlusher},
    ff,
    util::into_vfs_err,
};

pub struct FatFilesystemInner {
    pub inner: ff::FileSystem,
    inode_allocator: Slab<()>,
    namespace_uncertain: bool,
    // Cached writers can outlive a single FAT call. The same mutex that
    // serializes cursor users serializes their admission with closure.
    cached_writers: usize,
    closing: bool,
    _pinned: PhantomPinned,
}

impl FatFilesystemInner {
    pub(super) fn check_namespace(&self) -> VfsResult<()> {
        if self.namespace_uncertain {
            Err(VfsError::Io)
        } else {
            Ok(())
        }
    }

    pub(super) fn quarantine_namespace(&mut self) {
        // A partial write can expose a different SFN alias. Until remount,
        // do not authenticate any name by guessing which aliases changed.
        self.namespace_uncertain = true;
    }

    pub(crate) fn alloc_inode(&mut self) -> u64 {
        self.inode_allocator.insert(()) as u64 + 1
    }

    pub(crate) fn release_inode(&mut self, ino: u64) {
        self.inode_allocator.remove(ino as usize - 1);
    }
}

pub struct FatFilesystem {
    id: FilesystemId,
    cache: Arc<dyn CacheHost>,
    domain: Arc<VfsDomain>,
    inner: Mutex<FatFilesystemInner>,
    drained: TaskWaiters,
    pub(super) disk_flusher: SeekableDiskFlusher,
    self_ref: Weak<Self>,
    mount_lease: Mutex<Weak<FatMountLease>>,
    root_dir: Mutex<Option<WeakDirEntry>>,
    /// Original device authority, retained while current writes are revoked.
    permissions: Option<ax_block::VolumePermissions>,
}

/// A cached FAT cursor owns its filesystem and therefore the loop device.
/// Retire those cursors when the last mount leaves, before an unrelated
/// cache scan or another mount can observe the old device binding.
struct FatMountLease(Arc<FatFilesystem>);

impl core::fmt::Debug for FatMountLease {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("FatMountLease").field(&self.0.id).finish()
    }
}

impl FilesystemMountLease for FatMountLease {
    fn directory_cache_ownership(&self) -> axfs_ng_vfs::DirectoryCacheOwnership {
        axfs_ng_vfs::DirectoryCacheOwnership::BackendLease
    }
}

impl Drop for FatMountLease {
    fn drop(&mut self) {
        let fs = &self.0;
        // Serialize retirement with publication of the next mount. Cache
        // writeback may take the FAT lock, so never hold that lock here.
        let installed = fs.mount_lease.lock();
        if !core::ptr::eq(installed.as_ptr(), self) {
            return;
        }
        if let Err(error) = fs.cache.retire_filesystem(fs.id) {
            log::error!("failed to retire final FAT mount cache: {error:?}");
            return;
        }
        let root = fs.root_dir.lock().as_ref().and_then(WeakDirEntry::upgrade);
        if let Some(root) = root {
            root.as_dir()
                .expect("FAT root directory")
                .clear_cached_entries();
        }
    }
}

impl FatFilesystem {
    pub(super) fn mount(
        domain: &Arc<VfsDomain>,
        dev: Box<dyn BlockDevice>,
        region: BlockRegion,
        cache: Arc<dyn CacheHost>,
        permissions: Option<ax_block::VolumePermissions>,
    ) -> VfsResult<Filesystem> {
        let disk = SeekableDisk::new(dev, region);
        let disk_flusher = disk.flusher();
        let inner = FatFilesystemInner {
            inner: ff::FileSystem::new(disk, fatfs::FsOptions::new()).map_err(into_vfs_err)?,
            inode_allocator: Slab::new(),
            namespace_uncertain: false,
            cached_writers: 0,
            closing: false,
            _pinned: PhantomPinned,
        };
        Filesystem::try_new_with(domain, |id| {
            Ok(Arc::new_cyclic(|self_ref| Self {
                id,
                cache,
                domain: domain.clone(),
                inner: Mutex::new_initialized(inner),
                drained: TaskWaiters::new_initialized(),
                disk_flusher,
                self_ref: self_ref.clone(),
                mount_lease: Mutex::new_initialized(Weak::new()),
                root_dir: Mutex::new_initialized(None),
                permissions,
            }))
        })
    }
}

impl FatFilesystem {
    /// A removed FAT record has no orphan storage. Its closed, dirty pages
    /// must leave the writeback registry before the inode number is reused.
    pub(super) fn retire_file(&self, txn: &mut NamespaceWrite<'_>, entry: DirEntry) {
        let cache = self.cache.clone();
        let id = self.id;
        // Cache I/O can acquire the FAT mutex. Keep the node alive and
        // release both the native and namespace locks before draining it.
        txn.defer(move || cache.forget_inode(id, InodeId::new(entry.inode())));
    }

    /// Locks the shared FAT state.
    ///
    /// FAT operations may block on channel-backed block completion while this
    /// guard is held, so this state must never use an IRQ-disabling lock.
    pub(crate) fn lock(&self) -> MutexGuard<'_, FatFilesystemInner> {
        self.inner.lock()
    }

    pub(super) fn flush_metadata_buffer(&self, _state: &FatFilesystemInner) -> VfsResult<()> {
        self.disk_flusher
            .flush_metadata_buffer()
            .map_err(ax_fs_ng::block_error_to_vfs_error)
    }

    /// Cursor destruction still needs mutual exclusion after shutdown.
    /// Ordinary operations additionally require a live disk.
    pub(super) fn lock_live(&self) -> VfsResult<MutexGuard<'_, FatFilesystemInner>> {
        let state = self.lock();
        if state.closing && self.disk_flusher.is_closed() {
            return Err(VfsError::ResourceBusy);
        }
        Ok(state)
    }

    fn drain_and_close(&self) -> VfsResult<()> {
        while self.lock().cached_writers != 0 {
            self.drained
                .wait_while(|| self.lock().cached_writers != 0)
                .map_err(ax_fs_ng::block_error_to_vfs_error)?;
        }
        // Page writeback uses ordinary FAT operations, so the cursor lock
        // must remain available until the cache has completed its last pass.
        self.cache
            .writeback_filesystem(self.id, CacheWriteback::Sync)?;
        let _state = self.lock();
        self.disk_flusher
            .close()
            .map_err(ax_fs_ng::block_error_to_vfs_error)
    }
}

impl CachedWriteAdmission for FatFilesystem {
    fn acquire(&self) -> VfsResult<()> {
        let mut state = self.lock();
        if state.closing {
            return Err(VfsError::ResourceBusy);
        }
        state.cached_writers = state
            .cached_writers
            .checked_add(1)
            .ok_or(VfsError::ValueOverflow)?;
        Ok(())
    }

    fn release(&self) {
        let drained = {
            let mut state = self.lock();
            state.cached_writers -= 1;
            state.closing && state.cached_writers == 0
        };
        if drained {
            self.drained.notify_all();
        }
    }
}

impl FilesystemOps for FatFilesystem {
    fn domain(&self) -> &Arc<VfsDomain> {
        &self.domain
    }

    fn capabilities(&self) -> FilesystemCapabilities {
        FilesystemCapabilities::SHARED_INODE_CACHE
    }

    fn name(&self) -> &str {
        "vfat"
    }

    fn is_readonly(&self) -> bool {
        self.disk_flusher.is_read_only()
    }

    fn remount_read_write(&self) -> VfsResult<()> {
        // Every FAT operation holds this mutex. Keep permission restoration
        // serialized with disk I/O; publish VFS write access only on success.
        let _state = self.lock_live()?;
        if !self.disk_flusher.is_read_only() {
            return Ok(());
        }
        let permissions = self
            .permissions
            .as_ref()
            .ok_or(axfs_ng_vfs::VfsError::PermissionDenied)?;
        permissions
            .restore_read_write()
            .map_err(|error| match error {
                ax_block::BlockError::Unsupported => axfs_ng_vfs::VfsError::PermissionDenied,
                error => ax_fs_ng::block_error_to_vfs_error(error),
            })?;
        if let Err(error) = self.disk_flusher.flush() {
            // Failed reconfiguration must retain the old read-only backend,
            // matching the caller's unchanged VFS state.
            permissions
                .restrict_read_only()
                .map_err(ax_fs_ng::block_error_to_vfs_error)?;
            return Err(ax_fs_ng::block_error_to_vfs_error(error));
        }
        Ok(())
    }

    fn mount_lease(&self) -> Option<Arc<dyn FilesystemMountLease>> {
        let mut installed = self.mount_lease.lock();
        if let Some(lease) = installed.upgrade() {
            return Some(lease);
        }
        let lease = Arc::new(FatMountLease(
            self.self_ref.upgrade().expect("live FAT owner"),
        ));
        *installed = Arc::downgrade(&lease);
        Some(lease)
    }

    fn root_dir(&self) -> DirEntry {
        // The cache must not own the filesystem through its root inode.
        // Serialize publication so every live mount sees the same root.
        let mut root_dir = self.root_dir.lock();
        if let Some(root) = root_dir.as_ref().and_then(WeakDirEntry::upgrade) {
            return root;
        }

        let filesystem = self.self_ref.upgrade().expect("live filesystem owner");
        let root = {
            let mut inner = self.lock();
            let inode = inner.alloc_inode();
            DirEntry::new_dir(
                |entry| FatDirNode::into_dir_node(filesystem, inner.inner.root_dir(), inode, entry),
                Reference::root(),
            )
        };
        *root_dir = Some(root.downgrade());
        root
    }

    fn stat(&self) -> VfsResult<StatFs> {
        let fs = self.lock_live()?;
        let stats = fs.inner.stats().map_err(into_vfs_err)?;
        Ok(StatFs {
            fs_type: 0x4d44, // Linux MSDOS_SUPER_MAGIC
            block_size: stats.cluster_size() as _,
            blocks: stats.total_clusters() as _,
            blocks_free: stats.free_clusters() as _,
            blocks_available: stats.free_clusters() as _,

            file_count: 0,
            free_file_count: 0,

            name_length: MAX_NAME_LEN as _,
            fragment_size: 0,
        })
    }

    fn flush(&self) -> VfsResult<()> {
        let _state = self.lock_live()?;
        self.disk_flusher
            .flush()
            .map_err(ax_fs_ng::block_error_to_vfs_error)
    }

    fn cached_write_admission(&self) -> Option<&dyn CachedWriteAdmission> {
        Some(self)
    }

    fn shutdown(&self) -> VfsResult<()> {
        {
            let mut state = self.lock_live()?;
            if state.closing {
                return Err(VfsError::ResourceBusy);
            }
            state.closing = true;
        }
        self.drain_and_close()
            .inspect_err(|_| self.lock().closing = false)
    }
}
