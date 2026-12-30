//! Registration boundary for block-backed filesystem adapters.

use alloc::{boxed::Box, collections::BTreeMap, string::String, sync::Arc};

pub use ax_block::VolumeAccess;
use ax_block::{BlockDevice, BlockResult, VolumePermissions, block::BlockRegion};
use axfs_ng_vfs::{CacheHost, Filesystem, VfsDomain, VfsError, VfsResult};

use crate::os::sync::Mutex;

/// Access query owned by a retained filesystem image source.
/// Implementations combine the original grant with current device restrictions,
/// without performing I/O or invoking a filesystem callback under their lock.
pub trait BlockSourceAccess: Send + Sync {
    /// Returns current access, or the source's state error if no longer bound.
    fn access(&self) -> VfsResult<VolumeAccess>;
}

impl BlockSourceAccess for VolumeAccess {
    fn access(&self) -> VfsResult<VolumeAccess> {
        Ok(*self)
    }
}

/// Name under which a block-backed filesystem adapter is registered.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct BlockFilesystemType(&'static str);

impl BlockFilesystemType {
    /// Creates a filesystem-type key from its static adapter name.
    ///
    /// The name must be non-empty for registration to succeed.
    pub const fn new(name: &'static str) -> Self {
        Self(name)
    }

    /// Returns the adapter name used as the registry key.
    pub const fn name(self) -> &'static str {
        self.0
    }
}

/// Mount admission together with the retained source's original write authority.
/// Format-imposed protection never widens the request or changes source authority.
pub struct BlockFilesystemAccess {
    access: VolumeAccess,
    source: SourceAuthority,
    read_only_policy: ReadOnlyPolicy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReadOnlyPolicy {
    Standard,
    StrictClean,
}

enum SourceAuthority {
    File(Arc<dyn BlockSourceAccess>),
    Volume(VolumePermissions),
}

impl BlockFilesystemAccess {
    /// Resolves admission using the retained file source's current access query.
    pub fn file(readonly: bool, source: Arc<dyn BlockSourceAccess>) -> VfsResult<Self> {
        Self::new(readonly, SourceAuthority::File(source))
    }

    /// Resolves admission from an existing physical lease's permission owner.
    pub fn volume(readonly: bool, permissions: VolumePermissions) -> VfsResult<Self> {
        Self::new(readonly, SourceAuthority::Volume(permissions))
    }

    /// Resolves admission for a strict clean-only read-only physical volume.
    ///
    /// Rejects any permission owner whose original grant permits writes.
    pub fn volume_strict_read_only(permissions: VolumePermissions) -> VfsResult<Self> {
        if permissions.original_access() != VolumeAccess::ReadOnly {
            return Err(VfsError::InvalidInput);
        }
        Ok(Self {
            access: VolumeAccess::ReadOnly,
            source: SourceAuthority::Volume(permissions),
            read_only_policy: ReadOnlyPolicy::StrictClean,
        })
    }

    fn new(readonly: bool, source: SourceAuthority) -> VfsResult<Self> {
        let access = if readonly {
            VolumeAccess::ReadOnly
        } else {
            VolumeAccess::ReadWrite
        };
        let mount = Self {
            access,
            source,
            read_only_policy: ReadOnlyPolicy::Standard,
        };
        if access == VolumeAccess::ReadWrite && mount.source_read_only()? {
            return Err(VfsError::PermissionDenied);
        }
        Ok(mount)
    }

    /// Reports the caller's requested access, before the format is opened.
    pub fn is_read_only(&self) -> bool {
        self.access == VolumeAccess::ReadOnly
    }

    /// Reports whether the caller requested a strict clean-only read-only mount
    /// that must reject dirty volumes and never attempt recovery or writes.
    pub fn is_strict_read_only(&self) -> bool {
        self.read_only_policy == ReadOnlyPolicy::StrictClean
    }

    /// Queries source authority independently of filesystem write protection.
    pub fn source_read_only(&self) -> VfsResult<bool> {
        let access = match &self.source {
            SourceAuthority::File(source) => source.access()?,
            SourceAuthority::Volume(permissions) => permissions.original_access(),
        };
        Ok(access == VolumeAccess::ReadOnly)
    }

    /// Narrows a physical owner without discarding its original authority.
    pub fn restrict_read_only(&self) -> VfsResult<()> {
        if let SourceAuthority::Volume(permissions) = &self.source {
            permissions
                .restrict_read_only()
                .map_err(crate::block_error_to_vfs_error)?;
        }
        Ok(())
    }

