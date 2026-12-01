//! Byte reads from an already authorized, block-aligned filesystem source.

use alloc::{boxed::Box, vec::Vec};

use ax_block::{BlockDevice, block::BlockRegion, os::sync::Mutex};
use axfs_ng_vfs::{VfsError, VfsResult};

pub(super) struct ImageSource {
    device: Mutex<Box<dyn BlockDevice>>,
    region: BlockRegion,
    block_size: usize,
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
            device: Mutex::new(device),
            region,
            block_size,
            bytes,
        })
    }

    pub(super) fn byte_len(&self) -> u64 {
        self.bytes
    }

    pub(super) fn read_at(&self, out: &mut [u8], offset: u64) -> VfsResult<usize> {
        let count = out
            .len()
            .min(usize::try_from(self.bytes.saturating_sub(offset)).unwrap_or(usize::MAX));
        if count == 0 {
            return Ok(0);
        }
        let block = offset / self.block_size as u64;
        let within = (offset % self.block_size as u64) as usize;
        let aligned = within
            .checked_add(count)
            .ok_or(VfsError::InvalidInput)?
            .div_ceil(self.block_size)
            .checked_mul(self.block_size)
            .ok_or(VfsError::InvalidInput)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(aligned)
            .map_err(|_| VfsError::NoMemory)?;
        bytes.resize(aligned, 0);
        self.device
            .lock()
            .read_block(self.region.start_lba + block, &mut bytes)
            .map_err(ax_fs_ng::block_error_to_vfs_error)?;
        out[..count].copy_from_slice(&bytes[within..within + count]);
        Ok(count)
    }
}
