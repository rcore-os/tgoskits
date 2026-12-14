use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
};
use core::marker::PhantomPinned;

use ax_block::{BlockDevice, block::BlockRegion, os::waiters::TaskWaiters};
use ax_sync::{Mutex, MutexGuard};
use axfs_ng_vfs::{
    CacheHost, CacheWriteback, CachedWriteAdmission, DirEntry, Filesystem, FilesystemId,
    FilesystemOps, Reference, StatFs, VfsDomain, VfsError, VfsResult, WeakDirEntry,
    path::MAX_NAME_LEN,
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
    // Cached writers can outlive a single FAT call. The same mutex that
    // serializes cursor users serializes their admission with closure.
    cached_writers: usize,
    closing: bool,
    _pinned: PhantomPinned,
}

impl FatFilesystemInner {
    pub(crate) fn alloc_inode(&mut self) -> u64 {
        self.inode_allocator.insert(()) as u64 + 1
    }

    pub(crate) fn release_inode(&mut self, ino: u64) {
        self.inode_allocator.remove(ino as usize - 1);
    }
}

pub struct FatFilesystem {
    inner: Mutex<FatFilesystemInner>,
    id: FilesystemId,
    cache: Arc<dyn CacheHost>,
    drained: TaskWaiters,
    disk_flusher: SeekableDiskFlusher,
    self_ref: Weak<Self>,
    root_dir: Mutex<Option<WeakDirEntry>>,
    /// Original device authority, retained while current writes are revoked.
    permissions: Option<ax_block::VolumePermissions>,
}

impl FatFilesystem {
    #[cfg(test)]
    pub(super) fn mount(
        domain: &Arc<VfsDomain>,
        dev: Box<dyn BlockDevice>,
        region: BlockRegion,
        permissions: Option<ax_block::VolumePermissions>,
    ) -> VfsResult<Filesystem> {
        Self::mount_with_cache(
            domain,
            dev,
            region,
            permissions,
            ax_fs_ng::block_filesystem::page_cache_host(),
        )
    }

    pub(super) fn mount_with_cache(
        domain: &Arc<VfsDomain>,
        dev: Box<dyn BlockDevice>,
        region: BlockRegion,
        permissions: Option<ax_block::VolumePermissions>,
        cache: Arc<dyn CacheHost>,
    ) -> VfsResult<Filesystem> {
        let disk = SeekableDisk::new(dev, region);
        let disk_flusher = disk.flusher();
        let inner = FatFilesystemInner {
            inner: ff::FileSystem::new(disk, fatfs::FsOptions::new()).map_err(into_vfs_err)?,
            inode_allocator: Slab::new(),
            cached_writers: 0,
            closing: false,
            _pinned: PhantomPinned,
        };
        Filesystem::try_new_with(domain, |id| {
            Ok(Arc::<Self>::new_cyclic(|self_ref| Self {
                id,
                cache,
                drained: TaskWaiters::new(),
                inner: Mutex::new(inner),
                disk_flusher,
                self_ref: self_ref.clone(),
                root_dir: Mutex::new(None),
                permissions,
            }))
        })
    }
}

impl FatFilesystem {
    /// Locks the shared FAT state.
    ///
    /// FAT operations may block on channel-backed block completion while this
    /// guard is held, so this state must never use an IRQ-disabling lock.
    pub(crate) fn lock(&self) -> MutexGuard<'_, FatFilesystemInner> {
        self.inner.lock()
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
            fs_type: 0x65735546, // fuse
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
