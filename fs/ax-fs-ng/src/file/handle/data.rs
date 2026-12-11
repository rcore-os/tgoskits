//! Prepared native file data and its existing cache/open ownership.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU8, Ordering};

use axfs_ng_vfs::{FileNode, NodeType, PinnedLocation, VfsError, VfsResult};

use super::{File, FileBackend, OpenedFileIo};
use crate::file::{CachedFile, FileFlags, WriteAccess, native_resident};

const READ_ONLY: u8 = 1;
const RUNDOWN: u8 = 2;

struct DataPermission {
    state: AtomicU8,
    parent: Option<Arc<DataPermission>>,
}

enum DataMount {
    File(PinnedLocation),
    // A device node's mount protects its name, not the data behind DeviceOpen.
    Device { _mount: PinnedLocation },
}

struct DataUse {
    _write_access: Option<Arc<WriteAccess>>,
    _opened: Option<Arc<dyn OpenedFileIo>>,
    parent: Option<Arc<DataUse>>,
    // Retire actual opened providers and parent owners before the mount use.
    mount: Option<DataMount>,
}

/// Data access to an already prepared, opened native backing object.
///
/// Preparation validates the exact selected object before retaining its
/// existing backend. No second cache or alternate Direct/Opened-to-Cached route
/// is created. Clones share the original cache/inode, mount ownership and writer
/// lease. The last handle may perform blocking owner destruction; drop it
/// outside namespace, topology and device binding locks.
///
/// The handle's operations do not resolve paths or prepare writable backing.
/// This is a native-object contract, not a certificate for an unmigrated lower
/// block stack. Image/loop integration must also retain its real DeviceOpen and
/// enforce the binding-lifetime rules described below.
///
/// # Stacked backing lifetime
///
/// Acyclic creation order can be established without a global owner registry
/// only if every new binding points to an already prepared object, every
/// filesystem retains the actual opened device that created it, and an opened
/// device cannot be rebound while any explicit use lease survives. Then an
/// edge always points to an older immutable binding; a cycle would require an
/// edge to a binding that did not yet exist. Merely opening an *unbound* loop
/// does not meet this precondition: preparation must capture its existing
/// binding, not retain a driver that might acquire a binding in the future.
///
/// Opened providers must return an existing prepared handle and retain their
/// real open lease; an arbitrary provider's default preparation is unsupported.
#[derive(Clone)]
pub struct FileDataHandle {
    backend: FileBackend,
    access: FileFlags,
    uses: Option<Arc<DataUse>>,
    permission: Option<Arc<DataPermission>>,
    // Transitional evidence for the old block API, not an I/O route selector.
    // Only the existing concrete resident/cache proof can set this bit.
    legacy_independent: bool,
    // Preserve the original open's mmap projection boundary. An opened-device
    // snapshot must not gain mmap merely because its deepest owner is Cached.
    allow_cached_mapping: bool,
}

