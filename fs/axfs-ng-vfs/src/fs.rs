use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

use ax_sync::Mutex;
use inherit_methods_macro::inherit_methods;

use crate::{CachedWriteAdmission, DentryRemovals, DirEntry, FileRangeOperation, VfsResult};

pub struct StatFs {
    pub fs_type: u32,
    pub block_size: u32,
    pub blocks: u64,
    pub blocks_free: u64,
    pub blocks_available: u64,

    pub file_count: u64,
    pub free_file_count: u64,

    pub name_length: u32,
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
    /// Gets the name of the filesystem
    fn name(&self) -> &str;

    /// Reports the optional semantics supported by this filesystem instance.
    fn capabilities(&self) -> FilesystemCapabilities {
        FilesystemCapabilities::empty()
    }

    /// Rejects range operations the filesystem cannot provide before the
    /// shared cache changes any mappings. The range implementation checks
    /// its remaining constraints against the file and the requested offsets.
    fn validate_range_operation(&self, _operation: FileRangeOperation) -> VfsResult<()> {
        Ok(())
    }

    /// Returns whether the native filesystem backend currently rejects writes.
    fn is_readonly(&self) -> bool {
        false
    }

    /// Checks whether removed inodes still need a writable filesystem.
    /// Called with new writers excluded before a read-only transition.
    fn check_remount_readonly(&self) -> VfsResult<()> {
        if self
            .dentry_removals()
            .is_some_and(|removals| removals.has_pending())
        {
            Err(crate::VfsError::ResourceBusy)
        } else {
            Ok(())
        }
    }

    /// Tracks removals in the VFS directory cache for filesystems with
    /// name-backed handles. Native inode backends report their own reaps.
    fn dentry_removals(&self) -> Option<&DentryRemovals> {
        None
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

/// Quota for the data pages of a resident filesystem instance.
pub trait ResidentPageQuota: Send + Sync {
    /// Reserves one page before it may become visible to readers.
    fn reserve_page(&self) -> VfsResult<()>;
    /// Returns a previous reservation on rollback, truncation, or final drop.
    fn release_page(&self);
}

/// Runtime page-cache operations available to filesystem backends.
pub trait CacheHost: Send + Sync {
    fn writeback_filesystem(&self, id: FilesystemId, mode: CacheWriteback) -> VfsResult<()>;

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

    fn forget_inode(&self, id: FilesystemId, inode: InodeId);

    fn prune_unused(&self);
}

/// VFS superblock flags shared by every mount of a filesystem instance.
pub(crate) struct FilesystemMountState {
    pub(crate) id: FilesystemId,
    pub(crate) domain: Arc<crate::VfsDomain>,
    anonymous_device: u64,
    readonly: AtomicBool,
    writers: Mutex<usize>,
    _instance_lease: Option<Arc<dyn FilesystemMountLease>>,
}

impl core::fmt::Debug for FilesystemMountState {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("FilesystemMountState")
            .field("id", &self.id)
            .field("readonly", &self.is_readonly())
            .finish_non_exhaustive()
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
            readonly: AtomicBool::new(readonly),
            writers: Mutex::new(0),
            _instance_lease: lease,
        }
    }

    pub(crate) fn is_readonly(&self) -> bool {
        self.readonly.load(Ordering::Acquire)
    }

    pub(crate) fn set_readonly(&self, readonly: bool) {
        self.readonly.store(readonly, Ordering::Release);
    }

    pub(crate) fn acquire_writer(self: &Arc<Self>) -> VfsResult<FilesystemWriter> {
        let mut writers = self.writers.lock();
        if self.is_readonly() {
            return Err(crate::VfsError::ReadOnlyFilesystem);
        }
        *writers = writers
            .checked_add(1)
            .ok_or(crate::VfsError::ValueOverflow)?;
        Ok(FilesystemWriter(self.clone()))
    }

    pub(crate) fn reconfigure(
        &self,
        readonly: Option<bool>,
        commit: impl FnOnce() -> VfsResult<()>,
    ) -> VfsResult<()> {
        // A new writer cannot enter between the last-writer check, backend
        // reconfiguration and publication of the shared superblock flags.
        let writers = self.writers.lock();
        if readonly == Some(true) && *writers != 0 {
            return Err(crate::VfsError::ResourceBusy);
        }
        commit()?;
        if let Some(readonly) = readonly {
            self.set_readonly(readonly);
        }
        Ok(())
    }
}

