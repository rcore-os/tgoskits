use alloc::{sync::Arc, vec::Vec};
use core::{
    any::Any,
    sync::atomic::{AtomicBool, Ordering},
};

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
    pub visibility: MountVisibility,
}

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

    /// Accepts a read-write reconfiguration before VFS publishes its effective state.
    /// After success, callers must query `is_readonly`: immutable formats may
    /// accept the request while retaining write protection. Implementations keep
    /// the same backing owner, and failures preserve the old protection.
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
    fn writeback_filesystem(&self, id: FilesystemId, mode: CacheWriteback) -> VfsResult<()>;

    fn retire_filesystem(&self, id: FilesystemId) -> VfsResult<()>;

    fn forget_inode(&self, id: FilesystemId, inode: InodeId);

    fn prune_unused(&self);
}

/// VFS superblock flags shared by every mount of a filesystem instance.
pub(crate) struct FilesystemMountState {
    pub(crate) id: FilesystemId,
    pub(crate) domain: Arc<crate::VfsDomain>,
    pub(crate) anonymous_device: u64,
    readonly: AtomicBool,
    root_inode: Option<u64>,
    policy: FilesystemMountPolicy,
    extensions: RawSpinLock<TypeMap>,
    reconfiguration: ax_sync::Mutex<()>,
    _instance_lease: Option<Arc<dyn FilesystemMountLease>>,
    device: RawSpinLock<Option<u64>>,
    cache: ax_sync::Mutex<MountedCache>,
    #[cfg(test)]
    retirement_barriers:
        std::sync::Mutex<Option<(Arc<std::sync::Barrier>, Arc<std::sync::Barrier>)>>,
}

impl core::fmt::Debug for FilesystemMountState {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("FilesystemMountState")
            .field("id", &self.id)
            .field("readonly", &self.readonly)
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
            readonly: AtomicBool::new(readonly),
            root_inode: None,
            policy: FilesystemMountPolicy::default(),
            extensions: RawSpinLock::new(TypeMap::new()),
            reconfiguration: ax_sync::Mutex::new(()),
            _instance_lease: lease,
            device: RawSpinLock::new(None),
            cache: ax_sync::Mutex::default(),
            #[cfg(test)]
            retirement_barriers: std::sync::Mutex::default(),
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
        self.readonly.load(Ordering::Acquire)
    }

    pub(crate) fn set_readonly(&self, readonly: bool) {
        self.readonly.store(readonly, Ordering::Release);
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
            #[cfg(test)]
            if let Some((entered, resume)) = self.0.retirement_barriers.lock().unwrap().take() {
                entered.wait();
                resume.wait();
            }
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
    /// Creates a non-owning entry for shutdown and diagnostics registries.
    pub fn downgrade(&self) -> WeakFilesystem {
        WeakFilesystem {
            ops: Arc::downgrade(&self.ops),
            mount_state: Arc::downgrade(&self.mount_state),
        }
    }
    pub fn name(&self) -> &str;

    pub fn root_dir(&self) -> DirEntry;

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
        Self { ops, mount_state }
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

    /// Returns the identity shared by every mount of this filesystem instance.
    pub fn id(&self) -> FilesystemId {
        self.mount_state.id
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

    /// Returns the VFS read-only state shared by all mounts of this instance.
    pub fn is_readonly(&self) -> bool {
        self.mount_state.is_readonly()
    }

    /// Configures VFS write protection before publishing a new mount.
    /// This does not change the capabilities of the backing device.
    pub fn set_readonly(&self, readonly: bool) {
        self.mount_state.set_readonly(readonly);
    }

    /// Serializes an existing instance's write-state change with remounts.
    /// New unpublished instances use `set_readonly` during construction.
    pub fn reconfigure_readonly(&self, readonly: bool) {
        let _configuration = self.mount_state.lock_reconfiguration();
        self.mount_state.set_readonly(readonly);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mount::tests::make_child_dir_entry;

    #[test]
    fn remount_registration_waits_for_full_cache_retirement() {
        let root = make_child_dir_entry(None, "root");
        let parent = make_child_dir_entry(Some(root.clone()), "parent");
        let anchor = make_child_dir_entry(Some(parent.clone()), "anchor");
        root.as_dir()
            .unwrap()
            .insert_cache("parent".into(), parent.clone());
        parent
            .as_dir()
            .unwrap()
            .insert_cache("anchor".into(), anchor.clone());
        let domain = crate::VfsDomain::new();
        let state = Arc::new(FilesystemMountState::new(
            &domain,
            FilesystemId::allocate(&domain),
            false,
            None,
        ));
        let old = state.retain_cache(&root);
        let entered = Arc::new(std::sync::Barrier::new(2));
        let resume = Arc::new(std::sync::Barrier::new(2));
        *state.retirement_barriers.lock().unwrap() = Some((entered.clone(), resume.clone()));
        std::thread::scope(|scope| {
            let retiring = scope.spawn(move || drop(old));
            entered.wait();
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let (register_tx, register_rx) = std::sync::mpsc::channel();
            let (state_ref, root_ref, parent_ref, anchor_ref) = (&state, &root, &parent, &anchor);
            let registering = scope.spawn(move || {
                started_tx.send(()).unwrap();
                register_rx.recv().unwrap();
                let lease = state_ref.retain_cache(root_ref);
                root_ref
                    .as_dir()
                    .unwrap()
                    .insert_cache("parent".into(), parent_ref.clone());
                parent_ref
                    .as_dir()
                    .unwrap()
                    .insert_cache("anchor".into(), anchor_ref.clone());
                lease
            });
            started_rx.recv().unwrap();
            let registration_excluded = state.cache.try_lock().is_none();
            register_tx.send(()).unwrap();
            resume.wait();
            retiring.join().unwrap();
            let lease = registering.join().unwrap();
            assert!(
                registration_excluded,
                "new leases must wait until the old tree is detached"
            );
            let reached = root
                .as_dir()
                .unwrap()
                .lookup("parent")
                .unwrap()
                .as_dir()
                .unwrap()
                .lookup("anchor")
                .unwrap();
            assert!(reached.ptr_eq(&anchor));
            drop(lease);
        });
    }
}
