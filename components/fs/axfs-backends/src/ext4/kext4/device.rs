//! Translate volume-relative ext4 blocks once. A native endpoint retains its
//! lease through DMA completion. File images run on a separate blocking task.

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};

use ::kext4::io::{Geometry, IoCompletion, IoId, IoOperation, IoRequest, IoRun};
use ax_block::{AsyncBlockIo, BlockDevice, BlockRegion, IoHold, os::sync::Mutex};
use ax_fs_ng::block_error_to_vfs_error;
use axfs_ng_vfs::{VfsError, VfsResult};

use super::runtime::Worker;

mod mapped;
mod mmp;

pub(super) struct Volume {
    mmp: Mutex<Option<mmp::Guard>>,
    deadline: core::sync::atomic::AtomicU64,
    flush_supported: bool,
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
    Image(ImageEndpoint),
}

struct ImageEndpoint {
    device: Arc<Mutex<Option<Box<dyn BlockDevice>>>>,
    worker: Worker,
}

impl Volume {
    pub(super) fn new(device: Box<dyn BlockDevice>, region: BlockRegion) -> VfsResult<Self> {
        let sector = device.block_size();
        let flush_supported = device.supports_flush();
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
            Endpoint::Image(ImageEndpoint {
                device: Arc::new(Mutex::new_initialized(Some(device))),
                worker: Worker::start("ext4-image")?,
            })
        };
        Ok(Self {
            mmp: Mutex::new_initialized(None),
            deadline: core::sync::atomic::AtomicU64::new(u64::MAX),
            flush_supported,
            endpoint,
            region,
            sector,
            bytes,
        })
    }

    pub(super) async fn superblock(&self) -> VfsResult<Vec<u8>> {
        let bytes = 2048usize.next_multiple_of(self.sector);
        let buffer = self
            .raw_transfer(self.sector, IoOperation::Read { block: 0, bytes })
            .await?;
        Ok(buffer[1024..2048].to_vec())
    }

    pub(super) async fn flush(&self) -> VfsResult<()> {
        self.check_lease()?;
        self.transfer_at(self.region.start_lba, IoOperation::Flush, None)
            .await
            .map(|_| ())
    }

    pub(super) async fn submit_one(
        &self,
        io: IoRequest,
        geometry: Geometry,
        hold: Option<IoHold>,
    ) -> IoCompletion {
        let result = self.checked_transfer(geometry, io.operation, hold).await;
        IoCompletion {
            id: io.id,
            result: completion_result(io.id, result),
        }
    }

    pub(super) async fn submit(
        &self,
        run: IoRun,
        geometry: Geometry,
        hold: Option<IoHold>,
    ) -> Vec<IoCompletion> {
        let (op, completion) = run.into_parts();
        let result = self.checked_transfer(geometry, op, hold).await;
        let result = completion_result(completion.first_id(), result);
        completion.complete(result)
    }

    async fn checked_transfer(
        &self,
        geometry: Geometry,
        op: IoOperation,
        hold: Option<IoHold>,
    ) -> VfsResult<Vec<u8>> {
        self.check_lease()?;
        let offset = geometry
            .operation_offset(&op)
            .map_err(|_| VfsError::InvalidInput)?;
        self.transfer_at(self.lba(offset), op, hold).await
    }

    // Only the primary and the lease record are outside ordinary mount I/O.
    async fn raw_transfer(&self, size: usize, op: IoOperation) -> VfsResult<Vec<u8>> {
        let raw = Geometry::new(self.sector, self.bytes, size, self.bytes / size as u64)
            .map_err(|_| VfsError::InvalidInput)?;
        let offset = raw
            .operation_offset(&op)
            .map_err(|_| VfsError::InvalidInput)?;
        self.transfer_at(self.lba(offset), op, None).await
    }

    fn lba(&self, checked_offset: u64) -> u64 {
        self.region.start_lba + checked_offset / self.sector as u64
    }

    async fn transfer_at(
        &self,
        lba: u64,
        op: IoOperation,
        hold: Option<IoHold>,
    ) -> VfsResult<Vec<u8>> {
        let mut output = match &op {
            IoOperation::Read { bytes, .. } => vec![0; *bytes],
            _ => Vec::new(),
        };
        match &self.endpoint {
            Endpoint::Async { io, .. } => {
                match op {
                    IoOperation::Read { .. } => io.read_retained(lba, &mut output, hold).await,
                    IoOperation::Write { data, .. } => io.write(lba, &data).await,
                    IoOperation::Flush => io.flush().await,
                }
                .map_err(block_error_to_vfs_error)?;
                Ok(output)
            }
            Endpoint::Image(image) => {
                image
                    .access(move |device| {
                        let _hold = hold;
                        match op {
                            IoOperation::Read { .. } => device.read_block(lba, &mut output),
                            IoOperation::Write { data, .. } => device.write_block(lba, &data),
                            IoOperation::Flush => device.flush(),
                        }
                        .map_err(block_error_to_vfs_error)?;
                        Ok(output)
                    })
                    .await
            }
        }
    }
}

impl ImageEndpoint {
    async fn access<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut dyn BlockDevice) -> VfsResult<T> + Send + 'static,
    ) -> VfsResult<T> {
        let device = self.device.clone();
        self.worker
            .call(move || {
                let mut endpoint = device.lock().take().ok_or(VfsError::BadState)?;
                let result = work(endpoint.as_mut());
                *device.lock() = Some(endpoint);
                result
            })
            .await
    }
}

fn completion_result(id: IoId, result: VfsResult<Vec<u8>>) -> ::kext4::Result<Vec<u8>> {
    result.map_err(|error| {
        log::error!("kext4 I/O {id:?} failed: {error}");
        ::kext4::Error::Io
    })
}
