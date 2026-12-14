use alloc::{boxed::Box, sync::Arc, vec};
use core::mem;

use ax_block::{
    BlockDevice as FsBlockDevice, BlockError as FsBlockError, BlockResult as FsBlockResult,
    block::{BlockRegion, RegionBlockDevice},
};
use ax_sync::Mutex;

fn take<'a>(buf: &mut &'a [u8], cnt: usize) -> &'a [u8] {
    let (first, rem) = buf.split_at(cnt);
    *buf = rem;
    first
}

fn take_mut<'a>(buf: &mut &'a mut [u8], cnt: usize) -> &'a mut [u8] {
    // use mem::take to circumvent lifetime issues
    let (first, rem) = mem::take(buf).split_at_mut(cnt);
    *buf = rem;
    first
}

/// A disk device with a cursor.
pub struct SeekableDisk {
    state: Arc<Mutex<SeekableDiskState>>,
}

#[derive(Clone)]
pub struct SeekableDiskFlusher {
    state: Arc<Mutex<SeekableDiskState>>,
}

struct SeekableDiskState {
    dev: RegionBlockDevice<Box<dyn FsBlockDevice>>,

    block_id: u64,
    offset: usize,
    block_size_log2: u8,

    read_buffer: Box<[u8]>,
    write_buffer: Box<[u8]>,
    /// Whether we have unsaved changes in the write buffer.
    ///
    /// It's guaranteed that when `offset == 0`, write_buffer_dirty is false.
    write_buffer_dirty: bool,
    // fatfs can flush borrowed cursors and the filesystem from Drop even
    // after successful shutdown. Never let those destructors reach a device.
    closed: bool,
}

impl SeekableDisk {
    pub fn new(dev: Box<dyn FsBlockDevice>, region: BlockRegion) -> Self {
        assert!(dev.block_size().is_power_of_two());
        let block_size = dev.block_size();
        let block_size_log2 = block_size.trailing_zeros() as u8;
        let read_buffer = vec![0u8; block_size].into_boxed_slice();
        let write_buffer = vec![0u8; block_size].into_boxed_slice();
        Self {
            state: Arc::new(Mutex::new(SeekableDiskState {
                dev: RegionBlockDevice::new(dev, region),
                block_id: 0,
                offset: 0,
                block_size_log2,
                read_buffer,
                write_buffer,
                write_buffer_dirty: false,
                closed: false,
            })),
        }
    }

    pub fn flusher(&self) -> SeekableDiskFlusher {
        SeekableDiskFlusher {
            state: self.state.clone(),
        }
    }

    /// Get the size of the disk.
    pub fn size(&self) -> u64 {
        self.state.lock().size()
    }

    /// Get the position of the cursor.
    pub fn position(&self) -> u64 {
        self.state.lock().position()
    }

    /// Set the position of the cursor.
    pub fn set_position(&mut self, pos: u64) -> FsBlockResult<()> {
        self.state.lock().set_position(pos)
    }

    /// Write all pending changes to the disk and issue a device flush.
    pub fn flush(&mut self) -> FsBlockResult<()> {
        self.state.lock().sync()
    }

    /// Read from the disk, returns the number of bytes read.
    pub fn read(&mut self, buf: &mut [u8]) -> FsBlockResult<usize> {
        self.state.lock().read(buf)
    }

    /// Write to the disk, returns the number of bytes written.
    pub fn write(&mut self, buf: &[u8]) -> FsBlockResult<usize> {
        self.state.lock().write(buf)
    }
}

impl Drop for SeekableDisk {
    fn drop(&mut self) {
        if let Err(error) = self.state.lock().sync() {
            log::error!("failed to flush FAT disk while dropping cursor: {error:?}");
        }
    }
}

impl SeekableDiskFlusher {
    pub(super) fn is_closed(&self) -> bool {
        self.state.lock().closed
    }

    pub(super) fn close(&self) -> FsBlockResult<()> {
        let mut state = self.state.lock();
        state.sync()?;
        state.closed = true;
        Ok(())
    }

    /// Queries the retained backing authority without relying on VFS flags.
    pub(super) fn is_read_only(&self) -> bool {
        self.state.lock().dev.is_read_only()
    }

