//! Translate volume-relative ext4 blocks once. A native endpoint retains its
//! lease through DMA completion. File images run on a separate blocking task.

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};

use ::kext4::{
    Ext4DiskSuperblock,
    io::{IoCompletion, IoOperation, IoRequest},
};
use ax_block::{AsyncBlockIo, BlockDevice, BlockRegion, os::sync::Mutex};
use ax_fs_ng::block_error_to_vfs_error;
use axfs_ng_vfs::{VfsError, VfsResult};

use super::runtime::Worker;

pub(super) struct Volume {
    endpoint: Endpoint,
    region: BlockRegion,
    sector: usize,
    pub(super) bytes: u64,
}

enum Endpoint {
    Async {
        io: Arc<dyn AsyncBlockIo>,
        _lease: Mutex<Box<dyn BlockDevice>>,
    },
    Image {
        device: Arc<Mutex<Option<Box<dyn BlockDevice>>>>,
        worker: Worker,
    },
}

impl Volume {
    pub(super) fn new(device: Box<dyn BlockDevice>, region: BlockRegion) -> VfsResult<Self> {
        let sector = device.block_size();
        if !sector.is_power_of_two()
            || !(512..=65536).contains(&sector)
            || region.start_lba >= region.end_lba
            || region.end_lba > device.num_blocks()
        {
            return Err(VfsError::InvalidInput);
        }
        let bytes = region
            .num_blocks()
            .checked_mul(sector as u64)
            .ok_or(VfsError::ValueOverflow)?;
        if bytes < 2048 {
            return Err(VfsError::InvalidData);
        }
        let endpoint = if let Some(io) = device.async_io() {
            Endpoint::Async {
                io,
                _lease: Mutex::new_initialized(device),
            }
        } else {
            Endpoint::Image {
                device: Arc::new(Mutex::new_initialized(Some(device))),
                worker: Worker::start("ext4-image")?,
            }
        };
        Ok(Self {
            endpoint,
            region,
            sector,
            bytes,
        })
    }

    pub(super) async fn superblock(&self) -> VfsResult<Vec<u8>> {
        let bytes = 2048usize.next_multiple_of(self.sector);
        let buffer = self
            .transfer(0, IoOperation::Read { block: 0, bytes })
            .await?;
        Ok(buffer[1024..2048].to_vec())
    }

    pub(super) fn check_geometry(&self, sb: &Ext4DiskSuperblock) -> VfsResult<()> {
        if !(sb.block_size() as usize).is_multiple_of(self.sector) {
            return Err(VfsError::OperationNotSupported);
        }
        Ok(())
    }

    pub(super) async fn submit(&self, request: IoRequest, block_size: usize) -> IoCompletion {
        let result = self
            .transfer(block_size, request.operation)
            .await
            .map_err(|error| {
                log::error!("kext4 I/O {:?} failed: {error}", request.id);
                ::kext4::Error::Io
            });
        IoCompletion {
            id: request.id,
            result,
        }
    }

    async fn transfer(&self, block_size: usize, op: IoOperation) -> VfsResult<Vec<u8>> {
        let (block, len) = match &op {
            IoOperation::Read { block, bytes } => (*block, *bytes),
            IoOperation::Write { block, data } => (*block, data.len()),
            IoOperation::Flush => (0, 0),
        };
        let offset = block
            .checked_mul(block_size as u64)
            .ok_or(VfsError::ValueOverflow)?;
        if !offset.is_multiple_of(self.sector as u64)
            || !len.is_multiple_of(self.sector)
            || offset
                .checked_add(len as u64)
                .is_none_or(|end| end > self.bytes)
        {
            return Err(VfsError::InvalidInput);
        }
        let lba = self.region.start_lba + offset / self.sector as u64;
        let mut output = if matches!(op, IoOperation::Read { .. }) {
            vec![0; len]
        } else {
            Vec::new()
        };
        match &self.endpoint {
            Endpoint::Async { io, .. } => {
                match op {
                    IoOperation::Read { .. } => io.read(lba, &mut output).await,
                    IoOperation::Write { data, .. } => io.write(lba, &data).await,
                    IoOperation::Flush => io.flush().await,
                }
                .map_err(block_error_to_vfs_error)?;
                Ok(output)
            }
            Endpoint::Image { device, worker } => {
                let device = device.clone();
                worker
                    .call(move || {
                        let mut endpoint = device.lock().take().ok_or(VfsError::BadState)?;
                        let result = match op {
                            IoOperation::Read { .. } => endpoint.read_block(lba, &mut output),
                            IoOperation::Write { data, .. } => endpoint.write_block(lba, &data),
                            IoOperation::Flush => endpoint.flush(),
                        };
                        *device.lock() = Some(endpoint);
                        result.map_err(block_error_to_vfs_error)?;
                        Ok(output)
                    })
                    .await
            }
        }
    }
}
