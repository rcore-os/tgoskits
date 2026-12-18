use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
};
use core::sync::atomic::Ordering;

use inherit_methods_macro::inherit_methods;

use crate::{CachedWriteAdmission, DirEntry, RawSpinLock, VfsError, VfsResult};

/// Filesystem-wide statistics returned by [`FilesystemOps::stat`].
pub struct StatFs {
    /// Filesystem type magic number.
    pub fs_type: u32,
    /// Fundamental allocation block size in bytes.
    pub block_size: u32,
    /// Total number of data blocks in the filesystem.
    pub blocks: u64,
    /// Number of free data blocks.
    pub blocks_free: u64,
    /// Number of free blocks available to unprivileged callers.
    pub blocks_available: u64,

    /// Total number of inodes in the filesystem.
    pub file_count: u64,
    /// Number of unused inodes.
    pub free_file_count: u64,

    /// Maximum filename component length in bytes.
    pub name_length: u32,
    /// Optimal transfer block or fragment size in bytes.
    pub fragment_size: u32,
}

/// Shared ownership of a filesystem's mounts, including detached open files.
///
/// Implementations may retire filesystem caches on final release. Destruction
/// can perform blocking I/O and must occur outside mount topology locks.
pub trait FilesystemMountLease: Send + Sync + core::fmt::Debug {}

bitflags::bitflags! {
    /// Optional semantics that a filesystem provides to its consumers.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct FilesystemCapabilities: u8 {
        /// All names of one inode share its page cache.
        const SHARED_INODE_CACHE = 1 << 0;
        /// The directory backend can atomically exchange two names.
        const RENAME_EXCHANGE = 1 << 2;
    }
}

/// Trait for filesystem operations
pub trait FilesystemOps: Send + Sync {
    /// Returns the VFS domain that owns this filesystem instance.
    fn domain(&self) -> &Arc<crate::VfsDomain>;

    /// Gets the name of the filesystem
    fn name(&self) -> &str;

    /// Reports the optional semantics supported by this filesystem instance.
    fn capabilities(&self) -> FilesystemCapabilities {
        FilesystemCapabilities::empty()
    }

    /// Returns whether the native filesystem backend currently rejects writes.
    fn is_readonly(&self) -> bool {
        false
    }

    /// Reconfigures a native read-only backend before VFS publishes write access.
    /// Implementations retain the same filesystem and backing owner. A failure
    /// must keep write protection; devices without writable authority refuse it.
    fn remount_read_write(&self) -> VfsResult<()> {
        if self.is_readonly() {
            Err(crate::VfsError::PermissionDenied)
        } else {
            Ok(())
        }
    }

    /// Gets the root directory entry of the filesystem
    fn root_dir(&self) -> DirEntry;

    /// Retains mount ownership separately from cached inode references.
    /// Bind mounts and namespace copies retain the same filesystem lease.
    fn mount_lease(&self) -> Option<Arc<dyn FilesystemMountLease>> {
        None
    }

    /// Returns the optional boundary used to drain buffered writes and mmap
    /// dirtying before shutdown. Internal writeback uses a separate boundary.
    fn cached_write_admission(&self) -> Option<&dyn CachedWriteAdmission> {
        None
    }

    /// Returns statistics about the filesystem
    fn stat(&self) -> VfsResult<StatFs>;

    /// Flushes the filesystem, ensuring all data is written to disk
    fn flush(&self) -> VfsResult<()> {
        Ok(())
    }

    /// Flushes and shuts down the filesystem before its backing device becomes unavailable.
    fn shutdown(&self) -> VfsResult<()> {
        self.flush()
    }

    /// Returns whether `inode` has zero directory links and at most one remaining
    /// backend inode reference (the cache backing handle itself).
    fn is_sole_unlinked_inode(&self, _inode: InodeId) -> bool {
        false
    }
}

/// Stable identity shared by every mount of one filesystem instance within its domain.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct FilesystemId {
    domain: u64,
    instance: u64,
}

impl FilesystemId {
    /// Reserves an identity for a filesystem under construction.
    pub fn allocate(domain: &crate::VfsDomain) -> Self {
        let instance = domain
            .next_filesystem_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("filesystem identity space exhausted");
        Self {
            domain: domain.id,
            instance,
        }
    }
}

/// Inode number scoped to the filesystem that owns it.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct InodeId(u64);

impl InodeId {
    /// Lowest inode key used for a range covering an entire filesystem.
    pub const MIN: Self = Self(u64::MIN);
    /// Highest inode key used for a range covering an entire filesystem.
    pub const MAX: Self = Self(u64::MAX);

