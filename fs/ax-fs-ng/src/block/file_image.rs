//! Filesystem images served through one prepared data handle.

use alloc::string::String;

use axfs_ng_vfs::{VfsError, VfsResult};

use super::FsBlockDevice;
use crate::{BlockError, BlockResult, file::FileDataHandle};

const SECTOR_SIZE: usize = 512;

pub(crate) struct FileImageDevice {
    // The handle retains the exact backing and actual opened-device leases.
    data: FileDataHandle,
    name: String,
    num_blocks: u64,
    read_only: bool,
}

impl FileImageDevice {
    pub(crate) fn new(data: FileDataHandle, name: String, read_only: bool) -> VfsResult<Self> {
        let num_blocks = data.len()? / SECTOR_SIZE as u64;
        if num_blocks == 0 {
            return Err(VfsError::InvalidInput);
        }
        Ok(Self {
            data,
            name,
            num_blocks,
            read_only,
        })
    }

    fn byte_offset(&self, block: u64, len: usize) -> BlockResult<u64> {
        if !len.is_multiple_of(SECTOR_SIZE) {
            return Err(BlockError::InvalidRequest);
        }
        let blocks = (len / SECTOR_SIZE) as u64;
        let end = block
            .checked_add(blocks)
            .ok_or(BlockError::InvalidRequest)?;
        if end > self.num_blocks {
            return Err(BlockError::InvalidRequest);
        }
        block
            .checked_mul(SECTOR_SIZE as u64)
            .ok_or(BlockError::InvalidRequest)
    }
}

impl FsBlockDevice for FileImageDevice {
    fn namespace_independent_io(&self) -> bool {
        self.data.legacy_namespace_independent_io()
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn num_blocks(&self) -> u64 {
        self.num_blocks
    }

    fn block_size(&self) -> usize {
        SECTOR_SIZE
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn read_block(&mut self, block: u64, buf: &mut [u8]) -> BlockResult {
        let offset = self.byte_offset(block, buf.len())?;
        let len = buf.len();
        let read = self.data.read_at(buf, offset).map_err(|_| BlockError::Io)?;
        if read != len {
            return Err(BlockError::Io);
        }
        Ok(())
    }

    fn write_block(&mut self, block: u64, buf: &[u8]) -> BlockResult {
        if self.read_only {
            return Err(BlockError::Unsupported);
        }
        let offset = self.byte_offset(block, buf.len())?;
        let written = self
            .data
            .write_at(buf, offset)
            .map_err(|_| BlockError::Io)?;
        if written != buf.len() {
            return Err(BlockError::Io);
        }
        Ok(())
    }

    fn flush(&mut self) -> BlockResult {
        self.data.sync(false).map_err(|_| BlockError::Io)
    }
}

#[cfg(all(test, feature = "native-resident", not(target_os = "none")))]
mod tests {
    use ax_runtime as _;
    use axfs_ng_vfs::{CreateAttr, CreateSpec, Mountpoint, NodePermission};
    use axfs_ramfs::{MemoryFs, MemoryKind};

    use super::*;
    use crate::file::{CachedFile, File, FileBackend, FileDataBinding, FileFlags, resident_file};

    #[test]
    fn prepared_image_keeps_exact_io_permissions_and_revokes_old_snapshots() {
        let (fs, _) = MemoryFs::create_with_ordered_names(
            crate::filesystem_domain(),
            MemoryKind::Ramfs,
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
        let backend = FileBackend::Cached(CachedFile::get_or_create(file).unwrap());
        backend.set_len(4096).unwrap();
        let opened = File::new(backend.clone(), FileFlags::READ | FileFlags::WRITE);
        let data = FileDataHandle::from_prepared_backing(&opened).unwrap();
        let binding = FileDataBinding::new(data, false).unwrap();
        let mut device =
            FileImageDevice::new(binding.data_handle(), "image".into(), false).unwrap();
        assert!(device.namespace_independent_io());
        assert!(matches!(device.fork_io(), Err(BlockError::Unsupported)));
        let bytes = [0x5a; 512];
        device.write_block(0, &bytes).unwrap();
        let mut read = [0; 512];
        device.read_block(0, &mut read).unwrap();
        assert_eq!(read, bytes);
        backend.read_at(&mut read[..], 0).unwrap();
        assert_eq!(read, bytes);
        assert!(matches!(
            device.read_block(8, &mut read),
            Err(BlockError::InvalidRequest)
        ));
        device.flush().unwrap();

        let mut readonly =
            FileImageDevice::new(binding.data_handle(), "image".into(), true).unwrap();
        assert!(matches!(
            readonly.write_block(0, &bytes),
            Err(BlockError::Unsupported)
        ));
        binding.publish_state(true, false);
        assert!(matches!(device.write_block(0, &bytes), Err(BlockError::Io)));
        device.read_block(0, &mut read).unwrap();
        assert_eq!(read, bytes);
        binding.publish_state(false, true);
        assert!(matches!(
            device.read_block(0, &mut read),
            Err(BlockError::Io)
        ));
        assert!(matches!(device.flush(), Err(BlockError::Io)));
    }
}
