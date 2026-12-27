//! Byte reads from an already authorized, block-aligned filesystem source.

use alloc::boxed::Box;

use ax_block::{BlockDevice, block::BlockRegion, os::sync::Mutex};
use axfs_ng_vfs::{VfsError, VfsResult};

pub(super) struct ImageSource {
    device: Mutex<Box<dyn BlockDevice>>,
    region: BlockRegion,
    bytes: u64,
}

impl ImageSource {
    pub(super) fn new(device: Box<dyn BlockDevice>, region: BlockRegion) -> VfsResult<Self> {
        let block_size = device.block_size();
        if block_size < 96 || region.num_blocks() == 0 || region.end_lba > device.num_blocks() {
            return Err(VfsError::InvalidInput);
        }
        let bytes = region
            .num_blocks()
            .checked_mul(block_size as u64)
            .ok_or(VfsError::InvalidInput)?;
        Ok(Self {
            device: Mutex::new_initialized(device),
            region,
            bytes,
        })
    }

    pub(super) fn byte_len(&self) -> u64 {
        self.bytes
    }

    pub(super) fn read_at(&self, out: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.region
            .read_at(&mut **self.device.lock(), offset, out)
            .map_err(ax_fs_ng::block_error_to_vfs_error)
    }
}