impl FileDataHandle {
    /// Captures a prepared native backing from an already admitted open file.
    ///
    /// This is also the conversion point for layered files: first prepare and
    /// open their real lower/upper backing outside binding/namespace/topology
    /// guards, then pass that file here. Passing a pathname-aware overlay node
    /// is unsupported; this method never runs copy-up or searches for backing.
    ///
    /// The source open's read/write permissions are retained, not expanded.
    /// Unknown native storage and unprepared opened I/O return
    /// `OperationNotSupported`. Failure publishes no data owner.
    pub fn from_prepared_backing(file: &File) -> VfsResult<Self> {
        let backend = file.backend()?;
        let access = file.flags() & (FileFlags::READ | FileFlags::WRITE);
        if access.is_empty() {
            return Err(VfsError::BadFileDescriptor);
        }
        if access.contains(FileFlags::WRITE)
            && !backend.location().node_type().is_device()
            && backend.location().is_readonly()
        {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        let mount = match file.mount_lease() {
            Some(pin) => pin.clone(),
            None => PinnedLocation::new(backend.location().clone())?,
        };
        if let FileBackend::Opened { io, .. } = backend {
            let mount = if mount.node_type().is_device() {
                DataMount::Device { _mount: mount }
            } else {
                DataMount::File(mount)
            };
            let mut prepared = io.clone().prepare_data()?;
            prepared.check_active()?;
            prepared.access &= access;
            prepared.allow_cached_mapping = false;
            if prepared.access.is_empty() {
                return Err(VfsError::BadFileDescriptor);
            }
            prepared.retain_use(Some(mount), file.write_access().cloned(), Some(io.clone()));
            return Ok(prepared);
        }
        if backend.location().node_type() != NodeType::RegularFile {
            return Err(VfsError::OperationNotSupported);
        }
        let legacy_independent = native_resident::native_io(backend).is_some();
        qualify(backend)?;
        Ok(Self {
            backend: backend.clone(),
            access,
            uses: Some(Arc::new(DataUse {
                mount: Some(DataMount::File(mount)),
                _write_access: file.write_access().cloned(),
                _opened: None,
                parent: None,
            })),
            permission: None,
            legacy_independent,
            allow_cached_mapping: matches!(backend, FileBackend::Cached(_)),
        })
    }

    /// Retains another admitted, layered regular-file open around its backing.
    ///
    /// The layer provider must have selected this exact backing. This does not
    /// call the outer file's I/O or project the backing's cache as its mmap.
    /// Data access must match the outer open; each attached file layer retains
    /// its mount and writer lease, and participates in write protection.
    pub fn with_layer_origin(mut self, file: &File) -> VfsResult<Self> {
        let backend = file.backend()?;
        if backend.location().node_type() != NodeType::RegularFile {
            return Err(VfsError::OperationNotSupported);
        }
        let access = file.flags() & (FileFlags::READ | FileFlags::WRITE);
        if self.access.bits() != access.bits() {
            return Err(VfsError::BadFileDescriptor);
        }
        if access.contains(FileFlags::WRITE) && backend.location().is_readonly() {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        let mount = match file.mount_lease() {
            Some(pin) => pin.clone(),
            None => PinnedLocation::new(backend.location().clone())?,
        };
        self.retain_use(
            Some(DataMount::File(mount)),
            file.write_access().cloned(),
            None,
        );
        self.allow_cached_mapping = false;
        Ok(self)
    }

    /// Retains an actual opened-device lease without calling the provider.
    ///
    /// This does not certify a driver or change the data owner. Providers call
    /// it only on the immutable handle captured from their ACTIVE binding.
    pub fn with_open_lease(mut self, lease: Arc<dyn OpenedFileIo>) -> Self {
        self.retain_use(None, None, Some(lease));
        self
    }

    fn retain_use(
        &mut self,
        mount: Option<DataMount>,
        write_access: Option<Arc<WriteAccess>>,
        opened: Option<Arc<dyn OpenedFileIo>>,
    ) {
        self.uses = Some(Arc::new(DataUse {
            mount,
            _write_access: write_access,
            _opened: opened,
            parent: self.uses.take(),
        }));
    }

    /// Checks only captured permission state; never calls I/O or takes a lock.
    pub fn check_active(&self) -> VfsResult<()> {
        self.check_permission(false)
    }

    fn check_permission(&self, write: bool) -> VfsResult<()> {
        let mut permission = self.permission.as_deref();
        while let Some(current) = permission {
            let state = current.state.load(Ordering::Acquire);
            if state & RUNDOWN != 0 {
                return Err(VfsError::NoSuchDeviceOrAddress);
            }
            if write && state & READ_ONLY != 0 {
                return Err(VfsError::ReadOnlyFilesystem);
            }
            permission = current.parent.as_deref();
        }
        Ok(())
    }

    /// Carries the old concrete resident qualification until VFS migration.
    ///
    /// A pinned ext4 inode alone does not certify its lower device stack.
    pub fn legacy_namespace_independent_io(&self) -> bool {
        self.legacy_independent
    }

    /// Projects the existing cache for mmap, without allocating another cache.
    ///
    /// Existing mappings keep their established VM lifetime/protection rules;
    /// this projection is not an alternate block-device read/write endpoint.
    pub fn cached_mapping(&self) -> VfsResult<Option<CachedFile>> {
        self.check_active()?;
        if !self.allow_cached_mapping {
            return Ok(None);
        }
        Ok(match &self.backend {
            FileBackend::Cached(cache) => Some(cache.clone()),
            FileBackend::Direct(_) | FileBackend::Opened { .. } => None,
        })
    }

    /// Returns the length of the fixed object, without pathname lookup.
    pub fn len(&self) -> VfsResult<u64> {
        self.check_active()?;
        self.backend.len()
    }

    /// Returns whether the fixed object is empty.
    pub fn is_empty(&self) -> VfsResult<bool> {
        self.len().map(|len| len == 0)
    }

    /// Reads with the source open's permissions and original I/O mode.
    pub fn read_at(&self, dst: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.require_access(FileFlags::READ)?;
        self.check_active()?;
        self.backend.read_at(dst, offset)
    }

    /// Writes with the source open's permissions and original writeback policy.
    ///
    /// Current mount/superblock write protection is checked on every write.
    pub fn write_at(&self, src: &[u8], offset: u64) -> VfsResult<usize> {
        self.require_access(FileFlags::WRITE)?;
        self.check_permission(true)?;
        let mut uses = self.uses.as_deref();
        while let Some(current) = uses {
            if let Some(DataMount::File(mount)) = &current.mount
                && mount.is_readonly()
            {
                return Err(VfsError::ReadOnlyFilesystem);
            }
            uses = current.parent.as_deref();
        }
        self.backend.write_at(src, offset)
    }

    /// Syncs the original cache/native owner, not a newly resolved object.
    pub fn sync(&self, data_only: bool) -> VfsResult<()> {
        self.check_active()?;
        self.backend.sync(data_only)
    }

    fn require_access(&self, flags: FileFlags) -> VfsResult<()> {
        if self.access.contains(flags) {
            Ok(())
        } else {
            Err(VfsError::BadFileDescriptor)
        }
    }
}

/// Sole permission/lifecycle publisher for one immutable device binding.
///
/// Construct outside binding/namespace/topology locks, then install atomically.
/// Published snapshots hold the same data owner and observe readonly/rundown
/// through atomics, without calling the device driver or its binding lock.
pub struct FileDataBinding {
    data: FileDataHandle,
    permission: Arc<DataPermission>,
}

impl FileDataBinding {
    pub fn new(mut data: FileDataHandle, read_only: bool) -> VfsResult<Self> {
        data.check_active()?;
        let permission = Arc::new(DataPermission {
            state: AtomicU8::new(if read_only { READ_ONLY } else { 0 }),
            parent: data.permission.take(),
        });
        data.permission = Some(permission.clone());
        Ok(Self { data, permission })
    }

    /// Clone under the binding state lock; no allocation or provider callback.
    pub fn data_handle(&self) -> FileDataHandle {
        self.data.clone()
    }

    /// Checks only captured atomic state, including all older backing bindings.
    pub fn check_active(&self) -> VfsResult<()> {
        self.data.check_active()
    }

    /// Publish under the owner's binding lock before releasing it.
    pub fn publish_state(&self, read_only: bool, rundown: bool) {
        let state = if read_only { READ_ONLY } else { 0 } | if rundown { RUNDOWN } else { 0 };
        self.permission.state.store(state, Ordering::Release);
    }
}

impl Drop for FileDataBinding {
    fn drop(&mut self) {
        // Final backing/lease destruction must occur outside the binding lock.
        self.permission.state.fetch_or(RUNDOWN, Ordering::AcqRel);
    }
}

impl core::fmt::Debug for FileDataHandle {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FileDataHandle")
            .field("access", &self.access)
            .finish_non_exhaustive()
    }
}

fn qualify(backend: &FileBackend) -> VfsResult<()> {
    let file = match backend {
        FileBackend::Cached(cached) => {
            if native_resident::native_io(backend).is_some() {
                return Ok(());
            }
            cached.location().entry().as_file()?
        }
        FileBackend::Direct(location) => {
            let file = location.entry().as_file()?;
            #[cfg(feature = "native-resident")]
            if native_resident::native_file_io(file).is_some() {
                return Ok(());
            }
            file
        }
        // In particular, holding DeviceOpen alone is not evidence that its
        // driver already has an immutable binding. Do not call it to find out
        // from data I/O, and do not silently replace it with a cached Location.
        FileBackend::Opened { .. } => return Err(VfsError::OperationNotSupported),
    };
    require_same_owner(file, file.inner().clone().pin_data()?)
}

fn require_same_owner(selected: &FileNode, pinned: FileNode) -> VfsResult<()> {
    if Arc::ptr_eq(selected.inner(), pinned.inner()) {
        Ok(())
    } else {
        // A backend may not silently switch a previously selected cache or
        // Direct owner. Layer preparation must supply the actual backing open.
        Err(VfsError::OperationNotSupported)
    }
}

#[cfg(all(test, feature = "native-resident", not(target_os = "none")))]
mod tests {
    use axfs_ng_vfs::{CreateAttr, CreateSpec, Location, Mountpoint, NodePermission};
    use axfs_ramfs::{MemoryFs, MemoryKind};

