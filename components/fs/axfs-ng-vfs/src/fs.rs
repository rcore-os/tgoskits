use alloc::{sync::Arc, vec::Vec};
use core::{any::Any, sync::atomic::Ordering};

use inherit_methods_macro::inherit_methods;

use crate::{
    CachedWriteAdmission, DirEntry, MountFlags, RawSpinLock, TypeMap, VfsError, VfsResult,
};

/// Stable identity shared by instances created by one filesystem factory.
#[derive(Debug)]
pub struct FilesystemTypeIdentity(());

impl FilesystemTypeIdentity {
    /// Creates the identity once at the factory's ownership boundary.
    pub fn new() -> Arc<Self> {
        Arc::new(Self(()))
    }
}

/// Admission required before making another filesystem root visible.
#[derive(Clone, Debug, Default)]
pub enum MountVisibility {
    /// Allow publication without an existing root of the same filesystem type.
    #[default]
    Unrestricted,
    /// A complete root of this factory must already be visible in the target
    /// namespace. Type identity does not depend on an instance's display name.
    ExistingRoot(Arc<FilesystemTypeIdentity>),
}

/// Immutable restrictions intrinsic to a filesystem instance.
#[derive(Clone, Debug, Default)]
pub struct FilesystemMountPolicy {
    /// Intrinsic `NO_EXEC` and `NO_DEV` checks, separate from reported mount flags.
    /// Read-only instance state is managed by filesystem reconfiguration.
    pub intrinsic_restrictions: MountFlags,
    /// Visibility check applied when publishing a root in a restricted namespace.
    pub visibility: MountVisibility,
}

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
pub trait FilesystemMountLease: Send + Sync + core::fmt::Debug {
    /// Names the owner of directory-cache retirement, independently of backing
    /// resource ownership. Opaque resource leases use VFS retirement by default.
    fn directory_cache_ownership(&self) -> DirectoryCacheOwnership {
        DirectoryCacheOwnership::Vfs
    }
}

/// Owner of the final directory-cache retirement transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirectoryCacheOwnership {
    /// VFS serializes final cache detachment with mount registration.
    Vfs,
    /// The backend lease serializes retirement with reacquisition, completes
    /// writeback before dropping dentries, and retains dirty owners on failure
    /// so a later lease can retry. The mere presence of a lease is insufficient.
    BackendLease,
}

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

    /// Waits for asynchronous name publication on a synchronous task.
    /// Called before opening a namespace transaction. Backends without a
    /// blocking executor return WouldBlock instead of spinning.
    fn wait_namespace(&self, _future: crate::VfsFuture<'_, ()>) -> VfsResult<()> {
        Err(VfsError::WouldBlock)
    }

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
    ///
    /// Device-backed implementations must exclude new operations, drain
    /// admitted ones (including cached mutations), complete internal writeback
    /// and stop their workers before returning success. The default is for
    /// backends with no independent I/O lifetime. On error the owner retains
    /// this instance and its backing resources; retry must not repeat an
    /// irreversible clean publication. This is not an ordinary unmount.
    fn shutdown(&self) -> VfsResult<()> {
        self.flush()
    }

    /// Returns whether `inode` has zero directory links and at most one remaining
    /// backend inode reference (the cache backing handle itself).
    fn is_sole_unlinked_inode(&self, _inode: InodeId) -> bool {
        false
    }
    /// Asynchronous counterpart of [`Self::flush`].
    fn flush_async(&self) -> crate::VfsFuture<'_, ()> {
        alloc::boxed::Box::pin(async move { self.flush() })
    }

    /// Asynchronous counterpart of [`Self::stat`].
    fn stat_async(&self) -> crate::VfsFuture<'_, StatFs> {
        alloc::boxed::Box::pin(async move { self.stat() })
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

    /// Awaits file data publication before the filesystem barrier.
    fn writeback_filesystem_async(
        &self,
        id: FilesystemId,
        mode: CacheWriteback,
    ) -> crate::VfsFuture<'_, ()> {
        alloc::boxed::Box::pin(async move { self.writeback_filesystem(id, mode) })
    }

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
pub(crate) struct FilesystemMountState {
    pub(crate) id: FilesystemId,
    pub(crate) domain: Arc<crate::VfsDomain>,
    pub(crate) anonymous_device: u64,
    pub(crate) write_policy: RawSpinLock<FilesystemWritePolicy>,
    root_inode: Option<u64>,
    policy: FilesystemMountPolicy,
    extensions: RawSpinLock<TypeMap>,
    reconfiguration: ax_sync::Mutex<()>,
    _instance_lease: Option<Arc<dyn FilesystemMountLease>>,
    device: RawSpinLock<Option<u64>>,
    cache: ax_sync::Mutex<MountedCache>,
}