    /// Transfers physical permission control to a mutable filesystem backend.
    pub fn into_permissions(self) -> Option<VolumePermissions> {
        match self.source {
            SourceAuthority::File(_) => None,
            SourceAuthority::Volume(permissions) => Some(permissions),
        }
    }
}

/// Mounts and identifies a filesystem on an already scoped block device.
pub trait BlockFilesystemBackend: Send + Sync {
    /// Checks the on-disk format without acquiring a mount.
    fn probe(&self, device: &mut dyn BlockDevice, region: BlockRegion) -> BlockResult<bool>;

    /// Reads the format's persistent volume identity.
    fn read_uuid(
        &self,
        device: &mut dyn BlockDevice,
        region: BlockRegion,
    ) -> VfsResult<Option<String>>;

    /// Mounts the selected volume while retaining its original write authority.
    fn mount(
        &self,
        domain: &Arc<VfsDomain>,
        device: Box<dyn BlockDevice>,
        region: BlockRegion,
        access: BlockFilesystemAccess,
        cache: Arc<dyn CacheHost>,
    ) -> VfsResult<Filesystem>;

    /// Returns the backend's boot-volume growth capability.
    fn grower(&self) -> Option<&dyn BlockFilesystemGrower> {
        None
    }
    /// Asynchronous counterpart of [`Self::mount`].
    fn mount_async<'a>(
        &'a self,
        domain: &'a Arc<VfsDomain>,
        device: Box<dyn BlockDevice>,
        region: BlockRegion,
        access: BlockFilesystemAccess,
        cache: Arc<dyn CacheHost>,
    ) -> axfs_ng_vfs::VfsFuture<'a, Filesystem> {
        alloc::boxed::Box::pin(async move { self.mount(domain, device, region, access, cache) })
    }
}

/// Prepares a writable filesystem on its final volume after partition growth.
pub trait BlockFilesystemGrower: Send + Sync {
    /// Recovers a filesystem on the resized `region` and returns it unpublished.
    ///
    /// The returned value owns the recovered filesystem until
    /// [`PreparedBlockFilesystem::into_filesystem`] publishes it.
    fn prepare(
        &self,
        device: Box<dyn BlockDevice>,
        region: BlockRegion,
    ) -> VfsResult<Box<dyn PreparedBlockFilesystem>>;
}

/// Owns the recovered filesystem before the runtime publishes its block lease.
pub trait PreparedBlockFilesystem {
    /// Publishes the prepared filesystem into `domain` using `cache`.
    ///
    /// This consumes the prepared owner; on error, the filesystem is not
    /// published and the error is returned to the caller.
    fn into_filesystem(
        self: Box<Self>,
        domain: &Arc<VfsDomain>,
        cache: Arc<dyn CacheHost>,
    ) -> VfsResult<Filesystem>;
}

struct BlockBackends(Mutex<BTreeMap<BlockFilesystemType, &'static dyn BlockFilesystemBackend>>);

impl Default for BlockBackends {
    fn default() -> Self {
        Self(Mutex::new_initialized(BTreeMap::new()))
    }
}

/// Registers the backend selected by the embedding operating system.
pub fn register(
    kind: BlockFilesystemType,
    backend: &'static dyn BlockFilesystemBackend,
) -> VfsResult<()> {
    use alloc::collections::btree_map::Entry;
    if kind.name().is_empty() {
        return Err(VfsError::InvalidInput);
    }
    let backends = crate::filesystem_domain().extension::<BlockBackends>();
    let mut index = backends.0.lock();
    let Entry::Vacant(entry) = index.entry(kind) else {
        return Err(VfsError::AlreadyExists);
    };
    entry.insert(backend);
    Ok(())
}

#[cfg(feature = "native-block")]
pub(crate) fn lookup(kind: BlockFilesystemType) -> Option<&'static dyn BlockFilesystemBackend> {
    crate::filesystem_domain()
        .extension::<BlockBackends>()
        .0
        .lock()
        .get(&kind)
        .copied()
}

pub(crate) fn probe_block(
    device: &mut dyn BlockDevice,
    region: BlockRegion,
) -> BlockResult<Option<BlockFilesystemType>> {
    use alloc::vec::Vec;

    let backends = crate::filesystem_domain().extension::<BlockBackends>();
    let registered: Vec<_> = backends
        .0
        .lock()
        .iter()
        .map(|(kind, backend)| (*kind, *backend))
        .collect();
    for (kind, backend) in registered {
        if backend.probe(device, region)? {
            return Ok(Some(kind));
        }
    }
    Ok(None)
}

/// Returns the cache services for a block backend mounted by this runtime.
#[cfg(feature = "native-block")]
pub fn page_cache_host() -> Arc<dyn CacheHost> {
    Arc::new(crate::file::PageCacheHost)
}