    /// Converts a filesystem-native number to the opaque VFS identity.
    pub const fn new(number: u64) -> Self {
        Self(number)
    }

    /// Returns the filesystem-native numeric value of this inode identity.
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Selects the writeback guarantees required by a filesystem backend.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CacheWriteback {
    /// Flush all selected pages, waiting for any in-flight access.
    Sync,
    /// Leave contended pages dirty for a later periodic pass.
    Periodic,
}

/// Runtime page-cache operations available to filesystem backends.
pub trait CacheHost: Send + Sync {
    /// Writes back cached files belonging to `id` using the requested `mode`.
    fn writeback_filesystem(&self, id: FilesystemId, mode: CacheWriteback) -> VfsResult<()>;

    /// Retires page-cache ownership for filesystem `id` after its last user leaves.
    fn retire_filesystem(&self, id: FilesystemId) -> VfsResult<()>;

    /// Notifies the page cache that `inode` reached zero directory links with no
    /// other backend inode references outside the cache backing handle.
    ///
    /// Open descriptors may still access and flush the inode; once the final
    /// dentry, descriptor, and backing reference leave, cached dirty pages are
    /// discarded instead of written back to disk.
    fn mark_inode_unlinked(&self, id: FilesystemId, inode: InodeId) {
        let _ = (id, inode);
    }

    /// Forgets cached state for an inode removed from the filesystem.
    fn forget_inode(&self, id: FilesystemId, inode: InodeId);

    /// Prunes cache entries with no live external owners and no dirty pages.
    fn prune_unused(&self);
}

/// VFS superblock flags shared by every mount of a filesystem instance.
#[derive(Debug)]
pub(crate) struct FilesystemMountState {
    pub(crate) id: FilesystemId,
    pub(crate) domain: Arc<crate::VfsDomain>,
    anonymous_device: u64,
    /// Orders VFS read-only publication and namespace write admission across aliases.
    pub(crate) write_policy: RawSpinLock<FilesystemWritePolicy>,
    pub(crate) inode_locks: ax_sync::RawSpinLock<BTreeMap<InodeId, Weak<ax_sync::Mutex<()>>>>,
    _instance_lease: Option<Arc<dyn FilesystemMountLease>>,
}

#[derive(Debug)]
pub(crate) struct FilesystemWritePolicy {
    pub(crate) readonly: bool,
    pub(crate) namespace_writers: usize,
}

impl FilesystemWritePolicy {
    pub(crate) fn set_readonly(&mut self, readonly: bool) -> VfsResult<()> {
        if readonly && !self.readonly && self.namespace_writers != 0 {
            return Err(VfsError::ResourceBusy);
        }
        self.readonly = readonly;
        Ok(())
    }
}

impl FilesystemMountState {
    pub(crate) fn new(
        domain: &Arc<crate::VfsDomain>,
        id: FilesystemId,
        readonly: bool,
        lease: Option<Arc<dyn FilesystemMountLease>>,
    ) -> Self {
        Self {
            id,
            domain: domain.clone(),
            anonymous_device: domain.next_device_number.fetch_add(1, Ordering::Relaxed),
            write_policy: RawSpinLock::new(FilesystemWritePolicy {
                readonly,
                namespace_writers: 0,
            }),
            inode_locks: ax_sync::RawSpinLock::new(BTreeMap::new()),
            _instance_lease: lease,
        }
    }

    /// Returns the inode-scoped sleeping mutex serializing metadata and content
    /// changes of `inode`, creating it on first use. Stale entries whose last
    /// handle is gone are pruned when a new lock is inserted. The registry
    /// spinlock is released before returning.
    pub(crate) fn get_or_create_inode_lock(&self, inode: InodeId) -> Arc<ax_sync::Mutex<()>> {
        let mut locks = self.inode_locks.lock();
        if let Some(existing) = locks.get(&inode).and_then(Weak::upgrade) {
            return existing;
        }
        locks.retain(|_, weak| weak.strong_count() > 0);
        let lock = Arc::new(ax_sync::Mutex::new(()));
        locks.insert(inode, Arc::downgrade(&lock));
        lock
    }

    pub(crate) fn is_readonly(&self) -> bool {
        self.write_policy.lock().readonly
    }

