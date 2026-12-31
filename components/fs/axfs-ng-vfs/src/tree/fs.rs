use alloc::{string::String, sync::Arc};
use core::any::Any;

use ax_sync::RawSpinLock;
use slab::Slab;

use super::DirMaker;
use crate::{
    DeviceId, DirEntry, DirNode, FileTime, Filesystem, FilesystemMountLease, FilesystemOps,
    InodeLock, Metadata, MetadataUpdate, NodeOps, NodePermission, NodeType, Reference, StatFs,
    VfsDomain, VfsResult, WeakDirEntry, path::MAX_NAME_LEN,
};

/// Returns a dummy filesystem statistics.
pub fn dummy_stat_fs(fs_type: u32) -> StatFs {
    StatFs {
        fs_type,
        block_size: 512,
        blocks: 100,
        blocks_free: 100,
        blocks_available: 100,

        file_count: 0,
        free_file_count: 0,

        name_length: MAX_NAME_LEN as _,
        fragment_size: 0,
    }
}

/// A simple filesystem implementation that uses a slab allocator for inodes.
pub struct SimpleFs {
    domain: Arc<VfsDomain>,
    name: String,
    fs_type: u32,
    inodes: RawSpinLock<Slab<()>>,
    root: RawSpinLock<Option<WeakDirEntry>>,
}

#[derive(Debug)]
struct TreeMountLease {
    root: DirEntry,
    _backend_lease: Option<Arc<dyn FilesystemMountLease>>,
}

impl FilesystemMountLease for TreeMountLease {}

impl Drop for TreeMountLease {
    fn drop(&mut self) {
        // Remove the positive dentry/parent cycles before releasing the tree.
        self.root
            .as_dir()
            .expect("tree root directory")
            .clear_cached_entries();
    }
}

impl SimpleFs {
    /// Creates a new simple filesystem.
    pub fn new_with(
        domain: &Arc<VfsDomain>,
        name: String,
        fs_type: u32,
        root: impl FnOnce(Arc<Self>) -> DirMaker,
    ) -> Filesystem {
        Self::new_with_mount_lease(domain, name, fs_type, None, root)
    }

    /// Creates a simple filesystem that retains an optional external mount lease.
    ///
    /// `lease` stays alive while mounts of the returned filesystem survive, and
    /// `root` builds the root directory operations after the filesystem handle
    /// is created.
    pub fn new_with_mount_lease(
        domain: &Arc<VfsDomain>,
        name: String,
        fs_type: u32,
        lease: Option<Arc<dyn FilesystemMountLease>>,
        root: impl FnOnce(Arc<Self>) -> DirMaker,
    ) -> Filesystem {
        let fs = Arc::new(Self {
            domain: domain.clone(),
            name,
            fs_type,
            inodes: RawSpinLock::new_initialized(Slab::new()),
            root: RawSpinLock::new_initialized(None),
        });
        let make_root = root(fs.clone());
        let root = DirEntry::new_dir(|this| DirNode::new(make_root(this)), Reference::root());
        *fs.root.lock_irqsave() = Some(root.downgrade());
        let tree = Arc::new(TreeMountLease {
            root,
            _backend_lease: lease,
        });
        Filesystem::new_with_mount_lease(domain, fs, Some(tree))
    }

    fn alloc_inode(&self) -> u64 {
        self.inodes.lock_irqsave().insert(()) as u64 + 1
    }

    fn release_inode(&self, ino: u64) {
        self.inodes.lock_irqsave().remove(ino as usize - 1);
    }
}

impl FilesystemOps for SimpleFs {
    fn domain(&self) -> &Arc<VfsDomain> {
        &self.domain
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn root_dir(&self) -> DirEntry {
        self.root
            .lock_irqsave()
            .as_ref()
            .and_then(WeakDirEntry::upgrade)
            .expect("published tree root")
    }

    fn stat(&self) -> VfsResult<StatFs> {
        Ok(dummy_stat_fs(self.fs_type))
    }
}

/// Filesystem node for [`SimpleFs`].
pub struct SimpleFsNode {
    fs: Arc<SimpleFs>,
    ino: u64,
    // RawSpinLock instead of Mutex: metadata may be read/updated on paths that
    // are already in atomic context (IRQs disabled), so a blocking mutex would
    // trigger a might_sleep() panic.
    pub(crate) metadata: RawSpinLock<Metadata>,
    mutation_lock: InodeLock,
}

impl SimpleFsNode {
    /// Creates a new filesystem node.
    pub fn new(fs: Arc<SimpleFs>, node_type: NodeType, mode: NodePermission) -> Self {
        let ino = fs.alloc_inode();
        let metadata = Metadata {
            device: 0,
            inode: ino,
            nlink: 1,
            mode,
            node_type,
            uid: 0,
            gid: 0,
            size: 0,
            block_size: 0,
            blocks: 0,
            rdev: DeviceId::default(),
            atime: FileTime::ZERO,
            mtime: FileTime::ZERO,
            ctime: FileTime::ZERO,
        };
        Self {
            fs,
            ino,
            metadata: RawSpinLock::new_initialized(metadata),
            mutation_lock: InodeLock::new(),
        }
    }
    /// Sets the driver number of a special inode assembled by this filesystem's caller.
    pub fn set_device_id(&self, id: DeviceId) {
        self.metadata.lock_irqsave().rdev = id;
    }

    /// Records a fixed `st_size` returned by [`NodeOps::metadata`] (and
    /// [`SpecialFsFile::len`](super::SpecialFsFile)) for pseudo files backed by
    /// a fixed-width kernel object or binary attribute (for example
    /// `/dev/mqueue` entries or sysfs binary attributes).
    ///
    /// Passing `0` clears the fixed size override so [`SimpleFsNode::metadata`]
    /// falls back to the node's live length.
    pub fn set_fixed_size(&self, size: u64) {
        self.metadata.lock_irqsave().size = size;
    }
}

impl Drop for SimpleFsNode {
    fn drop(&mut self) {
        self.fs.release_inode(self.ino);
    }
}

impl NodeOps for SimpleFsNode {
    fn inode(&self) -> u64 {
        self.ino
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        let mut metadata = self.metadata.lock_irqsave().clone();
        // A non-zero stored size is a fixed inode width recorded via
        // `SimpleFsNode::set_fixed_size` (e.g. mqueuefs `FILENT_SIZE` = 80 or
        // sysfs binary attributes); otherwise report the live content length.
        if metadata.size == 0 {
            metadata.size = self.len()?;
        }
        Ok(metadata)
    }

    fn len(&self) -> VfsResult<u64> {
        Ok(0)
    }

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        let mut metadata = self.metadata.lock_irqsave();
        if let Some(mode) = update.mode {
            metadata.mode = mode;
        }
        if let Some((uid, gid)) = update.owner {
            metadata.uid = uid;
            metadata.gid = gid;
        }
        if let Some(atime) = update.atime {
            metadata.atime = atime;
        }
        if let Some(mtime) = update.mtime {
            metadata.mtime = mtime;
        }
        if let Some(ctime) = update.ctime {
            metadata.ctime = ctime;
        }
        Ok(())
    }

    fn filesystem(&self) -> &dyn FilesystemOps {
        self.fs.as_ref()
    }

    fn sync(&self, _data_only: bool) -> VfsResult<()> {
        Ok(())
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn metadata_lock(&self) -> Option<&InodeLock> {
        Some(&self.mutation_lock)
    }
}