    pub fn flush(&self) -> FsBlockResult<()> {
        self.state.lock().sync()
    }
}

impl SeekableDiskState {
    fn size(&self) -> u64 {
        self.dev.num_blocks() << self.block_size_log2
    }

    fn block_size(&self) -> usize {
        1 << self.block_size_log2
    }

    fn position(&self) -> u64 {
        (self.block_id << self.block_size_log2) + self.offset as u64
    }

    fn set_position(&mut self, pos: u64) -> FsBlockResult<()> {
        if self.closed {
            return Err(FsBlockError::InvalidState);
        }
        let block_id = pos >> self.block_size_log2;
        let offset = pos as usize & (self.block_size() - 1);
        if self.write_buffer_dirty && block_id != self.block_id {
            self.flush_buffer()?;
        }
        self.block_id = block_id;
        self.offset = offset;
        Ok(())
    }

    fn flush_buffer(&mut self) -> FsBlockResult<()> {
        if self.write_buffer_dirty {
            self.dev.write_block(self.block_id, &self.write_buffer)?;
            self.write_buffer_dirty = false;
        }
        Ok(())
    }

    fn sync(&mut self) -> FsBlockResult<()> {
        if self.closed {
            return Ok(());
        }
        self.flush_buffer()?;
        self.dev.flush()
    }

    fn read_partial(&mut self, buf: &mut &mut [u8]) -> FsBlockResult<usize> {
        if self.write_buffer_dirty {
            self.read_buffer.copy_from_slice(&self.write_buffer);
        } else {
            self.dev.read_block(self.block_id, &mut self.read_buffer)?;
        }

        let data = &self.read_buffer[self.offset..];
        let length = buf.len().min(data.len());
        take_mut(buf, length).copy_from_slice(&data[..length]);

        self.offset += length;
        if self.offset == self.block_size() {
            self.block_id += 1;
            self.offset = 0;
        }

        Ok(length)
    }

    /// Read from the disk, returns the number of bytes read.
    fn read(&mut self, mut buf: &mut [u8]) -> FsBlockResult<usize> {
        if self.closed {
            return Err(FsBlockError::InvalidState);
        }
        let mut read = 0;
        if self.offset != 0 {
            read += self.read_partial(&mut buf)?;
        }
        if buf.len() >= self.block_size() {
            self.flush_buffer()?;
            let blocks = buf.len() >> self.block_size_log2;
            let length = blocks << self.block_size_log2;
            self.dev
                .read_block(self.block_id, take_mut(&mut buf, length))?;
            read += length;

            self.block_id = self
                .block_id
                .checked_add(blocks as u64)
                .ok_or(FsBlockError::InvalidState)?;
        }
        if !buf.is_empty() {
            read += self.read_partial(&mut buf)?;
        }

        Ok(read)
    }

    fn write_partial(&mut self, buf: &mut &[u8]) -> FsBlockResult<usize> {
        if !self.write_buffer_dirty {
            self.dev.read_block(self.block_id, &mut self.write_buffer)?;
            self.write_buffer_dirty = true;
        }

        let data = &mut self.write_buffer[self.offset..];
        let length = buf.len().min(data.len());
        data[..length].copy_from_slice(take(buf, length));

        self.offset += length;
        if self.offset == self.block_size() {
            self.flush_buffer()?;
            self.block_id += 1;
            self.offset = 0;
        }

        Ok(length)
    }

    /// Write to the disk, returns the number of bytes written.
    fn write(&mut self, mut buf: &[u8]) -> FsBlockResult<usize> {
        if self.closed {
            return Err(FsBlockError::InvalidState);
        }
        let mut written = 0;
        if self.offset != 0 {
            written += self.write_partial(&mut buf)?;
        }
        if buf.len() >= self.block_size() {
            if self.write_buffer_dirty {
                self.flush_buffer()?;
            }
            let blocks = buf.len() >> self.block_size_log2;
            let length = blocks << self.block_size_log2;
            self.dev
                .write_block(self.block_id, take(&mut buf, length))?;
            written += length;

            self.block_id = self
                .block_id
                .checked_add(blocks as u64)
                .ok_or(FsBlockError::InvalidState)?;
        }
        if !buf.is_empty() {
            written += self.write_partial(&mut buf)?;
        }

        Ok(written)
    }
}