    use super::*;
    use crate::file::{ExecutableFile, OpenOptions, resident_file};

    fn create(root: &Location, name: &str) -> Location {
        root.create(
            name,
            CreateSpec::Regular,
            CreateAttr::new(NodePermission::from_bits_truncate(0o600), 0, 0),
        )
        .unwrap()
    }

    #[test]
    fn prepared_resident_data_retains_object_cache_and_open_leases() {
        let (fs, _) = MemoryFs::create_with_ordered_names(
            crate::filesystem_domain(),
            MemoryKind::Tmpfs {
                bytes: Some(8192),
                inodes: None,
            },
            resident_file,
        );
        let anchor = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
        let root = anchor.mount(&fs).unwrap().root_location();
        let location = create(&root, "image");
        let opened = OpenOptions::new()
            .read(true)
            .write(true)
            .open_loc(location.clone())
            .unwrap()
            .into_file()
            .unwrap();
        // The returned File already owns admission; data preparation must
        // inherit that lease rather than being the first mount owner.
        assert_eq!(root.unmount(), Err(VfsError::ResourceBusy));
        // Leave room for a replacement: the unlinked original must continue
        // charging its own pages while the prepared handle retains it.
        opened.set_len(4096).unwrap();
        let handle = FileDataHandle::from_prepared_backing(&opened).unwrap();
        assert_eq!(handle.write_at(b"owner", 0), Ok(5));
        let mut bytes = [0; 5];
        assert_eq!(opened.read_at(&mut bytes[..], 0), Ok(5));
        assert_eq!(&bytes, b"owner");
        assert_eq!(handle.write_at(b"x", 8192), Err(VfsError::StorageFull));

        drop(opened);
        assert!(matches!(
            ExecutableFile::acquire(location.clone()),
            Err(VfsError::TextFileBusy)
        ));
        assert_eq!(root.unmount(), Err(VfsError::ResourceBusy));
        root.mountpoint().set_readonly(true).unwrap();
        assert_eq!(handle.write_at(b"x", 0), Err(VfsError::ReadOnlyFilesystem));
        root.mountpoint().set_readonly(false).unwrap();
        root.rename("image", &root, "renamed").unwrap();
        root.unlink("renamed", false).unwrap();
        let replacement = create(&root, "image");
        replacement
            .entry()
            .as_file()
            .unwrap()
            .write_at(b"fresh", 0)
            .unwrap();
        root.detach_mount().unwrap();
        let alias = handle.clone();
        drop(handle);
        assert_eq!(alias.len(), Ok(4096));
        assert_eq!(alias.read_at(&mut bytes, 0), Ok(5));
        assert_eq!(&bytes, b"owner");
        alias.sync(false).unwrap();
        drop(alias);
        // The data grant, not the source descriptor, owned the writer lease.
        assert!(ExecutableFile::acquire(location).is_ok());
    }

