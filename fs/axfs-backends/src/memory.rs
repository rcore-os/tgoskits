//! RAM filesystems backed by the runtime’s shared resident pages.

use alloc::{boxed::Box, sync::Arc};
use core::num::NonZeroU64;

use ax_fs_ng::{file::ResidentPages, filesystem_domain};
use axfs_ng_vfs::{FileNode, FileRangeOperation, Filesystem, TypeMap, VfsResult};
pub use axfs_ramfs::MemoryFs;
use axfs_ramfs::{FileStorage, MemoryKind, QuotaCharge};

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
        ax_fs_ng::os::wall_time,
    )
    .0
}

/// Creates the internal tmpfs used for anonymous files.
pub fn tmpfs_with_handle() -> (Filesystem, Arc<MemoryFs>) {
    let kind = MemoryKind::Tmpfs {
        bytes: None,
        inodes: None,
    };
    MemoryFs::create(
        filesystem_domain(),
        kind,
        resident_file,
        ax_fs_ng::os::wall_time,
    )
}

/// Creates the writable device namespace, retaining its registration handle.
pub fn devtmpfs_with_handle() -> (Filesystem, Arc<MemoryFs>) {
    MemoryFs::create(
        filesystem_domain(),
        MemoryKind::Devtmpfs,
        resident_file,
        ax_fs_ng::os::wall_time,
    )
}

/// Creates an empty ramfs filesystem.
pub fn ramfs() -> Filesystem {
    MemoryFs::create(
        filesystem_domain(),
        MemoryKind::Ramfs,
        resident_file,
        ax_fs_ng::os::wall_time,
    )
    .0
}

fn resident_file(quota: QuotaCharge, data: &mut TypeMap) -> Box<dyn FileStorage> {
    let pages = ResidentPages::new(move |old, new| quota.resize(old, new));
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
    fn device_retirement_preserves_renames_and_user_replacements() {
        let (filesystem, memory) = devtmpfs_with_handle();
        let root = filesystem.root_dir();
        let directory = root.as_dir().unwrap();
        let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o600), 123, 456);
        let source = directory
            .create(
                "source",
                CreateSpec::CharacterDevice(axfs_ng_vfs::DeviceId::new(1, 3)),
                attr,
            )
            .unwrap();
        let device = memory
            .install_special_node(&root, "device", &source)
            .unwrap();
        let alias = directory.link("alias", &device).unwrap();
        directory.rename("device", directory, "renamed").unwrap();
        let replacement = directory
            .create("device", CreateSpec::Regular, attr)
            .unwrap();
        replacement
            .as_file()
            .unwrap()
            .write_at(b"user payload", 0)
            .unwrap();

        assert_eq!(
            memory.retire_device_node(&root, "device", &device),
            Err(VfsError::NotFound)
        );
        let mut bytes = [0; 12];
        assert_eq!(
            directory
                .lookup("device")
                .unwrap()
                .as_file()
                .unwrap()
                .read_at(&mut bytes, 0),
            Ok(12)
        );
        assert_eq!(&bytes, b"user payload");
        assert_eq!(directory.lookup("renamed").unwrap().inode(), device.inode());
        let before = alias.metadata().unwrap();
        assert_eq!(
            (before.uid, before.gid, before.mode.bits()),
            (123, 456, 0o600)
        );
        memory
            .retire_device_node(&root, "renamed", &device)
            .unwrap();
        assert!(matches!(
            directory.lookup("renamed"),
            Err(VfsError::NotFound)
        ));
        let retired = alias.metadata().unwrap();
        assert_eq!((retired.uid, retired.gid, retired.mode.bits()), (0, 0, 0));
        assert_eq!(retired.nlink, 1);
        directory.unlink("alias", false).unwrap();
        assert_eq!(device.metadata().unwrap().nlink, 0);
        assert!(matches!(
            memory.install_special_node(&root, "device", &source),
            Err(VfsError::AlreadyExists)
        ));
    }

    #[test]
    fn symlink_quota_failure_preserves_the_directory() {
        assert!(failed_symlink_capacity_reservation_does_not_publish_name_for_test());
    }

    fn failed_symlink_capacity_reservation_does_not_publish_name_for_test() -> bool {
        let filesystem = tmpfs_with_limits(Some(3), None);
        let root = filesystem.root_dir();
        let Ok(directory) = root.as_dir() else {
            return false;
        };

        let capacity_failure_is_atomic =
            matches!(
                directory.create(
                    "link",
                    CreateSpec::Symlink { target: "four" },
                    CreateAttr::new(NodePermission::from_bits_truncate(0o777), 1000, 1001)
                ),
                Err(VfsError::StorageFull)
            ) && matches!(directory.lookup("link"), Err(VfsError::NotFound));

        let filesystem = tmpfs_with_limits(Some(64), None);
        let root = filesystem.root_dir();
        let Ok(directory) = root.as_dir() else {
            return false;
        };
        let successful_create_is_readable = directory
            .create(
                "link",
                CreateSpec::Symlink { target: "target" },
                CreateAttr::new(NodePermission::from_bits_truncate(0o777), 1000, 1001),
            )
            .and_then(|entry| entry.read_link())
            .is_ok_and(|target| target == "target");

        capacity_failure_is_atomic && successful_create_is_readable
    }
}
