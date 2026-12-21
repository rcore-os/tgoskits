use alloc::{sync::Arc, vec};
use core::{any::Any, mem, ops::Deref};

use axfs_ng_vfs::{
    FileNode, FilesystemOps, Metadata, MetadataUpdate, NodeFlags, NodeOps, NodeType,
    RegularFileOps, VfsResult,
};
use fatfs::{Read, Seek, SeekFrom, Write};

use super::{
    FsRef, ff,
    fs::{FatFilesystem, FatFilesystemInner},
    util::{file_metadata, into_vfs_err, restore_file_timestamps, update_file_metadata},
};

pub struct FatFileNode {
    pub(super) fs: Arc<FatFilesystem>,
    pub(super) inner: FsRef<ff::File<'static>>,
    inode: u64,
}

/// Restores a FAT file's DOS timestamps after `fatfs` write/resize operations.
///
/// `fatfs` uses `DefaultTimeProvider` (`NullTimeProvider`), which overwrites the
/// directory entry's `modified` timestamp with `1980-01-01` on every `write()`.
/// Because logical timestamps are managed by the VFS layer, this guard saves the
/// pre-operation timestamps and restores them on both success and error paths
/// before any flush or drop can persist the clobbered value.
struct PreserveTimestamps<'a> {
    file: &'a mut ff::File<'static>,
    accessed: fatfs::Date,
    modified: fatfs::DateTime,
}

impl<'a> PreserveTimestamps<'a> {
    fn new(file: &'a mut ff::File<'static>) -> Self {
        let accessed = file.accessed();
        let modified = file.modified();
        Self {
            file,
            accessed,
            modified,
        }
    }
}

impl Drop for PreserveTimestamps<'_> {
    fn drop(&mut self) {
        let accessed = (self.file.accessed() != self.accessed).then_some(self.accessed);
        let modified = (self.file.modified() != self.modified).then_some(self.modified);
        restore_file_timestamps(self.file, accessed, modified);
    }
}

impl FatFileNode {
    pub(super) fn into_file_node(fs: Arc<FatFilesystem>, file: ff::File, inode: u64) -> FileNode {
        FileNode::new(Arc::new(Self {
            fs,
            // SAFETY: The node owns the pinned filesystem through its Arc.
            // Drop clears the cursor under the filesystem lock before releasing that Arc.
            inner: FsRef::new(unsafe { mem::transmute::<ff::File, ff::File>(file) }),
            inode,
        }))
    }

    fn write_preserving_timestamps(&self, mut buf: &[u8], offset: u64) -> VfsResult<usize> {
        let fs = self.fs.lock();
        let mut file = self.inner.borrow_mut(&fs)?;
        let (written, grew) = {
            let guard = PreserveTimestamps::new(&mut file);
            let grew = offset > guard.file.size().unwrap_or(0) as u64;
            if grew {
                grow_file(&fs, guard.file, offset)?;
            }
            guard
                .file
                .seek(SeekFrom::Start(offset))
                .map_err(into_vfs_err)?;

            let mut written = 0;
            loop {
                let n = guard.file.write(buf).map_err(into_vfs_err)?;
                if n == 0 {
                    break;
                }
                written += n;
                buf = &buf[n..];
            }
            (written, grew)
        };
        if written > 0 || grew {
            file.flush().map_err(into_vfs_err)?;
        }
        Ok(written)
    }
}

fn grow_file(fs: &FatFilesystemInner, file: &mut ff::File<'static>, len: u64) -> VfsResult<()> {
    // rust-fatfs does not support growing files directly. We need to
    // pad with zeros manually.
    let mut pos = file.seek(SeekFrom::End(0)).map_err(into_vfs_err)?;
    let block_size = fs.inner.bytes_per_sector() as usize;
    let block = vec![0; block_size];

    while pos < len {
        let write = (block_size - (pos as usize & (block_size - 1))).min((len - pos) as usize);
        file.write(&block[0..write]).map_err(into_vfs_err)?;
        pos += write as u64;
    }
    Ok(())
}

// SAFETY: All cursor and disk operations, including drop, are serialized
// by the owning filesystem mutex. No cursor escapes that guard.
unsafe impl Send for FatFileNode {}

