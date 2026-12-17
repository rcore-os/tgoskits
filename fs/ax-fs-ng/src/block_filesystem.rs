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

    fn new(readonly: bool, source: SourceAuthority) -> VfsResult<Self> {
        let access = if readonly {
            VolumeAccess::ReadOnly
        } else {
            VolumeAccess::ReadWrite
        };
        let mount = Self { access, source };
        if access == VolumeAccess::ReadWrite && mount.source_read_only()? {
            return Err(VfsError::PermissionDenied);
        }
        Ok(mount)
    }

    /// Reports the caller's requested access, before the format is opened.
    pub fn is_read_only(&self) -> bool {
        self.access == VolumeAccess::ReadOnly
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

/// Mounts a block filesystem read-only from an already registered backend.
#[cfg(feature = "native-block")]
pub fn mount_block_filesystem_readonly(
    kind: BlockFilesystemType,
    device: Box<dyn BlockDevice>,
    region: BlockRegion,
) -> VfsResult<Filesystem> {
    let backend = lookup(kind).ok_or(VfsError::NoSuchDevice)?;
    backend.mount(
        crate::filesystem_domain(),
        device,
        region,
        true,
        page_cache_host(),
        None,
    )
}

/// Read-only block view over a mapped, byte-addressable range.
#[cfg(feature = "native-block")]
pub struct ReadOnlyBlockDevice {
    name: &'static str,
    base: usize,
    len: usize,
    block_size: usize,
}

#[cfg(feature = "native-block")]
impl ReadOnlyBlockDevice {
    pub fn new(name: &'static str, base: usize, len: usize, block_size: usize) -> Self {
        Self {
            name,
            base,
            len,
            block_size,
        }
    }
}

#[cfg(feature = "native-block")]
impl BlockDevice for ReadOnlyBlockDevice {
    fn name(&self) -> &str {
        self.name
    }

    fn num_blocks(&self) -> u64 {
        (self.len / self.block_size) as u64
    }

    fn block_size(&self) -> usize {
        self.block_size
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn supports_flush(&self) -> bool {
        false
    }

    fn read_block(&mut self, block_id: u64, buf: &mut [u8]) -> BlockResult {
        if buf.is_empty() || !buf.len().is_multiple_of(self.block_size) {
            return Err(crate::BlockError::InvalidRequest);
        }
        let offset = usize::try_from(block_id)
            .ok()
            .and_then(|block| block.checked_mul(self.block_size))
            .ok_or(crate::BlockError::InvalidRequest)?;
        if offset
            .checked_add(buf.len())
            .is_none_or(|end| end > self.len)
        {
            return Err(crate::BlockError::InvalidRequest);
        }
        // SAFETY: the range is validated to lie inside the mapped window.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (self.base + offset) as *const u8,
                buf.as_mut_ptr(),
                buf.len(),
            )
        };
        Ok(())
    }

    fn write_block(&mut self, _block_id: u64, _buf: &[u8]) -> BlockResult {
        Err(crate::BlockError::Unsupported)
    }

    fn flush(&mut self) -> BlockResult {
        Ok(())
    }

    fn fork_io(&self) -> BlockResult<Box<dyn BlockDevice>> {
        Ok(Box::new(Self {
            name: self.name,
            base: self.base,
            len: self.len,
            block_size: self.block_size,
        }))
    }
}

/// Returns the cache services for a block backend mounted by this runtime.
#[cfg(feature = "native-block")]
pub fn page_cache_host() -> Arc<dyn CacheHost> {
    Arc::new(crate::file::PageCacheHost)
}
