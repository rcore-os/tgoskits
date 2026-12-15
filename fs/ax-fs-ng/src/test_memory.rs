use alloc::{boxed::Box, sync::Arc};
use core::num::NonZeroU64;

use axfs_ng_vfs::{FileNode, FileRangeOperation, Filesystem, TypeMap, VfsResult};
pub use axfs_ramfs::MemoryFs;
use axfs_ramfs::{FileStorage, MemoryKind, QuotaCharge};

use crate::{file::ResidentPages, filesystem_domain};

/// Give each walk fixture its own epoch. Additional mounts in the same
/// fixture must join the domain of the mount they cover.
pub fn isolated_root() -> axfs_ng_vfs::Location {
    axfs_ng_vfs::Mountpoint::new_root(&tmpfs_in(&axfs_ng_vfs::VfsDomain::new())).root_location()
}

pub fn tmpfs_in(domain: &Arc<axfs_ng_vfs::VfsDomain>) -> Filesystem {
    MemoryFs::create(
        domain,
        MemoryKind::Tmpfs {
            bytes: None,
            inodes: None,
        },
        resident_file,
    )
    .0
}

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
    MemoryFs::create(
        &axfs_ng_vfs::VfsDomain::new(),
        MemoryKind::Ramfs,
        resident_file,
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
