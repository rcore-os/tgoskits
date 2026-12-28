//! Shared, cancellation-safe device endpoints.
use alloc::{boxed::Box, sync::Arc};
use core::{future::Future, pin::Pin};

use super::{BlockDevice, BlockRegion, NativeHandleBlockDevice};
use crate::{BlockError, BlockResult};

/// One device operation. Drop abandons the waiter, never an admitted transfer.
pub type BlockFuture<'a> = Pin<Box<dyn Future<Output = BlockResult<()>> + Send + 'a>>;

/// Task-context I/O using the same block addresses as the synchronous endpoint.
/// Partial writes are possible on errors or cancellation. Flush after awaiting
/// writes to establish a durability boundary.
pub trait AsyncBlockIo: Send + Sync {
    /// Reads whole logical blocks into the caller's buffer.
    fn read<'a>(&'a self, lba: u64, out: &'a mut [u8]) -> BlockFuture<'a>;
    /// Writes whole logical blocks from the caller's buffer.
    fn write<'a>(&'a self, lba: u64, data: &'a [u8]) -> BlockFuture<'a>;
    /// Writes back dirty buffers and submits a device barrier.
    fn flush(&self) -> BlockFuture<'_>;
}

pub(super) struct RegionIo {
    inner: Arc<dyn AsyncBlockIo>,
    region: BlockRegion,
    size: usize,
}

impl RegionIo {
    pub(super) fn new(inner: Arc<dyn AsyncBlockIo>, region: BlockRegion, size: usize) -> Self {
        Self {
            inner,
            region,
            size,
        }
    }
    fn translate(&self, lba: u64, len: usize) -> BlockResult<u64> {
        if self.size == 0 || !len.is_multiple_of(self.size) {
            return Err(BlockError::InvalidRequest);
        }
        let start = self
            .region
            .start_lba
            .checked_add(lba)
            .ok_or(BlockError::InvalidRequest)?;
        if start
            .checked_add((len / self.size) as u64)
            .is_none_or(|end| end > self.region.end_lba)
        {
            return Err(BlockError::InvalidRequest);
        }
        Ok(start)
    }
}

impl AsyncBlockIo for RegionIo {
    fn read<'a>(&'a self, lba: u64, out: &'a mut [u8]) -> BlockFuture<'a> {
        Box::pin(async move { self.inner.read(self.translate(lba, out.len())?, out).await })
    }
    fn write<'a>(&'a self, lba: u64, data: &'a [u8]) -> BlockFuture<'a> {
        Box::pin(async move {
            self.inner
                .write(self.translate(lba, data.len())?, data)
                .await
        })
    }
    fn flush(&self) -> BlockFuture<'_> {
        self.inner.flush()
    }
}

pub(super) struct NativeIo {
    device: NativeHandleBlockDevice,
    retention: Arc<dyn Send + Sync>,
}
impl NativeIo {
    pub(super) fn new(device: NativeHandleBlockDevice) -> Self {
        Self {
            retention: device.handle.clone(),
            device,
        }
    }
    pub(super) fn retained(
        device: NativeHandleBlockDevice,
        retention: Arc<dyn Send + Sync>,
    ) -> Self {
        Self { device, retention }
    }
}

impl AsyncBlockIo for NativeIo {
    fn read<'a>(&'a self, lba: u64, out: &'a mut [u8]) -> BlockFuture<'a> {
        Box::pin(async move {
            self.device
                .handle
                .async_read(lba, out, self.device.io_owner()?, self.retention.clone())
                .await
        })
    }
    fn write<'a>(&'a self, lba: u64, data: &'a [u8]) -> BlockFuture<'a> {
        Box::pin(async move {
            if self.device.is_read_only() {
                return Err(BlockError::Unsupported);
            }
            self.device
                .handle
                .async_write(lba, data, self.device.io_owner()?, self.retention.clone())
                .await
        })
    }
    fn flush(&self) -> BlockFuture<'_> {
        Box::pin(async move {
            self.device
                .handle
                .async_flush(self.device.io_owner()?, self.retention.clone())
                .await
        })
    }
}