    pub(crate) fn set_readonly(&self, readonly: bool) -> VfsResult<()> {
        self.write_policy.lock().set_readonly(readonly)
    }
}

/// A shared handle to a mounted filesystem instance within one VFS domain.
///
/// Clones share the filesystem identity, mount state, and lifecycle lease.
#[derive(Clone)]
pub struct Filesystem {
    ops: Arc<dyn FilesystemOps>,
    pub(crate) mount_state: Arc<FilesystemMountState>,
}

/// A registry entry that does not extend a filesystem's lifetime.
#[derive(Clone)]
pub struct WeakFilesystem {
    ops: alloc::sync::Weak<dyn FilesystemOps>,
    mount_state: alloc::sync::Weak<FilesystemMountState>,
}

impl WeakFilesystem {
    /// Reports whether both filesystem owners are still present.
    pub fn is_alive(&self) -> bool {
        self.ops.strong_count() != 0 && self.mount_state.strong_count() != 0
    }

    /// Retains the instance only while a mount, file, or explicit owner is live.
    pub fn upgrade(&self) -> Option<Filesystem> {
        Some(Filesystem {
            ops: self.ops.upgrade()?,
            mount_state: self.mount_state.upgrade()?,
        })
    }
}

#[inherit_methods(from = "self.ops")]
impl Filesystem {
    /// Returns the VFS domain that owns this filesystem instance.
    pub fn domain(&self) -> &Arc<crate::VfsDomain> {
        self.ops.domain()
    }

    /// Creates a non-owning entry for shutdown and diagnostics registries.
    pub fn downgrade(&self) -> WeakFilesystem {
        WeakFilesystem {
            ops: Arc::downgrade(&self.ops),
            mount_state: Arc::downgrade(&self.mount_state),
        }
    }
    /// Returns the filesystem's registered name.
    pub fn name(&self) -> &str;

    /// Returns the root directory entry of the filesystem.
    pub fn root_dir(&self) -> DirEntry;

    /// Returns filesystem-wide usage statistics.
    pub fn stat(&self) -> VfsResult<StatFs>;

    /// Flushes and shuts down the filesystem before its backing store is released.
    pub fn shutdown(&self) -> VfsResult<()>;
}

impl Filesystem {
    /// Creates a filesystem instance. Clone this handle to share its mounts.
    pub fn new(domain: &Arc<crate::VfsDomain>, ops: Arc<dyn FilesystemOps>) -> Self {
        Self::new_with_mount_lease(domain, ops, None)
    }

    /// Creates an instance whose handles and mounts retain an external owner.
    pub fn new_with_mount_lease(
        domain: &Arc<crate::VfsDomain>,
        ops: Arc<dyn FilesystemOps>,
        lease: Option<Arc<dyn FilesystemMountLease>>,
    ) -> Self {
        assert!(
            Arc::ptr_eq(domain, ops.domain()),
            "filesystem domain mismatch"
        );
        let id = FilesystemId::allocate(domain);
        let mount_state = Arc::new(FilesystemMountState::new(
            domain,
            id,
            ops.is_readonly(),
            lease,
        ));
        Self { ops, mount_state }
    }

    /// Constructs a backend with its reserved identity before publishing a mount.
    pub fn try_new_with(
        domain: &Arc<crate::VfsDomain>,
        build: impl FnOnce(FilesystemId) -> VfsResult<Arc<dyn FilesystemOps>>,
    ) -> VfsResult<Self> {
        let id = FilesystemId::allocate(domain);
        let ops = build(id)?;
        if !Arc::ptr_eq(domain, ops.domain()) {
            return Err(VfsError::CrossesDevices);
        }
        let mount_state = Arc::new(FilesystemMountState::new(
            domain,
            id,
            ops.is_readonly(),
            None,
        ));
        Ok(Self { ops, mount_state })
    }

    /// Returns the identity shared by every mount of this filesystem instance.
    pub fn id(&self) -> FilesystemId {
        self.mount_state.id
    }

    /// Returns the device number shared by mounts that do not supply a backing device.
    pub fn anonymous_device(&self) -> u64 {
        self.mount_state.anonymous_device
    }

    /// Returns the VFS read-only state shared by all mounts of this instance.
    pub fn is_readonly(&self) -> bool {
        self.mount_state.is_readonly()
    }

    /// Configures shared VFS write protection without reconfiguring the device.
    ///
    /// A new restriction returns `ResourceBusy` while a namespace write holds
    /// write admission on any mount of this instance.
    pub fn set_readonly(&self, readonly: bool) -> VfsResult<()> {
        self.mount_state.set_readonly(readonly)
    }
}
