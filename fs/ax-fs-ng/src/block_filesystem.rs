//! Registration boundary for block-backed filesystem adapters.

use alloc::{boxed::Box, collections::BTreeMap, string::String, sync::Arc};

use ax_block::{BlockDevice, BlockResult, VolumeAccess, VolumePermissions, block::BlockRegion};
use axfs_ng_vfs::{CacheHost, Filesystem, VfsDomain, VfsError, VfsResult};

use crate::os::sync::Mutex;

/// Name under which a block-backed filesystem adapter is registered.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct BlockFilesystemType(&'static str);

impl BlockFilesystemType {
    pub const fn new(name: &'static str) -> Self {
        Self(name)
    }

    pub const fn name(self) -> &'static str {
        self.0
    }

    /// Resolves write admission before an operating system opens the device.
    /// Immutable formats require a read-only mount even without a user flag.
    pub fn mount_read_only(self, requested: bool) -> VfsResult<bool> {
        lookup(self)
            .map(|backend| requested || backend.requires_read_only())
            .ok_or(VfsError::OperationNotSupported)
    }
}

/// Mount admission together with the retained source's original write authority.
/// Format-imposed protection never changes the source grant used by remount.
pub struct BlockFilesystemAccess {
    access: VolumeAccess,
    source: SourceAuthority,
}

enum SourceAuthority {
    File(VolumeAccess),
    Volume(VolumePermissions),
}

impl BlockFilesystemAccess {
    /// Resolves mount admission from a retained file source's original grant.
    pub fn file(
        kind: BlockFilesystemType,
        readonly: bool,
        source: VolumeAccess,
    ) -> VfsResult<Self> {
        Self::new(kind, readonly, SourceAuthority::File(source))
    }

    /// Resolves admission from an existing physical lease's permission owner.
    pub fn volume(
        kind: BlockFilesystemType,
        readonly: bool,
        permissions: VolumePermissions,
    ) -> VfsResult<Self> {
        Self::new(kind, readonly, SourceAuthority::Volume(permissions))
    }

    fn new(kind: BlockFilesystemType, readonly: bool, source: SourceAuthority) -> VfsResult<Self> {
        let access = if kind.mount_read_only(readonly)? {
            VolumeAccess::ReadOnly
        } else {
            VolumeAccess::ReadWrite
        };
        let mount = Self { access, source };
        if access == VolumeAccess::ReadWrite && mount.source_read_only() {
            return Err(VfsError::PermissionDenied);
        }
        Ok(mount)
    }

    /// Reports effective mount admission after applying the format's policy.
    pub fn is_read_only(&self) -> bool {
        self.access == VolumeAccess::ReadOnly
    }

    /// Reports the retained source's grant before filesystem write protection.
    pub fn source_read_only(&self) -> bool {
        let access = match &self.source {
            SourceAuthority::File(access) => *access,
            SourceAuthority::Volume(permissions) => permissions.original_access(),
        };
        access == VolumeAccess::ReadOnly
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
    /// Reports a format requirement independent of a particular mount's flags.
    fn requires_read_only(&self) -> bool {
        false
    }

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
}

/// Prepares a writable filesystem on its final volume after partition growth.
pub trait BlockFilesystemGrower: Send + Sync {
    fn prepare(
        &self,
        device: Box<dyn BlockDevice>,
        region: BlockRegion,
    ) -> VfsResult<Box<dyn PreparedBlockFilesystem>>;
}

/// Owns the recovered filesystem before the runtime publishes its block lease.
pub trait PreparedBlockFilesystem {
    fn into_filesystem(
        self: Box<Self>,
        domain: &Arc<VfsDomain>,
        cache: Arc<dyn CacheHost>,
    ) -> VfsResult<Filesystem>;
}

struct BlockBackends(Mutex<BTreeMap<BlockFilesystemType, &'static dyn BlockFilesystemBackend>>);

impl Default for BlockBackends {
    fn default() -> Self {
        Self(Mutex::new(BTreeMap::new()))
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
