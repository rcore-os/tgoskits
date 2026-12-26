use alloc::sync::Arc;
use core::{any::Any, fmt};

#[cfg(not(target_has_atomic = "64"))]
use ax_atomic::AtomicExt;
use ax_atomic::{AtomicU64, Ordering};
use ax_sync::{Mutex, RawSpinLock};

use crate::{Filesystem, FilesystemRegistry, TypeMap, VfsResult};

/// Domain owner's admission boundary for publishing mounts. Called in task
/// context without topology locks. A new instance is supplied for a fresh
/// mount; copied mounts share the original registration.
pub trait MountAdmission: Send + Sync {
    /// Reserve publication before any filesystem callbacks. On success the
    /// owner may track the instance weakly, including during preparation.
    fn acquire(&self, filesystem: Option<&Filesystem>) -> VfsResult<()>;
    /// Finish or abandon one admitted publication.
    fn release(&self);
}

pub(crate) struct MountPermit<'a>(Option<&'a dyn MountAdmission>);

impl Drop for MountPermit<'_> {
    fn drop(&mut self) {
        if let Some(owner) = self.0 {
            owner.release();
        }
    }
}

/// Owns the identifiers and synchronization of one VFS instance.
///
/// Namespace clones share the domain so mount propagation can update related
/// namespaces under the same lock.
pub struct VfsDomain {
    pub(crate) id: u64,
    filesystem_types: FilesystemRegistry,
    mount_admission: Option<Arc<dyn MountAdmission>>,
    extensions: RawSpinLock<TypeMap>,
    /// Acquired before topology, native filesystem, and short node locks.
    pub(crate) namespace: Mutex<()>,
    pub(crate) namespace_epoch: AtomicU64,
    /// Acquired before node-local locks for topology mutations.
    pub(crate) topology: Mutex<()>,
    topology_version: AtomicU64,
    pub(crate) next_filesystem_id: AtomicU64,
    pub(crate) next_mount_id: AtomicU64,
    pub(crate) next_namespace_id: AtomicU64,
    pub(crate) next_device_number: AtomicU64,
    pub(crate) next_peer_group: AtomicU64,
    pub(crate) next_synthetic_inode: AtomicU64,
}

impl VfsDomain {
    /// Allocates an independent VFS domain.
    pub fn new() -> Arc<Self> {
        Self::with_mount_admission(None)
    }

    /// Allocates a domain with an optional lifecycle owner shared by all its
    /// namespaces. Standalone root construction does not publish a mount.
    pub fn with_mount_admission(mount_admission: Option<Arc<dyn MountAdmission>>) -> Arc<Self> {
        static NEXT_DOMAIN_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_DOMAIN_ID
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("VFS domain identity space exhausted");
        Arc::new(Self {
            id,
            filesystem_types: FilesystemRegistry::default(),
            mount_admission,
            extensions: RawSpinLock::new_initialized(TypeMap::new()),
            namespace: Mutex::new_initialized(()),
            namespace_epoch: AtomicU64::new(0),
            topology: Mutex::new_initialized(()),
            topology_version: AtomicU64::new(1),
            next_filesystem_id: AtomicU64::new(1),
            next_mount_id: AtomicU64::new(1),
            next_namespace_id: AtomicU64::new(1),
            next_device_number: AtomicU64::new(1),
            next_peer_group: AtomicU64::new(1),
            next_synthetic_inode: AtomicU64::new(1_u64 << 63),
        })
    }

    pub(crate) fn admit_mount(
        &self,
        filesystem: Option<&Filesystem>,
    ) -> VfsResult<MountPermit<'_>> {
        let owner = self.mount_admission.as_deref();
        if let Some(owner) = owner {
            owner.acquire(filesystem)?;
        }
        Ok(MountPermit(owner))
    }

    /// Returns the filesystem type registry for this domain.
    pub fn filesystem_types(&self) -> &FilesystemRegistry {
        &self.filesystem_types
    }

    /// Returns caller-owned state scoped to this VFS domain. Initialization
    /// runs under the extension lock, so it must not block.
    pub fn extension<T: Any + Default + Send + Sync>(&self) -> Arc<T> {
        self.extensions
            .lock_irqsave()
            .get_or_insert_with(T::default)
    }

    pub(crate) fn topology_changed(&self) {
        self.topology_version.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn topology_version(&self) -> u64 {
        self.topology_version.load(Ordering::Acquire)
    }
}

impl fmt::Debug for VfsDomain {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VfsDomain")
            .field("topology_version", &self.topology_version())
            .finish_non_exhaustive()
    }
}