impl core::fmt::Debug for FilesystemMountState {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("FilesystemMountState")
            .field("id", &self.id)
            .field("readonly", &self.write_policy)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
struct MountedCache {
    mounts: usize,
    root: Option<DirEntry>,
}

#[derive(Debug)]
pub(crate) struct MountedCacheLease(Arc<FilesystemMountState>);

impl FilesystemMountState {
    pub(crate) fn lock_reconfiguration(&self) -> ax_sync::MutexGuard<'_, ()> {
        self.reconfiguration.lock()
    }

    pub(crate) fn mount_policy(&self) -> &FilesystemMountPolicy {
        &self.policy
    }

    pub(crate) fn root_inode(&self) -> Option<u64> {
        self.root_inode
    }

    pub(crate) fn extension<T: Any + Send + Sync>(&self, initialize: impl FnOnce() -> T) -> Arc<T> {
        self.extensions.lock().get_or_insert_with(initialize)
    }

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
            write_policy: RawSpinLock::new_initialized(FilesystemWritePolicy {
                readonly,
                namespace_writers: 0,
                reconfiguring: false,
            }),
            root_inode: None,
            policy: FilesystemMountPolicy::default(),
            extensions: RawSpinLock::new_initialized(TypeMap::new()),
            reconfiguration: ax_sync::Mutex::new_initialized(()),
            _instance_lease: lease,
            device: RawSpinLock::new_initialized(None),
            cache: ax_sync::Mutex::default(),
        }
    }

    pub(crate) fn retain_cache(self: &Arc<Self>, root: &DirEntry) -> MountedCacheLease {
        let mut cache = self.cache.lock();
        if cache.mounts == 0 {
            cache.root = Some(root.clone());
        }
        cache.mounts += 1;
        MountedCacheLease(self.clone())
    }

    /// Selects the device identity on first publication, shared by all mounts.
    pub(crate) fn device(&self, suggested: u64) -> u64 {
        *self.device.lock().get_or_insert(suggested)
    }

    fn select_device(&self, device: crate::DeviceId) -> VfsResult<()> {
        let mut selected = self.device.lock();
        if selected.is_some_and(|current| current != device.0) {
            return Err(crate::VfsError::ResourceBusy);
        }
        *selected = Some(device.0);
        Ok(())
    }

    pub(crate) fn is_readonly(&self) -> bool {
        self.write_policy.lock().readonly
    }

    pub(crate) fn set_readonly(&self, readonly: bool) -> VfsResult<()> {
        self.write_policy.lock().set_readonly(readonly)
    }
}

#[derive(Debug)]
pub(crate) struct FilesystemWritePolicy {
    pub(crate) readonly: bool,
    pub(crate) namespace_writers: usize,
    pub(crate) reconfiguring: bool,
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

impl Drop for MountedCacheLease {
    fn drop(&mut self) {
        let (root, retired) = {
            let mut cache = self.0.cache.lock();
            cache.mounts -= 1;
            if cache.mounts != 0 {
                return;
            }
            let root = cache.root.take().expect("mounted cache has a root");
            // Registration waits until the entire old generation is detached.
            // Retain every removed entry until after unlocking: its destructor
            // may flush data or call back into the filesystem.
            let mut retired = Vec::new();
            if let Ok(directory) = root.as_dir() {
                retired.extend(directory.take_cached_entries());
            }
            let mut next = 0;
            while next < retired.len() {
                if let Ok(directory) = retired[next].as_dir() {
                    let children = directory.take_cached_entries();
                    retired.extend(children);
                }
                next += 1;
            }
            (root, retired)
        };
        drop(retired);
        drop(root);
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

    /// Flushes pending backend changes without closing the mount.
    pub fn flush(&self) -> VfsResult<()>;

    /// Flushes and shuts down the filesystem before its backing store is released.
    pub fn shutdown(&self) -> VfsResult<()>;
}

impl Filesystem {
    /// Returns filesystem-wide usage statistics asynchronously.
    pub async fn stat_async(&self) -> VfsResult<StatFs> {
        self.ops.stat_async().await
    }

