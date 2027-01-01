//! Concrete resident storage and exact native data-owner qualification.

#[cfg(feature = "native-resident")]
use axfs_ng_vfs::VfsResult;
#[cfg(feature = "native-resident")]
use {
    super::ResidentPages,
    alloc::boxed::Box,
    axfs_ng_vfs::{FileNode, FileRangeOperation, TypeMap},
    axfs_ramfs::{FileStorage, NativeMemoryFilePin, QuotaCharge},
    core::any::Any,
};

use super::{CacheIo, FileBackend};

#[cfg(not(feature = "native-resident"))]
pub(super) fn native_io(_backend: &FileBackend) -> Option<CacheIo> {
    None
}

#[cfg(feature = "native-resident")]
pub(super) fn native_io(backend: &FileBackend) -> Option<CacheIo> {
    let cached = match backend {
        FileBackend::Cached(cached) => cached,
        // Native regular opens are ALWAYS_CACHE. Do not silently change the
        // chunk/partial-completion behavior of an explicitly direct handle.
        FileBackend::DirectRegular(_)
        | FileBackend::Direct(_)
        | FileBackend::OpenedRegular { .. }
        | FileBackend::Opened { .. } => {
            return None;
        }
    };
    let file = cached.location().entry().as_file().ok()?;
    let io = native_file_io(file)?;
    if !cached.ptr_eq(&io) {
        return None;
    }
    Some(io)
}

/// Verifies the concrete storage owner, not merely an in-memory/cache flag.
#[cfg(feature = "native-resident")]
pub(super) fn native_file_io(file: &FileNode) -> Option<CacheIo> {
    let pin = NativeMemoryFilePin::acquire(file)?;
    let storage: &dyn Any = pin.storage().ok()?;
    let resident = storage.downcast_ref::<ResidentFile>()?;
    Some(resident.0.bind(pin.file()))
}

#[cfg(feature = "native-resident")]
/// Creates the concrete native resident storage used by tmpfs and ramfs.
/// Preparation verifies this private storage type before granting data access.
pub fn resident_file(quota: QuotaCharge, data: &mut TypeMap) -> Box<dyn FileStorage> {
    let pages = ResidentPages::new(move |old, new| quota.resize(old, new));
    data.insert(pages.clone());
    Box::new(ResidentFile(pages))
}

#[cfg(feature = "native-resident")]
struct ResidentFile(ResidentPages);

#[cfg(feature = "native-resident")]
impl FileStorage for ResidentFile {
    fn len(&self) -> u64 {
        self.0.len()
    }

    fn allocated_bytes(&self) -> u64 {
        self.0.allocated_bytes()
    }

    fn read(&self, file: FileNode, dst: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.0.bind(file).read_at(dst, offset)
    }

    fn write(&self, file: FileNode, src: &[u8], offset: u64) -> VfsResult<usize> {
        self.0.bind(file).write_at(src, offset)
    }

    fn append(&self, file: FileNode, src: &[u8]) -> VfsResult<(usize, u64)> {
        self.0.bind(file).append(src)
    }

    fn resize(&self, file: FileNode, len: u64) -> VfsResult<()> {
        self.0.bind(file).set_len(len)
    }

    fn operate_range(
        &self,
        file: FileNode,
        offset: u64,
        len: u64,
        operation: FileRangeOperation,
    ) -> VfsResult<()> {
        self.0.bind(file).operate_range(offset, len, operation)
    }
}

#[cfg(all(test, feature = "native-resident", not(target_os = "none")))]
mod tests {
    use axfs_ng_vfs::{CreateAttr, CreateSpec, NodePermission, VfsError};
    use axfs_ramfs::MemoryKind;

    use super::*;
    use crate::file::{File, FileDataBinding, FileDataHandle, FileFlags};

    #[test]
    fn prepared_data_shares_resident_quota_and_revokes_binding_snapshots() {
        crate::test_memory::with_resident_root(
            MemoryKind::Tmpfs {
                bytes: Some(8192),
                inodes: None,
            },
            |root| {
                let file = root
                    .create(
                        "image",
                        CreateSpec::Regular,
                        CreateAttr::new(NodePermission::from_bits_truncate(0o600), 0, 0),
                    )
                    .unwrap();
                let backend = FileBackend::new_cached(file.clone()).unwrap();
                backend.set_len(8192).unwrap();
                backend.write_at(&b"initial"[..], 0).unwrap();
                let opened = File::new(backend.clone(), FileFlags::READ | FileFlags::WRITE);
                let data = FileDataHandle::from_prepared_backing(&opened).unwrap();
                let binding = FileDataBinding::new(data, false).unwrap();
                drop(opened);
                let endpoint = binding.data_handle();
                let alias = endpoint.clone();
                let mut bytes = [0; 7];
                assert_eq!(alias.read_at(&mut bytes, 0).unwrap(), 7);
                assert_eq!(&bytes, b"initial");
                endpoint.write_at(b"changed", 0).unwrap();
                backend.read_at(&mut bytes[..], 0).unwrap();
                assert_eq!(&bytes, b"changed");

                backend.set_len(3).unwrap();
                assert_eq!(endpoint.read_at(&mut bytes, 0).unwrap(), 3);
                assert_eq!(endpoint.len().unwrap(), 3);
                endpoint.write_at(b"x", 4096).unwrap();
                assert_eq!(endpoint.len().unwrap(), 4097);
                let mut hole = [0xff; 8];
                endpoint.read_at(&mut hole, 1024).unwrap();
                assert_eq!(hole, [0; 8]);
                assert_eq!(endpoint.write_at(b"x", 8192), Err(VfsError::StorageFull));
                assert_eq!(endpoint.len().unwrap(), 4097);

                root.unlink("image", false).unwrap();
                drop(backend);
                drop(file);
                assert_eq!(endpoint.read_at(&mut bytes, 0).unwrap(), 7);
                assert_eq!(&bytes[..3], b"cha");
                assert_eq!(&bytes[3..], &[0; 4]);
                endpoint.sync(false).unwrap();

                binding.publish_state(true, false);
                assert_eq!(alias.write_at(b"x", 0), Err(VfsError::ReadOnlyFilesystem));
                assert!(alias.read_at(&mut bytes, 0).is_ok());
                binding.publish_state(false, false);
                alias.write_at(b"y", 0).unwrap();
                drop(binding);
                assert_eq!(endpoint.sync(false), Err(VfsError::NoSuchDeviceOrAddress));
            },
        );
    }
}
