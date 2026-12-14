mod dir;
mod disk;
mod ff;
mod file;
mod fs;
mod probe;
mod util;

use alloc::{boxed::Box, string::String, sync::Arc};
use core::cell::UnsafeCell;

use ax_block::{BlockDevice, BlockResult, VolumePermissions, block::BlockRegion};
use ax_fs_ng::{
    BlockFilesystemType, block_error_to_vfs_error,
    block_filesystem::{self, BlockFilesystemBackend},
};
use axfs_ng_vfs::{CacheHost, Filesystem, VfsDomain, VfsResult};
use fatfs::SeekFrom;

pub use self::fs::FatFilesystem;
use self::{disk::SeekableDisk, fs::FatFilesystemInner};

struct VfatBackend;

impl BlockFilesystemBackend for VfatBackend {
    fn probe(&self, device: &mut dyn BlockDevice, region: BlockRegion) -> BlockResult<bool> {
        probe::matches_format(device, region)
    }

    fn read_uuid(
        &self,
        device: &mut dyn BlockDevice,
        region: BlockRegion,
    ) -> VfsResult<Option<String>> {
        probe::read_uuid(device, region)
    }

    fn mount(
        &self,
        domain: &Arc<VfsDomain>,
        device: Box<dyn BlockDevice>,
        region: BlockRegion,
        readonly: bool,
        cache: Arc<dyn CacheHost>,
        permissions: Option<VolumePermissions>,
    ) -> VfsResult<Filesystem> {
        if readonly && let Some(permissions) = &permissions {
            permissions
                .restrict_read_only()
                .map_err(block_error_to_vfs_error)?;
        }
        FatFilesystem::mount_with_cache(domain, device, region, permissions, cache)
    }
}

/// Registers VFAT before the runtime starts mount and boot volume discovery.
pub fn register_vfat() -> VfsResult<()> {
    block_filesystem::register(BlockFilesystemType::new("vfat"), &VfatBackend)
}

impl fatfs::IoBase for SeekableDisk {
    type Error = ();
}

impl fatfs::Read for SeekableDisk {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        SeekableDisk::read(self, buf).map_err(|_| ())
    }
}

impl fatfs::Write for SeekableDisk {
    fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        SeekableDisk::write(self, buf).map_err(|_| ())
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        SeekableDisk::flush(self).map_err(|_| ())
    }
}

impl fatfs::Seek for SeekableDisk {
    fn seek(&mut self, pos: SeekFrom) -> Result<u64, Self::Error> {
        let size = self.size();
        let new_pos = match pos {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::Current(off) => self.position().checked_add_signed(off),
            SeekFrom::End(off) => size.checked_add_signed(off),
        }
        .ok_or(())?;
        self.set_position(new_pos).map_err(|_| ())?;
        Ok(new_pos)
    }
}

/// A reference to an object within a filesystem.
pub(crate) struct FsRef<T> {
    inner: UnsafeCell<Option<T>>,
}

impl<T> FsRef<T> {
    pub fn new(inner: T) -> Self {
        Self {
            inner: UnsafeCell::new(Some(inner)),
        }
    }

    pub fn borrow<'a>(&self, _fs: &'a FatFilesystemInner) -> &'a T {
        // SAFETY: The filesystem guard serializes access to the cursor.
        // Its owning node retains the filesystem and `take` requires exclusive access.
        unsafe { (*self.inner.get()).as_ref().expect("live FAT cursor") }
    }

    #[allow(clippy::mut_from_ref)]
    pub fn borrow_mut<'a>(&self, _fs: &'a FatFilesystemInner) -> &'a mut T {
        // SAFETY: The filesystem guard serializes access to the cursor.
        // Its owning node retains the filesystem and `take` requires exclusive access.
        unsafe { (*self.inner.get()).as_mut().expect("live FAT cursor") }
    }

    pub fn take(&mut self) -> T {
        self.inner.get_mut().take().expect("live FAT cursor")
    }
}
