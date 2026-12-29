//! Translate volume-relative ext4 blocks once. A native endpoint retains its
//! lease through DMA completion. File images run on a separate blocking task.

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};

use ::kext4::{
    Ext4DiskSuperblock,
    io::{IoCompletion, IoId, IoOperation, IoRequest},
};
use ax_block::{AsyncBlockIo, BlockDevice, BlockRegion, os::sync::Mutex};
use ax_fs_ng::block_error_to_vfs_error;
use axfs_ng_vfs::{VfsError, VfsResult};

use super::runtime::Worker;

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
    Image {
        device: Arc<Mutex<Option<Box<dyn BlockDevice>>>>,
        worker: Worker,
    },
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
            Endpoint::Image {
                device: Arc::new(Mutex::new_initialized(Some(device))),
                worker: Worker::start("ext4-image")?,
            }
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

    pub(super) async fn submit(&self, mut run: Run, block_size: usize) -> Vec<IoCompletion> {
        let op = core::mem::replace(&mut run.operation, IoOperation::Flush);
        let result = match self.check_lease() {
            Ok(()) => self.transfer(block_size, op).await,
            Err(error) => Err(error),
        };
        run.complete(result)
    }

    /// Borrow the destination for native async I/O. Blocking image workers
    /// must retain their own buffer if the caller cancels the read.
    pub(super) async fn read_into(
        &self,
        block_size: usize,
        block: u64,
        output: &mut [u8],
    ) -> VfsResult<()> {
        self.check_lease()?;
        if let Endpoint::Async { io, .. } = &self.endpoint {
            let lba = self.lba(block_size, block, output.len())?;
            return io.read(lba, output).await.map_err(block_error_to_vfs_error);
        }
        let op = IoOperation::Read {
            block,
            bytes: output.len(),
        };
        output.copy_from_slice(&self.transfer(block_size, op).await?);
        Ok(())
    }

    // An extent can span multiple transport requests. The layout owner
    // retains the snapshot until all chunks complete, including on cancellation.
    pub(super) async fn write_blocks(
        &self,
        size: usize,
        block: u64,
        data: Vec<u8>,
    ) -> VfsResult<()> {
        use super::inode::MAX_TRANSFER;
        self.check_lease()?;
        self.lba(size, block, data.len())?;
        if data.len() <= MAX_TRANSFER {
            return self
                .transfer(size, IoOperation::Write { block, data })
                .await
                .map(|_| ());
        }
        let mut next = block;
        for bytes in data.chunks(MAX_TRANSFER) {
            self.check_lease()?;
            if let Endpoint::Async { io, .. } = &self.endpoint {
                let lba = self.lba(size, next, bytes.len())?;
                io.write(lba, bytes)
                    .await
                    .map_err(block_error_to_vfs_error)?;
            } else {
                let op = IoOperation::Write {
                    block: next,
                    data: bytes.to_vec(),
                };
                self.transfer(size, op).await?;
            }
            next += (bytes.len() / size) as u64;
        }
        Ok(())
    }

    fn lba(&self, block_size: usize, block: u64, len: usize) -> VfsResult<u64> {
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
        Ok(self.region.start_lba + offset / self.sector as u64)
    }

    pub(super) async fn transfer(&self, block_size: usize, op: IoOperation) -> VfsResult<Vec<u8>> {
        let (block, len) = match &op {
            IoOperation::Read { block, bytes } => (*block, *bytes),
            IoOperation::Write { block, data } => (*block, data.len()),
            IoOperation::Flush => (0, 0),
        };
        let lba = self.lba(block_size, block, len)?;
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

/// One physical transfer retains the completion contract of every member.
pub(super) struct Run {
    operation: IoOperation,
    members: Vec<(IoId, usize)>,
}

pub(super) fn coalesce(batch: impl IntoIterator<Item = IoRequest>, block_size: usize) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    for IoRequest { id, operation } in batch {
        let bytes = match &operation {
            IoOperation::Read { bytes, .. } => *bytes,
            _ => 0,
        };
        if let Some(run) = runs.last_mut()
            && run.extend(&operation, block_size)
        {
            run.members.push((id, bytes));
        } else {
            runs.push(Run {
                operation,
                members: vec![(id, bytes)],
            });
        }
    }
    runs
}

impl Run {
    pub(super) fn is_flush(&self) -> bool {
        matches!(self.operation, IoOperation::Flush)
    }

    fn extend(&mut self, next: &IoOperation, size: usize) -> bool {
        let adjacent = |start: u64, len: usize, block, extra| {
            len != 0
                && extra != 0
                && len.is_multiple_of(size)
                && len
                    .checked_add(extra)
                    .is_some_and(|total| total <= 128 * 1024)
                && start.checked_add((len / size) as u64) == Some(block)
        };
        match (&mut self.operation, next) {
            (
                IoOperation::Read { block, bytes },
                IoOperation::Read {
                    block: next,
                    bytes: len,
                },
            ) if adjacent(*block, *bytes, *next, *len) => *bytes += *len,
            (
                IoOperation::Write { block, data },
                IoOperation::Write {
                    block: next,
                    data: extra,
                },
            ) if adjacent(*block, data.len(), *next, extra.len()) => data.extend_from_slice(extra),
            _ => return false,
        }
        true
    }

    pub(super) fn complete(self, result: VfsResult<Vec<u8>>) -> Vec<IoCompletion> {
        let mut offset = 0;
        let single = self.members.len() == 1;
        let mut data = result.map_err(|error| {
            log::error!("kext4 I/O {:?} failed: {error}", self.members[0].0);
            ::kext4::Error::Io
        });
        self.members
            .into_iter()
            .map(|(id, len)| {
                let result = match &mut data {
                    Ok(bytes) if single => Ok(core::mem::take(bytes)),
                    Ok(bytes) => {
                        let start = offset;
                        offset += len;
                        Ok(bytes[start..offset].to_vec())
                    }
                    Err(_) => Err(::kext4::Error::Io),
                };
                IoCompletion { id, result }
            })
            .collect()
    }
}
