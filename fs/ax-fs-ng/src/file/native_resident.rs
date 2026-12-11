//! Producer-bound resident I/O for synchronous native loop images.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU8, Ordering};

use axfs_ng_vfs::{VfsError, VfsResult};
#[cfg(feature = "native-resident")]
use {
    super::ResidentPages,
    alloc::boxed::Box,
    axfs_ng_vfs::{FileNode, FileRangeOperation, TypeMap},
    axfs_ramfs::{FileStorage, NativeMemoryFilePin, QuotaCharge},
    core::any::Any,
};

use super::{CacheIo, FileBackend};

const READ_ONLY: u8 = 1;
const RUNDOWN: u8 = 2;

/// The loop binding's sole permission publisher, not an arbitrary I/O provider.
/// Construction verifies both a native inode and this module's private storage.
pub struct ResidentLoopBinding {
    io: CacheIo,
    state: Arc<AtomicU8>,
}

/// A clone of one proven resident data owner and its live loop permission state.
///
/// No constructor accepts a provider or an independence flag. This is a
/// synchronous non-reentrant data capability, not a detached `fork_io` grant.
/// The FileImage consumer must separately retain its actual DeviceOpen lease.
#[derive(Clone)]
pub struct NativeLoopEndpoint {
    io: CacheIo,
    state: Arc<AtomicU8>,
}

impl ResidentLoopBinding {
    /// Returns None for overlay, arbitrary opened I/O, non-native storage, or
    /// a cached handle that does not use the producer's exact page owner.
    pub(super) fn acquire(backend: &FileBackend, read_only: bool) -> Option<Self> {
        let io = native_io(backend)?;
        Some(Self {
            io,
            state: Arc::new(AtomicU8::new(if read_only { READ_ONLY } else { 0 })),
        })
    }

    /// Publish under the existing loop binding lock, before it is released.
    /// These are permission/lifecycle bits, never an independence assertion.
    pub fn publish_state(&self, read_only: bool, rundown: bool) {
        let mut state = if read_only { READ_ONLY } else { 0 };
        if rundown {
            state |= RUNDOWN;
        }
        self.state.store(state, Ordering::Release);
    }

    pub fn endpoint(&self) -> NativeLoopEndpoint {
        NativeLoopEndpoint {
            io: self.io.clone(),
            state: self.state.clone(),
        }
    }
}

impl Drop for ResidentLoopBinding {
    fn drop(&mut self) {
        // An endpoint without its binding is no longer a usable grant. The
        // real loop owner drops this controller outside its binding lock.
        self.state.fetch_or(RUNDOWN, Ordering::AcqRel);
    }
}

impl core::fmt::Debug for ResidentLoopBinding {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ResidentLoopBinding")
            .field("cache", &self.io.identity())
            .finish_non_exhaustive()
    }
}

impl core::fmt::Debug for NativeLoopEndpoint {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NativeLoopEndpoint")
            .field("cache", &self.io.identity())
            .finish_non_exhaustive()
    }
}

impl NativeLoopEndpoint {
    fn check(&self, write: bool) -> VfsResult<()> {
        let state = self.state.load(Ordering::Acquire);
        if state & RUNDOWN != 0 {
            return Err(VfsError::NoSuchDeviceOrAddress);
        }
        if write && state & READ_ONLY != 0 {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        Ok(())
    }

    pub fn len(&self) -> VfsResult<u64> {
        self.check(false)?;
        Ok(self.io.len())
    }

    pub fn is_empty(&self) -> VfsResult<bool> {
        self.len().map(|len| len == 0)
    }

    pub fn read_at(&self, bytes: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.check(false)?;
        self.io.read_at(bytes, offset)
    }

    pub fn write_at(&self, bytes: &[u8], offset: u64) -> VfsResult<usize> {
        self.check(true)?;
        // The verified native MemoryNode has the default empty writeback
        // policy. Resident writes retain the same quota and mapping semantics.
        self.io.write_at(bytes, offset)
    }

    pub fn sync(&self, data_only: bool) -> VfsResult<()> {
        self.check(false)?;
        self.io.sync(data_only)
    }
}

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
        FileBackend::Direct(_) | FileBackend::Opened { .. } => return None,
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
/// Only this private storage type can issue the loop data capability.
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
    use axfs_ng_vfs::{CreateAttr, CreateSpec, Location, Mountpoint, NodeFlags, NodePermission};
    use axfs_ramfs::{MemoryFs, MemoryKind};

    use super::*;

    fn backing() -> (Location, FileBackend) {
        let (fs, _) = MemoryFs::create_with_ordered_names(
            crate::filesystem_domain(),
            MemoryKind::Tmpfs {
                bytes: Some(8192),
                inodes: None,
            },
            resident_file,
        );
        let root = Mountpoint::new_root(&fs).root_location();
        let file = root
            .create(
                "image",
                CreateSpec::Regular,
                CreateAttr::new(NodePermission::from_bits_truncate(0o600), 0, 0),
            )
            .unwrap();
        let backend = FileBackend::new_cached(file.clone()).unwrap();
        (file, backend)
    }

    #[test]
    fn native_endpoint_shares_cache_quota_and_open_unlinked_lifetime() {
        let (file, backend) = backing();
        backend.set_len(8192).unwrap();
        backend.write_at(&b"initial"[..], 0).unwrap();
        let binding = backend.resident_loop_binding(false).unwrap();
        let endpoint = binding.endpoint();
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

        file.parent().unwrap().unlink("image", false).unwrap();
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
    }

    struct OtherIo;
    impl super::super::OpenedFileIo for OtherIo {
        fn len(&self) -> VfsResult<u64> {
            Err(VfsError::OperationNotSupported)
        }
        fn flags(&self) -> NodeFlags {
            NodeFlags::empty()
        }
        fn read_at(&self, _: &mut [u8], _: u64) -> VfsResult<usize> {
            Err(VfsError::OperationNotSupported)
        }
        fn write_at(&self, _: &[u8], _: u64) -> VfsResult<usize> {
            Err(VfsError::OperationNotSupported)
        }
        fn sync(&self, _: bool) -> VfsResult<()> {
            Err(VfsError::OperationNotSupported)
        }
    }

    #[test]
    fn native_qualification_is_not_a_storage_or_opened_provider_claim() {
        let (file, backend) = backing();
        assert!(backend.resident_loop_binding(false).is_some());
        let opened = FileBackend::Opened {
            location: file.clone(),
            io: Arc::new(OtherIo),
        };
        assert!(opened.resident_loop_binding(false).is_none());
        assert!(
            FileBackend::Direct(file)
                .resident_loop_binding(false)
                .is_none()
        );

        // This fixture also has ResidentPages, but supplies a different
        // pluggable storage implementation. It cannot sign this capability.
        let root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
        let other = root
            .create(
                "other",
                CreateSpec::Regular,
                CreateAttr::new(NodePermission::from_bits_truncate(0o600), 0, 0),
            )
            .unwrap();
        assert!(
            FileBackend::new_cached(other)
                .unwrap()
                .resident_loop_binding(false)
                .is_none()
        );
    }
}
