use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec, vec::Vec};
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

    // A rename edits at most two LFN/SFN sets and their parent records.
    directory_writes: VecDeque<(u64, Vec<u8>)>,
    directory_start: Option<u64>,
    staging: bool,
    block_id: u64,
    offset: usize,
    block_size_log2: u8,

    read_buffer: Box<[u8]>,
    // The cursor mutex owns this tag and all writes or scratch reuses invalidate it.
    // FAT frequently reads many 4-byte entries from one sector during cluster walks.
    read_buffer_block: Option<u64>,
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
            state: Arc::new(Mutex::new_initialized(SeekableDiskState {
                dev: RegionBlockDevice::new(dev, region),
                directory_writes: VecDeque::new(),
                directory_start: None,
                staging: false,
                block_id: 0,
                offset: 0,
                block_size_log2,
                read_buffer,
                read_buffer_block: None,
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
        let mut state = self.state.lock();
        state.publish_directory_writes()?;
        let start = state.position();
        let n = state.read(buf)?;
        let end = start + n as u64;
        for (pos, data) in &state.directory_writes {
            let first = start.max(*pos);
            let last = end.min(*pos + data.len() as u64);
            if first < last {
                let dst = (first - start) as usize;
                let src = (first - pos) as usize;
                let len = (last - first) as usize;
                buf[dst..dst + len].copy_from_slice(&data[src..src + len]);
            }
        }
        Ok(n)
    }

    /// Write to the disk, returns the number of bytes written.
    pub fn write(&mut self, buf: &[u8]) -> FsBlockResult<usize> {
        let mut state = self.state.lock();
        state.publish_directory_writes()?;
        let pos = state.position();
        // Keep FAT allocation, dirty flags and newly allocated cluster
        // initialization in sync with fatfs's in-memory free-space counters.
        // Directory records are 32 bytes. fatfs zeros new clusters in sectors.
        if !state.staging
            || state.directory_start.is_none_or(|start| pos < start)
            || (buf.len() == 512 && buf.iter().all(|&b| b == 0))
        {
            return state.write(buf);
        }
        let end = pos
            .checked_add(buf.len() as u64)
            .filter(|&end| end <= state.size())
            .ok_or(FsBlockError::InvalidState)?;
        state.set_position(end)?;
        if let Some((prev, data)) = state.directory_writes.back_mut()
            && *prev + data.len() as u64 == pos
        {
            data.extend_from_slice(buf);
        } else {
            state.directory_writes.push_back((pos, buf.to_vec()));
        }
        Ok(buf.len())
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

    /// The caller holds the FAT mutex across the edit, including cursor
    /// replacement. Never hold the disk mutex while calling back into fatfs.
    pub(super) fn stage_directory_writes(
        &self,
        edit: impl FnOnce() -> axfs_ng_vfs::VfsResult<()>,
    ) -> axfs_ng_vfs::VfsResult<()> {
        self.state
            .lock()
            .begin_directory_edit()
            .map_err(ax_fs_ng::block_error_to_vfs_error)?;
        let result = edit();
        let mut state = self.state.lock();
        state.staging = false;
        if result.is_err() {
            state.directory_writes.clear();
        }
        result
    }

    pub(super) fn flush_metadata_buffer(&self) -> FsBlockResult<()> {
        let mut state = self.state.lock();
        state.publish_directory_writes()?;
        state.flush_buffer()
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

    fn begin_directory_edit(&mut self) -> FsBlockResult<()> {
        if self.closed || self.staging {
            return Err(FsBlockError::InvalidState);
        }
        self.publish_directory_writes()?;
        self.flush_buffer()?;
        if self.directory_start.is_none() {
            self.directory_start = Some(self.directory_offset()?);
        }
        self.staging = true;
        Ok(())
    }

    fn directory_offset(&mut self) -> FsBlockResult<u64> {
        // The mounted BPB places the fixed root (FAT12/16) or data area
        // (FAT32) immediately after the reserved sectors and all FAT copies.
        self.read_buffer_block = None;
        self.dev.read_block(0, &mut self.read_buffer)?;
        let boot = self
            .read_buffer
            .get(..512)
            .ok_or(FsBlockError::InvalidState)?;
        let word = |i: usize| u64::from(u16::from_le_bytes([boot[i], boot[i + 1]]));
        let sectors = match word(22) {
            0 => word(36) | (word(38) << 16),
            short => short,
        };
        Ok((word(14) + u64::from(boot[16]) * sectors) * word(11))
    }

    // Keep the failed record and its successors for retry before further
    // I/O. Never let the writeback cursor change the caller's seek position.
    fn publish_directory_writes(&mut self) -> FsBlockResult<()> {
        if self.staging || self.directory_writes.is_empty() {
            return Ok(());
        }
        self.flush_buffer()?;
        let block_size = self.block_size();
        while let Some(&(mut pos, ref data)) = self.directory_writes.front() {
            let mut bytes = data.as_slice();
            while !bytes.is_empty() {
                let block = pos >> self.block_size_log2;
                let offset = pos as usize & (block_size - 1);
                let n = bytes.len().min(block_size - offset);
                self.read_buffer_block = None;
                self.dev.read_block(block, &mut self.read_buffer)?;
                self.read_buffer[offset..offset + n].copy_from_slice(take(&mut bytes, n));
                self.dev.write_block(block, &self.read_buffer)?;
                pos += n as u64;
            }
            self.directory_writes.pop_front();
        }
        Ok(())
    }

    fn sync(&mut self) -> FsBlockResult<()> {
        if self.closed {
            return Ok(());
        }
        self.publish_directory_writes()?;
        self.flush_buffer()?;
        self.dev.flush()
    }

    fn read_partial(&mut self, buf: &mut &mut [u8]) -> FsBlockResult<usize> {
        if self.write_buffer_dirty {
            self.read_buffer.copy_from_slice(&self.write_buffer);
            self.read_buffer_block = None;
        } else if self.read_buffer_block != Some(self.block_id) {
            // A failed or partial device read must not leave a valid cache tag.
            self.read_buffer_block = None;
            self.dev.read_block(self.block_id, &mut self.read_buffer)?;
            self.read_buffer_block = Some(self.block_id);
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
        // Both direct and buffered writes may replace the cached sector.
        // Invalidate before I/O, including a write that later fails.
        self.read_buffer_block = None;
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
pub(super) mod tests {
    use alloc::{sync::Arc, vec::Vec};
    use core::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    use super::*;

    struct MemoryBlockDevice {
        storage: Arc<Mutex<Vec<u8>>>,
        fail_flush: Option<Arc<AtomicBool>>,
        fail_write_once: bool,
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
            if mem::take(&mut self.fail_write_once) {
                return Err(FsBlockError::Io);
            }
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
                fail_write_once: false,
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
            fail_write_once: false,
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
            fail_write_once: false,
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
    fn committed_directory_edits_retry_before_later_io_without_moving_the_cursor() {
        let storage = Arc::new(Mutex::new(vec![0; 1536]));
        {
            let mut boot = storage.lock().unwrap();
            boot[11..13].copy_from_slice(&512u16.to_le_bytes());
            boot[14] = 1;
        }
        let device = MemoryBlockDevice {
            storage: storage.clone(),
            fail_flush: None,
            fail_write_once: true,
            read_only: false,
        };
        let mut disk = SeekableDisk::new(Box::new(device), BlockRegion::from_num_blocks(3));
        let flusher = disk.flusher();
        flusher
            .stage_directory_writes(|| {
                disk.set_position(1022).unwrap();
                disk.write(b"name").unwrap();
                disk.set_position(1022).unwrap();
                let mut name = [0; 4];
                disk.read(&mut name).unwrap();
                assert_eq!(&name, b"name");
                assert_eq!(&storage.lock().unwrap()[1022..1026], &[0; 4]);
                Ok(())
            })
            .unwrap();
        assert_eq!(flusher.flush_metadata_buffer(), Err(FsBlockError::Io));
        assert_eq!(disk.position(), 1026);
        disk.write(b"!").unwrap();
        disk.flush().unwrap();
        assert_eq!(&storage.lock().unwrap()[1022..1027], b"name!");
    }

    #[test]
    fn fat_shutdown_retries_failed_flush_and_retains_device_until_last_root() {
        use axfs_ng_vfs::{CachedWriteGuard, CreateAttr, CreateSpec, NodePermission, VfsError};

        let storage = Arc::new(Mutex::new(vec![0; 2 * 1024 * 1024]));
        let region = BlockRegion::from_num_blocks(4096);
        let device = MemoryBlockDevice {
            storage: storage.clone(),
            fail_flush: None,
            fail_write_once: false,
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
                fail_write_once: false,
                read_only: false,
            }),
            region,
            ax_fs_ng::block_filesystem::page_cache_host(),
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
                fail_write_once: false,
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
                    fail_write_once: false,
                    read_only,
                }),
                region,
                ax_fs_ng::block_filesystem::page_cache_host(),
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

    #[test]
    fn fat_inode_identity_survives_cache_eviction_and_retires_once_on_unlink() {
        use axfs_ng_vfs::{
            CreateAttr, CreateSpec, FilesystemId, InodeId, InodeLifecycleObserver, Mountpoint,
            NodePermission, VfsDomain,
        };

        const ATTR: CreateAttr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);

        struct RecordingObserver(Mutex<Vec<(FilesystemId, InodeId)>>);
        impl InodeLifecycleObserver for RecordingObserver {
            fn on_inode_retired(&self, filesystem: FilesystemId, inode: InodeId) {
                self.0.lock().unwrap().push((filesystem, inode));
            }
        }

        let storage = Arc::new(Mutex::new(vec![0; 2 * 1024 * 1024]));
        let region = BlockRegion::from_num_blocks(4096);
        let mut disk = SeekableDisk::new(
            Box::new(MemoryBlockDevice {
                storage: storage.clone(),
                fail_flush: None,
                fail_write_once: false,
                read_only: false,
            }),
            region,
        );
        fatfs::format_volume(&mut disk, fatfs::FormatVolumeOptions::new()).unwrap();
        drop(disk);

        let domain = VfsDomain::new();
        let observer = Arc::new(RecordingObserver(Mutex::new(Vec::new())));
        let weak_observer: alloc::sync::Weak<dyn InodeLifecycleObserver> =
            Arc::downgrade(&observer) as alloc::sync::Weak<dyn InodeLifecycleObserver>;
        domain.register_inode_lifecycle_observer(weak_observer);

        let filesystem = super::super::FatFilesystem::mount(
            &domain,
            Box::new(MemoryBlockDevice {
                storage: storage.clone(),
                fail_flush: None,
                fail_write_once: false,
                read_only: false,
            }),
            region,
            ax_fs_ng::block_filesystem::page_cache_host(),
            None,
        )
        .unwrap();
        let mount = Mountpoint::new_root(&filesystem);
        let root = mount.root_location();
        let fs_id = root.mountpoint().filesystem_id();

        let sub = root.create("sub", CreateSpec::Directory, ATTR).unwrap();
        let watched = sub
            .create("watched.txt", CreateSpec::Regular, ATTR)
            .unwrap();
        let watched_ino = watched.inode();
        let sub_ino = sub.inode();
        let token = watched
            .entry()
            .retain_inode_identity()
            .expect("FAT must provide an identity retention token");
        drop(watched);
        drop(sub);

        // Evict all cached dentries while the file remains linked.
        root.entry().as_dir().unwrap().clear_cached_entries();
        assert!(
            observer.0.lock().unwrap().is_empty(),
            "cache eviction of a linked FAT entry must not emit retirement"
        );

        let sub_again = root.lookup_no_follow("sub").unwrap();
        let watched_again = sub_again.lookup_no_follow("watched.txt").unwrap();
        assert_eq!(sub_again.inode(), sub_ino);
        assert_eq!(watched_again.inode(), watched_ino);

        // Rename across directories and evict again: inode identity stays stable.
        sub_again.rename("watched.txt", &root, "moved.txt").unwrap();
        drop(watched_again);
        drop(sub_again);
        root.entry().as_dir().unwrap().clear_cached_entries();

        let moved = root.lookup_no_follow("moved.txt").unwrap();
        assert_eq!(moved.inode(), watched_ino);
        assert!(observer.0.lock().unwrap().is_empty());

        // Real unlink fires retirement once when the last live node drops.
        drop(moved);
        root.unlink("moved.txt", false).unwrap();
        assert_eq!(
            core::mem::take(&mut *observer.0.lock().unwrap()),
            vec![(fs_id, InodeId::new(watched_ino))]
        );

        // A newly created file at the same name must not inherit the retired inode.
        let recreated = root.create("moved.txt", CreateSpec::Regular, ATTR).unwrap();
        assert_ne!(recreated.inode(), watched_ino);
        let kept_token = recreated.entry().retain_inode_identity().unwrap();
        drop(recreated);
        drop(token);

        // Holding an identity token must never pin the FAT filesystem or block device.
        drop(root);
        drop(mount);
        drop(filesystem);
        assert_eq!(
            Arc::strong_count(&storage),
            1,
            "identity token alone must not block FAT unmount / device release"
        );
        drop(kept_token);
    }

    pub(crate) fn test_memory_fat_filesystem(
        domain: &Arc<axfs_ng_vfs::VfsDomain>,
    ) -> (axfs_ng_vfs::Filesystem, Arc<Mutex<Vec<u8>>>) {
        let storage = Arc::new(Mutex::new(vec![0; 2 * 1024 * 1024]));
        let region = BlockRegion::from_num_blocks(4096);
        let mut disk = SeekableDisk::new(
            Box::new(MemoryBlockDevice {
                storage: storage.clone(),
                fail_flush: None,
                fail_write_once: false,
                read_only: false,
            }),
            region,
        );
        fatfs::format_volume(&mut disk, fatfs::FormatVolumeOptions::new()).unwrap();
        drop(disk);

        let filesystem = super::super::FatFilesystem::mount(
            domain,
            Box::new(MemoryBlockDevice {
                storage: storage.clone(),
                fail_flush: None,
                fail_write_once: false,
                read_only: false,
            }),
            region,
            ax_fs_ng::block_filesystem::page_cache_host(),
            None,
        )
        .unwrap();
        (filesystem, storage)
    }

    #[test]
    fn partial_read_reuses_cached_sector_and_invalidates_on_write_or_error() {
        use core::sync::atomic::AtomicUsize;

        use fatfs::{Seek, SeekFrom};

        struct CountingBlockDevice {
            storage: Vec<u8>,
            reads: Arc<AtomicUsize>,
            fail_next_read: Arc<AtomicBool>,
        }

        impl FsBlockDevice for CountingBlockDevice {
            fn name(&self) -> &str {
                "counting-memory"
            }
            fn num_blocks(&self) -> u64 {
                (self.storage.len() / 512) as u64
            }
            fn block_size(&self) -> usize {
                512
            }
            fn physical_block_size(&self) -> usize {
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
                self.reads.fetch_add(1, Ordering::Relaxed);
                if self.fail_next_read.swap(false, Ordering::Relaxed) {
                    return Err(FsBlockError::Io);
                }
                let offset = block_id as usize * 512;
                buf.copy_from_slice(&self.storage[offset..offset + buf.len()]);
                Ok(())
            }
            fn write_block(&mut self, block_id: u64, buf: &[u8]) -> FsBlockResult<()> {
                let offset = block_id as usize * 512;
                self.storage[offset..offset + buf.len()].copy_from_slice(buf);
                Ok(())
            }
            fn write_block_fua(&mut self, _block_id: u64, _buf: &[u8]) -> FsBlockResult<()> {
                Err(FsBlockError::Unsupported)
            }
            fn flush(&mut self) -> FsBlockResult<()> {
                Ok(())
            }
        }

        let mut storage = vec![0u8; 2048];
        storage[0..4].copy_from_slice(&[1, 2, 3, 4]);
        storage[4..8].copy_from_slice(&[5, 6, 7, 8]);
        storage[512..516].copy_from_slice(&[9, 10, 11, 12]);

        let reads = Arc::new(AtomicUsize::new(0));
        let fail_next_read = Arc::new(AtomicBool::new(false));
        let dev = CountingBlockDevice {
            storage,
            reads: Arc::clone(&reads),
            fail_next_read: Arc::clone(&fail_next_read),
        };
        let mut disk = SeekableDisk::new(Box::new(dev), BlockRegion::from_num_blocks(4));

        // 1. Two 4-byte reads in the same sector issue only one device read.
        let mut buf = [0u8; 4];
        assert_eq!(disk.read(&mut buf).unwrap(), 4);
        assert_eq!(buf, [1, 2, 3, 4]);
        assert_eq!(disk.read(&mut buf).unwrap(), 4);
        assert_eq!(buf, [5, 6, 7, 8]);
        assert_eq!(reads.load(Ordering::Relaxed), 1);

        // 2. Writing into the cached sector invalidates the cache tag.
        disk.seek(SeekFrom::Start(0)).unwrap();
        assert_eq!(disk.write(&[0xaa]).unwrap(), 1);
        disk.flush().unwrap();
        let reads_after_flush = reads.load(Ordering::Relaxed);
        disk.seek(SeekFrom::Start(0)).unwrap();
        assert_eq!(disk.read(&mut buf).unwrap(), 4);
        assert_eq!(buf, [0xaa, 2, 3, 4]);
        assert_eq!(reads.load(Ordering::Relaxed), reads_after_flush + 1);

        // 3. A failed read never leaves a valid tag; retrying reads from device again.
        let reads_before_err = reads.load(Ordering::Relaxed);
        fail_next_read.store(true, Ordering::Relaxed);
        disk.seek(SeekFrom::Start(512)).unwrap();
        assert!(disk.read(&mut buf).is_err());
        assert_eq!(reads.load(Ordering::Relaxed), reads_before_err + 1);
        assert_eq!(disk.read(&mut buf).unwrap(), 4);
        assert_eq!(buf, [9, 10, 11, 12]);
        assert_eq!(reads.load(Ordering::Relaxed), reads_before_err + 2);
    }
}