    /// Flushes pending backend changes without closing the mount.
    pub async fn flush_async(&self) -> VfsResult<()> {
        self.ops.flush_async().await
    }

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
        Self::try_new_with_mount_lease(domain, |id| build(id).map(|ops| (ops, None)))
    }

    /// Constructs a backend with its reserved identity and an optional mount lease
    /// before publishing a mount.
    pub fn try_new_with_mount_lease(
        domain: &Arc<crate::VfsDomain>,
        build: impl FnOnce(
            FilesystemId,
        ) -> VfsResult<(
            Arc<dyn FilesystemOps>,
            Option<Arc<dyn FilesystemMountLease>>,
        )>,
    ) -> VfsResult<Self> {
        let id = FilesystemId::allocate(domain);
        let (ops, lease) = build(id)?;
        if !Arc::ptr_eq(domain, ops.domain()) {
            return Err(VfsError::CrossesDevices);
        }
        let mount_state = Arc::new(FilesystemMountState::new(
            domain,
            id,
            ops.is_readonly(),
            lease,
        ));
        Ok(Self { ops, mount_state })
    }

    /// Selects the device identity before publishing this filesystem's mounts.
    ///
    /// Block adapters supply their source device here. Anonymous filesystems
    /// retain the domain-allocated identity when first mounted. Selecting the
    /// same identity again is allowed; replacing a selected identity returns
    /// `ResourceBusy`, including after any mount has published it.
    pub fn with_device(self, device: crate::DeviceId) -> VfsResult<Self> {
        self.mount_state.select_device(device)?;
        Ok(self)
    }

    /// Sets intrinsic policy before sharing or publishing this instance.
    /// Existing-root visibility requires both intrinsic restrictions. A shared
    /// instance cannot be reclassified and returns `ResourceBusy`.
    pub fn with_mount_policy(mut self, policy: FilesystemMountPolicy) -> VfsResult<Self> {
        let intrinsic = MountFlags::NO_EXEC | MountFlags::NO_DEV;
        if !(policy.intrinsic_restrictions - intrinsic).is_empty()
            || matches!(&policy.visibility, MountVisibility::ExistingRoot(_))
                && !policy.intrinsic_restrictions.contains(intrinsic)
        {
            return Err(VfsError::InvalidInput);
        }
        let state = Arc::get_mut(&mut self.mount_state).ok_or(VfsError::ResourceBusy)?;
        let root_inode = matches!(&policy.visibility, MountVisibility::ExistingRoot(_))
            .then(|| self.ops.root_dir().inode());
        state.root_inode = root_inode;
        state.policy = policy;
        Ok(self)
    }

    /// Returns adapter-owned state shared by all aliases of this instance.
    /// The initializer runs under a spin lock and must not block.
    pub fn extension<T: Any + Send + Sync>(&self, initialize: impl FnOnce() -> T) -> Arc<T> {
        self.mount_state.extension(initialize)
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

    /// Serializes a write-policy change with backend reconfiguration.
    pub fn reconfigure_readonly(&self, readonly: bool) -> VfsResult<()> {
        let _configuration = self.mount_state.lock_reconfiguration();
        self.set_readonly(readonly)
    }

    /// Configures shared VFS write protection without reconfiguring the device.
    ///
    /// A new restriction returns `ResourceBusy` while a namespace write holds
    /// write admission on any mount of this instance.
    pub fn set_readonly(&self, readonly: bool) -> VfsResult<()> {
        self.mount_state.set_readonly(readonly)
    }
}
