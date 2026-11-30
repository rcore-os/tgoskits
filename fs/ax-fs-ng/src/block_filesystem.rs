//! Registration boundary for block-backed filesystem adapters.

use alloc::{boxed::Box, collections::BTreeMap, string::String, sync::Arc};

use ax_block::{BlockDevice, BlockResult, VolumePermissions, block::BlockRegion};
use axfs_ng_vfs::{Filesystem, VfsDomain, VfsError, VfsResult};

use crate::{FilesystemKind, os::sync::Mutex};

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
        permissions: Option<VolumePermissions>,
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
    fn into_filesystem(self: Box<Self>, domain: &Arc<VfsDomain>) -> VfsResult<Filesystem>;
}

struct BlockBackends(Mutex<BTreeMap<FilesystemKind, &'static dyn BlockFilesystemBackend>>);

impl Default for BlockBackends {
    fn default() -> Self {
        Self(Mutex::new(BTreeMap::new()))
    }
}

/// Registers the backend selected by the embedding operating system.
pub fn register(
    kind: FilesystemKind,
    backend: &'static dyn BlockFilesystemBackend,
) -> VfsResult<()> {
    use alloc::collections::btree_map::Entry;
    let backends = crate::filesystem_domain().extension::<BlockBackends>();
    let mut index = backends.0.lock();
    let Entry::Vacant(entry) = index.entry(kind) else {
        return Err(VfsError::AlreadyExists);
    };
    entry.insert(backend);
    Ok(())
}

pub(crate) fn lookup(kind: FilesystemKind) -> Option<&'static dyn BlockFilesystemBackend> {
    crate::filesystem_domain()
        .extension::<BlockBackends>()
        .0
        .lock()
        .get(&kind)
        .copied()
}

pub(crate) fn probe(
    device: &mut dyn BlockDevice,
    region: BlockRegion,
) -> BlockResult<Option<FilesystemKind>> {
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
