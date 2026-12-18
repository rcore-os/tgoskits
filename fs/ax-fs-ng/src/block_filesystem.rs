//! Registration boundary for block-backed filesystem adapters.

use alloc::{boxed::Box, collections::BTreeMap, string::String, sync::Arc};

use ax_block::{BlockDevice, BlockResult, VolumePermissions, block::BlockRegion};
use axfs_ng_vfs::{CacheHost, Filesystem, VfsDomain, VfsError, VfsResult};

use crate::os::sync::Mutex;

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
        readonly: bool,
        cache: Arc<dyn CacheHost>,
        permissions: Option<VolumePermissions>,
    ) -> VfsResult<Filesystem>;

    /// Returns the backend's boot-volume growth capability.
    fn grower(&self) -> Option<&dyn BlockFilesystemGrower> {
        None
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