/// Keeps a filesystem writable while an open file description or its mapping lives.
pub struct FilesystemWriter(Arc<FilesystemMountState>);

impl Drop for FilesystemWriter {
    fn drop(&mut self) {
        *self.0.writers.lock() -= 1;
    }
}

/// A selected mount root and the backend resources required to keep the view alive.
#[derive(Debug)]
pub(crate) struct FilesystemMountView {
    root: DirEntry,
    _lease: Arc<dyn FilesystemMountLease>,
}

#[derive(Clone)]
pub struct Filesystem {
    ops: Arc<dyn FilesystemOps>,
    pub(crate) view: Option<Arc<FilesystemMountView>>,
    pub(crate) mount_state: Arc<FilesystemMountState>,
}

/// A registry entry that does not extend a filesystem's lifetime.
#[derive(Clone)]
pub struct WeakFilesystem {
    view: Option<alloc::sync::Weak<FilesystemMountView>>,
    ops: alloc::sync::Weak<dyn FilesystemOps>,
    mount_state: alloc::sync::Weak<FilesystemMountState>,
}

impl WeakFilesystem {
    /// Reports whether both filesystem owners are still present.
    pub fn is_alive(&self) -> bool {
        self.ops.strong_count() != 0
            && self.mount_state.strong_count() != 0
            && self
                .view
                .as_ref()
                .is_none_or(|view| view.strong_count() != 0)
    }

    /// Retains the instance only while a mount, file, or explicit owner is live.
    pub fn upgrade(&self) -> Option<Filesystem> {
        Some(Filesystem {
            view: match &self.view {
                Some(view) => Some(view.upgrade()?),
                None => None,
            },
            ops: self.ops.upgrade()?,
            mount_state: self.mount_state.upgrade()?,
        })
    }
}

#[inherit_methods(from = "self.ops")]
impl Filesystem {
    /// Creates a non-owning entry for shutdown and diagnostics registries.
    pub fn downgrade(&self) -> WeakFilesystem {
        WeakFilesystem {
            view: self.view.as_ref().map(Arc::downgrade),
            ops: Arc::downgrade(&self.ops),
            mount_state: Arc::downgrade(&self.mount_state),
        }
    }
    pub fn name(&self) -> &str;

    /// Root of this mount view. Other views can share the same superblock.
    pub fn root_dir(&self) -> DirEntry {
        self.view
            .as_ref()
            .map_or_else(|| self.ops.root_dir(), |view| view.root.clone())
    }

    pub fn stat(&self) -> VfsResult<StatFs>;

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
        let id = FilesystemId::allocate(domain);
        let mount_state = Arc::new(FilesystemMountState::new(
            domain,
            id,
            ops.is_readonly(),
            lease,
        ));
        Self {
            ops,
            mount_state,
            view: None,
        }
    }

    /// Constructs a backend with its reserved identity before publishing a mount.
    pub fn try_new_with(
        domain: &Arc<crate::VfsDomain>,
        build: impl FnOnce(FilesystemId) -> VfsResult<Arc<dyn FilesystemOps>>,
    ) -> VfsResult<Self> {
        let id = FilesystemId::allocate(domain);
        let ops = build(id)?;
        let mount_state = Arc::new(FilesystemMountState::new(
            domain,
            id,
            ops.is_readonly(),
            None,
        ));
        Ok(Self {
            ops,
            mount_state,
            view: None,
        })
    }

    /// Select a directory within this superblock as the root of new mounts.
    /// The shared device identity, writer admission and read-only state are retained.
    /// The lease lives through bind mounts and namespace copies of this view.
    pub fn with_mount_root(
        mut self,
        root: DirEntry,
        lease: Arc<dyn FilesystemMountLease>,
    ) -> VfsResult<Self> {
        root.as_dir()?;
        if !core::ptr::addr_eq(self.ops.as_ref(), root.filesystem()) {
            return Err(crate::VfsError::CrossesDevices);
        }
        self.view = Some(Arc::new(FilesystemMountView {
            root,
            _lease: lease,
        }));
        Ok(self)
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

    /// Configures VFS write protection before publishing a new mount.
    /// This does not change the capabilities of the backing device.
    pub fn set_readonly(&self, readonly: bool) {
        self.mount_state.set_readonly(readonly);
    }
}
