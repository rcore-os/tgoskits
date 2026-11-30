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
        permissions: Option<VolumePermissions>,
    ) -> VfsResult<Filesystem>;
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
