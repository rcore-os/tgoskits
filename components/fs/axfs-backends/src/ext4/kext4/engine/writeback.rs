//! Owned page-cache snapshots. The first write in a round accounts for
//! inode times. Subsequent initialized runs can bypass a metadata transaction
//! while the inode layout and the journal both permit a home write.

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};

use ::kext4::{Operation, Output, io::IoOperation};
use axfs_ng_vfs::{FileWriteback, VfsError, VfsFuture, VfsResult};

use super::{
    super::{inode::MAX_TRANSFER, vfs_error, wait},
    Engine, Identity, Ticket,
};

pub(in super::super) struct Writeback {
    file: Arc<Identity>,
    started: bool,
}

// Barriers apply to the volume. Count *completed* writes at mount scope
// so closing and reopening the last alias cannot forget a pending flush.
#[derive(Default)]
pub(super) struct DataSync {
    completed: AtomicU64,
    durable: AtomicU64,
}

impl FileWriteback for Writeback {
    fn write(&mut self, offset: u64, bytes: Vec<u8>) -> VfsResult<()> {
        wait(self.write_async(offset, bytes))
    }

    fn write_async(&mut self, offset: u64, bytes: Vec<u8>) -> VfsFuture<'_, ()> {
        Box::pin(async move {
            if bytes.len() <= MAX_TRANSFER {
                return self.submit(offset, bytes).await;
            }
            let mut position = offset;
            for chunk in bytes.chunks(MAX_TRANSFER) {
                self.submit(position, chunk.to_vec()).await?;
                position = position
                    .checked_add(chunk.len() as u64)
                    .ok_or(VfsError::ValueOverflow)?;
            }
            Ok(())
        })
    }
}

impl Writeback {
    pub(in super::super) fn new(file: Arc<Identity>) -> Self {
        Self {
            file,
            started: false,
        }
    }

    async fn submit(&mut self, offset: u64, data: Vec<u8>) -> VfsResult<()> {
        let file = self.file.clone();
        let engine = &file.fs.engine;
        let mount = engine.admit()?;
        let layout = file.writes.exclusive().await?;
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(VfsError::ValueOverflow)?;
        if self.started
            && engine.core.superblock().features().has_journal()
            && let Some(block) = file.initialized_blocks(offset, end).await?
            && engine.can_overwrite(block, data.len())
        {
            // Once a device can see the bytes, cancellation must not release
            // the layout to a truncate, a hole punch or a newer writeback.
            return Ticket::new(&self.file.fs.engine.cleanup, move |publishing| {
                Box::pin(async move {
                    let _holds = (mount, layout);
                    let engine = &file.fs.engine;
                    engine.volume.check_lease()?;
                    publishing.store(true, Ordering::Release);
                    let op = IoOperation::Write { block, data };
                    engine.volume.transfer(engine.core.block_size(), op).await?;
                    engine.data.completed.fetch_add(1, Ordering::Release);
                    Ok(())
                })
            })
            .await;
        }

        let len = data.len();
        let op = Operation::Write {
            ino: file.ino,
            offset,
            data,
        };
        let output = self
            .file
            .fs
            .engine
            .start(Some(op), Some(mount), None, Some((file, layout, false)))
            .await?;
        if output != Output::Written(len) {
            return Err(VfsError::Io);
        }
        self.started = true;
        Ok(())
    }
}

impl Engine {
    fn can_overwrite(&self, block: u64, bytes: usize) -> bool {
        let blocks = bytes / self.core.block_size();
        let state = self.journal.state.lock();
        !self.aborted.load(Ordering::Acquire) && state.wb.can_overwrite(block, blocks as u64)
    }
}

impl DataSync {
    pub(super) async fn sync(&self, engine: &Arc<Engine>, scope: (u32, bool)) -> VfsResult<()> {
        let completed = self.completed.load(Ordering::Acquire);
        let pending = self.durable.load(Ordering::Acquire) < completed;
        // Only a still-running dependency guarantees a future pre-commit
        // barrier. A sealed commit might already have issued its flush.
        let (target, flush) = {
            let mut state = engine.journal.state.lock();
            let flush = pending && !state.wb.will_flush(scope);
            (state.wb.request_sync(Some(scope)), flush)
        };
        engine
            .commit_through(target, false)
            .await
            .map_err(vfs_error)?;
        if flush {
            engine.volume.check_lease()?;
            engine.volume.transfer(0, IoOperation::Flush).await?;
        }
        if pending {
            self.durable.fetch_max(completed, Ordering::Release);
        }
        Ok(())
    }
}
