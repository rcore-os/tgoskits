//! RAM filesystems backed by the runtime’s shared resident pages.

use alloc::{boxed::Box, sync::Arc};
use core::num::NonZeroU64;

use ax_fs_ng::{file::ResidentPages, filesystem_domain};
use axfs_ng_vfs::{
    FileNode, FileRangeOperation, Filesystem, ResidentPageQuota, TypeMap, VfsResult,
};
pub use axfs_ramfs::MemoryFs;
use axfs_ramfs::{FileStorage, MemoryKind};

/// Creates a tmpfs instance with its default limits.
pub fn tmpfs() -> Filesystem {
    tmpfs_with_handle().0
}

/// Creates a tmpfs instance with explicitly configured limits.
pub fn tmpfs_with_limits(bytes: Option<u64>, inodes: Option<NonZeroU64>) -> Filesystem {
    MemoryFs::create(
        filesystem_domain(),
        MemoryKind::Tmpfs { bytes, inodes },
        resident_file,
    )
    .0
}

/// Creates the internal tmpfs used for anonymous files.
pub fn tmpfs_with_handle() -> (Filesystem, Arc<MemoryFs>) {
    let kind = MemoryKind::Tmpfs {
        bytes: None,
        inodes: None,
    };
    MemoryFs::create(filesystem_domain(), kind, resident_file)
}

/// Creates an empty ramfs filesystem.
pub fn ramfs() -> Filesystem {
    MemoryFs::create(filesystem_domain(), MemoryKind::Ramfs, resident_file).0
}

fn resident_file(quota: Arc<dyn ResidentPageQuota>, data: &mut TypeMap) -> Box<dyn FileStorage> {
    let pages = ResidentPages::new(quota);
    data.insert(pages.clone());
    Box::new(ResidentFile(pages))
}

struct ResidentFile(ResidentPages);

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

#[cfg(all(test, feature = "host-test"))]
mod tests {
    use axfs_ng_vfs::{CreateAttr, CreateSpec, NodePermission, VfsError};

    use super::*;

    #[test]
    fn symlink_quota_failure_preserves_the_directory() {
        let filesystem = tmpfs_with_limits(Some(4096), None);
        let root = filesystem.root_dir();
        let directory = root.as_dir().unwrap();
        let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o777), 1000, 1001);
        let target = "x".repeat(128);
        directory
            .create("allocated", CreateSpec::Symlink { target: &target }, attr)
            .unwrap();

        assert!(matches!(
            directory.create("link", CreateSpec::Symlink { target: &target }, attr),
            Err(VfsError::StorageFull)
        ));
        assert!(matches!(directory.lookup("link"), Err(VfsError::NotFound)));
        let link = directory
            .create("link", CreateSpec::Symlink { target: "target" }, attr)
            .unwrap();
        assert_eq!(link.read_link().unwrap(), "target");
    }
}