#[cfg(test)]
mod tests {
    use alloc::{sync::Arc, vec::Vec};
    use core::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    use super::*;

    struct MemoryBlockDevice {
        storage: Arc<Mutex<Vec<u8>>>,
        fail_flush: Option<Arc<AtomicBool>>,
        read_only: bool,
    }

    impl FsBlockDevice for MemoryBlockDevice {
        fn name(&self) -> &str {
            "memory"
        }

        fn num_blocks(&self) -> u64 {
            (self.storage.lock().unwrap().len() / 512) as u64
        }

        fn block_size(&self) -> usize {
            512
        }

        fn physical_block_size(&self) -> usize {
            512
        }

        fn is_read_only(&self) -> bool {
            self.read_only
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
            if self.read_only {
                return Err(FsBlockError::Unsupported);
            }
            let offset = block_id as usize * 512;
            self.storage.lock().unwrap()[offset..offset + buf.len()].copy_from_slice(buf);
            Ok(())
        }

        fn write_block_fua(&mut self, _block_id: u64, _buf: &[u8]) -> FsBlockResult<()> {
            Err(FsBlockError::Unsupported)
        }

        fn flush(&mut self) -> FsBlockResult<()> {
            if self
                .fail_flush
                .as_ref()
                .is_some_and(|fault| fault.load(Ordering::Relaxed))
            {
                Err(FsBlockError::Io)
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn probe_uses_the_selected_volume_and_reports_its_persistent_serial() {
        use super::super::probe;

        let layouts: [(usize, usize, usize, &[u8]); 2] =
            [(54, 38, 39, b"FAT16"), (82, 66, 67, b"FAT32")];
        for (marker, extension, serial, signature) in layouts {
            let mut storage = vec![0; 1024];
            let boot = &mut storage[512..];
            boot[510..512].copy_from_slice(&[0x55, 0xaa]);
            boot[marker..marker + signature.len()].copy_from_slice(signature);
            boot[extension] = 0x29;
            boot[serial..serial + 4].copy_from_slice(&0xdead_beefu32.to_le_bytes());
            let mut device = MemoryBlockDevice {
                storage: Arc::new(Mutex::new(storage)),
                fail_flush: None,
                read_only: true,
            };

            assert!(!probe::matches_format(&mut device, BlockRegion::new(0, 1)).unwrap());
            let selected = BlockRegion::new(1, 1);
            assert!(probe::matches_format(&mut device, selected).unwrap());
            assert_eq!(
                probe::read_uuid(&mut device, selected).unwrap().as_deref(),
                Some("DEAD-BEEF")
            );
        }
    }

    #[test]
    fn dropping_disk_persists_pending_partial_write() {
        let storage = Arc::new(Mutex::new(vec![0; 512]));
        let device = MemoryBlockDevice {
            storage: storage.clone(),
            fail_flush: None,
            read_only: false,
        };
        let mut disk = SeekableDisk::new(Box::new(device), BlockRegion::from_num_blocks(1));

        disk.write(b"fat").expect("buffer partial FAT write");
        drop(disk);

        assert_eq!(&storage.lock().unwrap()[..3], b"fat");
    }

    #[test]
    fn flusher_persists_pending_write_and_propagates_device_error() {
        let fault = Arc::new(AtomicBool::new(true));
        let storage = Arc::new(Mutex::new(vec![0; 512]));
        let device = MemoryBlockDevice {
            storage: storage.clone(),
            fail_flush: Some(fault.clone()),
            read_only: false,
        };
        let mut disk = SeekableDisk::new(Box::new(device), BlockRegion::from_num_blocks(1));
        let flusher = disk.flusher();
        disk.write(b"fat").expect("buffer partial FAT write");

        assert_eq!(flusher.flush(), Err(FsBlockError::Io));
        assert_eq!(flusher.close(), Err(FsBlockError::Io));
        assert_eq!(disk.write(b"!"), Ok(1));
        assert_eq!(&storage.lock().unwrap()[..3], b"fat");
        fault.store(false, Ordering::Relaxed);
        flusher.close().unwrap();
        fault.store(true, Ordering::Relaxed);
        // A late fatfs destructor may try to flush. The sealed cursor must
        // not access the device again, even if the device now returns errors.
        assert_eq!(disk.flush(), Ok(()));
        assert_eq!(disk.write(b"?"), Err(FsBlockError::InvalidState));
        assert_eq!(disk.read(&mut [0]), Err(FsBlockError::InvalidState));
        drop(disk);
        assert_eq!(&storage.lock().unwrap()[..4], b"fat!");
    }

    #[test]
    fn fat_shutdown_retries_failed_flush_and_retains_device_until_last_root() {
        use axfs_ng_vfs::{CachedWriteGuard, CreateAttr, CreateSpec, NodePermission, VfsError};

        let storage = Arc::new(Mutex::new(vec![0; 2 * 1024 * 1024]));
        let region = BlockRegion::from_num_blocks(4096);
        let device = MemoryBlockDevice {
            storage: storage.clone(),
            fail_flush: None,
            read_only: false,
        };
        let mut disk = SeekableDisk::new(Box::new(device), region);
        fatfs::format_volume(&mut disk, fatfs::FormatVolumeOptions::new()).unwrap();
        drop(disk);

        let fault = Arc::new(AtomicBool::new(false));
        let filesystem = super::super::FatFilesystem::mount(
            &axfs_ng_vfs::VfsDomain::new(),
            Box::new(MemoryBlockDevice {
                storage: storage.clone(),
                fail_flush: Some(fault.clone()),
                read_only: false,
            }),
            region,
            None,
        )
        .unwrap();
        let root = filesystem.root_dir();
        let owner = root.filesystem();
        fault.store(true, Ordering::Relaxed);
        assert_eq!(filesystem.shutdown(), Err(VfsError::Io));
        fault.store(false, Ordering::Relaxed);
        drop(CachedWriteGuard::acquire(owner).unwrap());
        owner.stat().unwrap();
        filesystem.shutdown().unwrap();
        assert_eq!(
            CachedWriteGuard::acquire(owner).unwrap_err(),
            VfsError::ResourceBusy
        );
        assert_eq!(owner.remount_read_write(), Err(VfsError::ResourceBusy));
        assert!(matches!(owner.stat(), Err(VfsError::ResourceBusy)));
        let attr = CreateAttr::new(NodePermission::default(), 0, 0);
        assert!(matches!(
            root.as_dir()
                .unwrap()
                .create("late", CreateSpec::Regular, attr),
            Err(VfsError::ResourceBusy)
        ));
        drop(filesystem);
        assert_eq!(
            Arc::strong_count(&storage),
            2,
            "root retains the backing device"
        );
        drop(root);
        assert_eq!(
            Arc::strong_count(&storage),
            1,
            "final root releases the backing device"
        );
    }

    #[test]
    fn fat_remount_respects_backing_write_authority() {
        use axfs_ng_vfs::VfsError;

        let storage = Arc::new(Mutex::new(vec![0; 2 * 1024 * 1024]));
        let region = BlockRegion::from_num_blocks(4096);
        let mut disk = SeekableDisk::new(
            Box::new(MemoryBlockDevice {
                storage: storage.clone(),
                fail_flush: None,
                read_only: false,
            }),
            region,
        );
        fatfs::format_volume(&mut disk, fatfs::FormatVolumeOptions::new()).unwrap();
        drop(disk);

        for read_only in [true, false] {
            let filesystem = super::super::FatFilesystem::mount(
                &axfs_ng_vfs::VfsDomain::new(),
                Box::new(MemoryBlockDevice {
                    storage: storage.clone(),
                    fail_flush: None,
                    read_only,
                }),
                region,
                None,
            )
            .unwrap();
            // Native permissions, not just VFS flags, decide whether remount
            // may publish write access. A physical read-only backend has no
            // original writable authority to restore.
            assert_eq!(
                filesystem.root_dir().filesystem().remount_read_write(),
                if read_only {
                    Err(VfsError::PermissionDenied)
                } else {
                    Ok(())
                }
            );
            assert_eq!(filesystem.is_readonly(), read_only);
        }
    }
}