// SAFETY: Shared access follows the same filesystem lock protocol.
unsafe impl Sync for FatFileNode {}

impl NodeOps for FatFileNode {
    fn inode(&self) -> u64 {
        self.inode
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        let fs = self.fs.lock();
        let file = self.inner.borrow(&fs)?;
        Ok(file_metadata(&fs, &file, NodeType::RegularFile, self.inode))
    }

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        // FatFS has no ownership & permission

        let fs = self.fs.lock();
        let mut file = self.inner.borrow_mut(&fs)?;
        update_file_metadata(&mut file, update);
        file.flush().map_err(into_vfs_err)
    }

    fn filesystem(&self) -> &dyn FilesystemOps {
        self.fs.deref()
    }

    fn len(&self) -> VfsResult<u64> {
        let fs = self.fs.lock();
        let file = self.inner.borrow(&fs)?;
        Ok(file.size().unwrap_or(0) as u64)
    }

    fn sync(&self, _data_only: bool) -> VfsResult<()> {
        let fs = self.fs.lock();
        let mut file = self.inner.borrow_mut(&fs)?;
        file.flush().map_err(into_vfs_err)
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::BLOCKING
    }
}

impl RegularFileOps for FatFileNode {
    fn read_at(&self, mut buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let fs = self.fs.lock();
        let mut file = self.inner.borrow_mut(&fs)?;
        file.seek(SeekFrom::Start(offset)).map_err(into_vfs_err)?;

        let mut read = 0;
        loop {
            let n = file.read(buf).map_err(into_vfs_err)?;
            if n == 0 {
                return Ok(read);
            }
            read += n;
            buf = &mut buf[n..];
        }
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        self.write_preserving_timestamps(buf, offset)
    }

    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        let fs = self.fs.lock();
        let mut file = self.inner.borrow_mut(&fs)?;
        let written = {
            let guard = PreserveTimestamps::new(&mut file);
            guard.file.seek(SeekFrom::End(0)).map_err(into_vfs_err)?;
            guard.file.write(buf).map_err(into_vfs_err)?
        };
        if written > 0 {
            file.flush().map_err(into_vfs_err)?;
        }
        Ok((written, file.size().unwrap_or(0) as u64))
    }

    fn validate_set_len(&self, len: u64) -> VfsResult<()> {
        if len > u32::MAX as u64 {
            return Err(axfs_ng_vfs::VfsError::FileTooLarge);
        }
        Ok(())
    }

    fn set_len(&self, len: u64) -> VfsResult<()> {
        let fs = self.fs.lock();
        let mut file = self.inner.borrow_mut(&fs)?;
        {
            let guard = PreserveTimestamps::new(&mut file);
            if len <= guard.file.size().unwrap_or(0) as u64 {
                guard
                    .file
                    .seek(SeekFrom::Start(len))
                    .map_err(into_vfs_err)?;
                guard.file.truncate().map_err(into_vfs_err)?;
            } else {
                grow_file(&fs, guard.file, len)?;
            }
        }
        file.flush().map_err(into_vfs_err)
    }
}

impl Drop for FatFileNode {
    fn drop(&mut self) {
        let mut filesystem = self.fs.lock();
        // fatfs can flush a file-backed cursor during drop. Keep the owner
        // alive and serialize the flush with all other FAT operations.
        self.inner.replace(&filesystem, None);
        filesystem.release_inode(self.inode);
    }
}