    #[test]
    fn preparation_preserves_access_and_rejects_unqualified_providers() {
        let (fs, _) = MemoryFs::create_with_ordered_names(
            crate::filesystem_domain(),
            MemoryKind::Ramfs,
            resident_file,
        );
        let root = Mountpoint::new_root(&fs).root_location();
        let location = create(&root, "image");
        let file = File::new(FileBackend::Direct(location.clone()), FileFlags::READ);
        let handle = FileDataHandle::from_prepared_backing(&file).unwrap();
        assert_eq!(handle.write_at(b"x", 0), Err(VfsError::BadFileDescriptor));
        assert_eq!(handle.read_at(&mut [0], 0), Ok(0));

        // Even a Location-based opened provider is not silently converted back
        // to a native/cached file, nor invoked to guess its backing ownership.
        let opened = File::new(
            FileBackend::Opened {
                location: location.clone(),
                io: Arc::new(location),
            },
            FileFlags::READ,
        );
        assert!(matches!(
            FileDataHandle::from_prepared_backing(&opened),
            Err(VfsError::OperationNotSupported)
        ));
        // ResidentPages alone does not qualify arbitrary pluggable storage.
        let root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
        let file = File::new(
            FileBackend::new_cached(create(&root, "other")).unwrap(),
            FileFlags::READ,
        );
        assert!(matches!(
            FileDataHandle::from_prepared_backing(&file),
            Err(VfsError::OperationNotSupported)
        ));
    }
}