#[cfg(all(test, feature = "host-test"))]
mod tests {
    use alloc::{boxed::Box, sync::Arc, vec};
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    };

    use ax_block::{
        BlockDevice as FsBlockDevice, BlockError as FsBlockError, BlockResult as FsBlockResult,
        block::BlockRegion,
    };
    use ax_fs_ng::file::{CachedFile, FileBackend, OpenOptions};
    use axfs_ng_vfs::{
        CreateAttr, CreateSpec, FileTime, Filesystem, Location, MetadataUpdate, Mountpoint,
        NodePermission, VfsDomain, VfsError,
    };

    use super::super::{disk::SeekableDisk, fs::FatFilesystem, util::dos_to_unix};

    struct TestFatDevice {
        storage: Arc<Mutex<alloc::vec::Vec<u8>>>,
        fail_writes: Arc<AtomicBool>,
    }

    impl FsBlockDevice for TestFatDevice {
        fn name(&self) -> &str {
            "fat-timestamp-test"
        }

        fn num_blocks(&self) -> u64 {
            (self.storage.lock().unwrap().len() / 512) as u64
        }

        fn block_size(&self) -> usize {
            512
        }

        fn is_read_only(&self) -> bool {
            false
        }

        fn supports_flush(&self) -> bool {
            true
        }

        fn supports_fua(&self) -> bool {
            false
        }

        fn read_block(&mut self, block_id: u64, buf: &mut [u8]) -> FsBlockResult<()> {
            let offset = block_id as usize * 512;
            buf.copy_from_slice(&self.storage.lock().unwrap()[offset..offset + buf.len()]);
            Ok(())
        }

        fn write_block(&mut self, block_id: u64, buf: &[u8]) -> FsBlockResult<()> {
            if self.fail_writes.load(Ordering::Acquire) {
                return Err(FsBlockError::Io);
            }
            let offset = block_id as usize * 512;
            self.storage.lock().unwrap()[offset..offset + buf.len()].copy_from_slice(buf);
            Ok(())
        }

        fn write_block_fua(&mut self, _block_id: u64, _buf: &[u8]) -> FsBlockResult<()> {
            Err(FsBlockError::Unsupported)
        }

        fn flush(&mut self) -> FsBlockResult<()> {
            Ok(())
        }
    }

    fn mount_test_fat() -> (Filesystem, Location, Arc<AtomicBool>) {
        let storage = Arc::new(Mutex::new(vec![0u8; 2 * 1024 * 1024]));
        let region = BlockRegion::from_num_blocks(4096);
        let fail_writes = Arc::new(AtomicBool::new(false));
        let mut disk = SeekableDisk::new(
            Box::new(TestFatDevice {
                storage: storage.clone(),
                fail_writes: fail_writes.clone(),
            }),
            region,
        );
        fatfs::format_volume(&mut disk, fatfs::FormatVolumeOptions::new()).unwrap();
        drop(disk);

        let filesystem = FatFilesystem::mount(
            &VfsDomain::new(),
            Box::new(TestFatDevice {
                storage,
                fail_writes: fail_writes.clone(),
            }),
            region,
            ax_fs_ng::block_filesystem::page_cache_host(),
            None,
        )
        .unwrap();
        let root = Mountpoint::new_root(&filesystem).root_location();
        (filesystem, root, fail_writes)
    }

    fn explicit_timestamps() -> (FileTime, FileTime) {
        // 2026-06-15 00:00:00 UTC (date-granular FAT atime) and
        // 2026-06-15 12:34:56 UTC (2-second-granular FAT mtime).
        let atime = dos_to_unix(fatfs::DateTime::new(
            fatfs::Date::new(2026, 6, 15),
            fatfs::Time::new(0, 0, 0, 0),
        ));
        let mtime = dos_to_unix(fatfs::DateTime::new(
            fatfs::Date::new(2026, 6, 15),
            fatfs::Time::new(12, 34, 56, 0),
        ));
        (atime, mtime)
    }

    #[test]
    fn fat_raw_storage_ops_preserve_explicit_timestamps_and_clamp_pre_1980() {
        let (_fs, root, fail_writes) = mount_test_fat();
        let loc = root
            .create(
                "ts.bin",
                CreateSpec::Regular,
                CreateAttr::new(NodePermission::from_bits_truncate(0o644), 0, 0),
            )
            .unwrap();
        // Pre-1980 (including negative Unix epoch) clamps cleanly to DOS minimum (1980-01-01).
        let dos_min = dos_to_unix(fatfs::DateTime::new(
            fatfs::Date::new(1980, 1, 1),
            fatfs::Time::new(0, 0, 0, 0),
        ));
        loc.update_metadata(MetadataUpdate {
            atime: Some(FileTime::from_secs(-86_400)),
            mtime: Some(FileTime::from_secs(-1)),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(loc.metadata().unwrap().atime, dos_min);
        assert_eq!(loc.metadata().unwrap().mtime, dos_min);

        let (target_atime, target_mtime) = explicit_timestamps();
        loc.update_metadata(MetadataUpdate {
            atime: Some(target_atime),
            mtime: Some(target_mtime),
            ..Default::default()
        })
        .unwrap();

        let file = loc.entry().as_file().unwrap();
        assert_eq!(file.write_at(b"hello", 0).unwrap(), 5);
        assert_eq!(loc.metadata().unwrap().mtime, target_mtime);
        assert_eq!(loc.metadata().unwrap().atime, target_atime);

        // Extending past EOF via grow_file must preserve timestamps.
        assert_eq!(file.write_at(b"world", 1024).unwrap(), 5);
        assert_eq!(file.len().unwrap(), 1029);
        assert_eq!(loc.metadata().unwrap().mtime, target_mtime);
        assert_eq!(loc.metadata().unwrap().atime, target_atime);

        let mut head = [0u8; 5];
        assert_eq!(file.read_at(&mut head, 0).unwrap(), 5);
        assert_eq!(&head, b"hello");
        let mut tail = [0u8; 5];
        assert_eq!(file.read_at(&mut tail, 1024).unwrap(), 5);
        assert_eq!(&tail, b"world");

        // set_len growth and truncation must also preserve timestamps.
        file.set_len(2048).unwrap();
        assert_eq!(loc.metadata().unwrap().mtime, target_mtime);
        assert_eq!(loc.metadata().unwrap().atime, target_atime);
        file.set_len(1029).unwrap();
        assert_eq!(loc.metadata().unwrap().mtime, target_mtime);
        assert_eq!(loc.metadata().unwrap().atime, target_atime);

        // A failing write/grow must restore timestamps instead of leaving 1980-01-01.
        fail_writes.store(true, Ordering::Release);
        assert_eq!(file.write_at(b"fail", 4096), Err(VfsError::Io));
        fail_writes.store(false, Ordering::Release);
        assert_eq!(loc.metadata().unwrap().mtime, target_mtime);
        assert_eq!(loc.metadata().unwrap().atime, target_atime);
    }

    #[test]
    fn fat_cached_writeback_and_resize_preserve_futimens_timestamps() {
        ax_fs_ng::os::memory::test_support::with_test_page_provider(true, |_| {
            let (_fs, root, _fail_writes) = mount_test_fat();
            let loc = root
                .create(
                    "cached.bin",
                    CreateSpec::Regular,
                    CreateAttr::new(NodePermission::from_bits_truncate(0o644), 0, 0),
                )
                .unwrap();
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open_loc(loc.clone())
                .unwrap()
                .into_file()
                .unwrap();
            assert!(
                matches!(file.backend().unwrap(), FileBackend::Cached(_)),
                "FAT files must remain page-cached"
            );

            assert_eq!(file.write_at(&b"cached-payload"[..], 0).unwrap(), 14);
            let (target_atime, target_mtime) = explicit_timestamps();
            loc.update_metadata(MetadataUpdate {
                atime: Some(target_atime),
                mtime: Some(target_mtime),
                ..Default::default()
            })
            .unwrap();

            // Dirty page writeback via sync must not clobber explicit mtime/atime.
            file.sync(false).unwrap();
            assert_eq!(loc.metadata().unwrap().mtime, target_mtime);
            assert_eq!(loc.metadata().unwrap().atime, target_atime);
            let mut backing_buf = [0u8; 14];
            assert_eq!(
                loc.entry()
                    .as_file()
                    .unwrap()
                    .read_at(&mut backing_buf, 0)
                    .unwrap(),
                14
            );
            assert_eq!(&backing_buf, b"cached-payload");

            // CachedFile::set_len growth goes through FatFileNode::set_len -> grow_file
            // and must not clobber explicit timestamps with NullTimeProvider's 1980-01-01.
            let cached = CachedFile::get_or_create(loc.clone()).unwrap();
            cached.set_len(2048).unwrap();
            assert_eq!(loc.len().unwrap(), 2048);
            assert_eq!(loc.metadata().unwrap().mtime, target_mtime);
            assert_eq!(loc.metadata().unwrap().atime, target_atime);
        });
    }
}
