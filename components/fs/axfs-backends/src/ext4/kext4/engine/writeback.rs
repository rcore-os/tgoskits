//! Page-cache snapshots retain layout exclusion until the last I/O completes.
//! Initialized runs need only a timestamp update for the first successful write.
//! For unwritten blocks the conversion itself records the time and size.

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ::kext4::{MappedBlocks, Operation, Output, UnwrittenRun, io::IoOperation};
use axfs_ng_vfs::{FileWriteback, VfsError, VfsFuture, VfsResult};

use super::{
    super::{inode::MAX_TRANSFER, vfs_error, wait},
    Engine, Identity, Participant, Ticket,
};

pub(in super::super) struct Writeback {
    file: Arc<Identity>,
    started: bool,
}

enum Destination {
    Overwrite(MappedBlocks),
    Extend(UnwrittenRun, u32),
    Transaction,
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
        wait(self.submit(offset, bytes))
    }

    fn write_async(&mut self, offset: u64, bytes: Vec<u8>) -> VfsFuture<'_, ()> {
        Box::pin(self.submit(offset, bytes))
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
        let engine = &self.file.fs.engine;
        let mount = engine.admit()?;
        let layout = file.writes.exclusive().await?;
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(VfsError::ValueOverflow)?;
        let destination = self.destination(offset, end).await?;
        if matches!(destination, Destination::Overwrite(_)) {
            layout.allow_cached_overwrite();
        }
        let first = !self.started;
        // A single ticket owns all device chunks and the final metadata
        // transition. Cancellation cannot recycle submitted blocks early.
        Ticket::new(&engine.cleanup, move |publishing| {
            Box::pin(async move {
                let _holds = (mount, layout);
                let engine = &file.fs.engine;
                engine.check_live()?;
                match destination {
                    Destination::Transaction => {
                        engine
                            .write_transaction(file.ino, offset, data, &publishing)
                            .await?;
                    }
                    Destination::Overwrite(plan) => {
                        publishing.store(true, Ordering::Release);
                        let result = engine
                            .volume
                            .write_mapped(engine.core.block_size(), plan, data)
                            .await;
                        // Even a failed transfer can have written a prefix.
                        // Account for it before a fallible metadata update.
                        engine.data.completed.fetch_add(1, Ordering::Release);
                        result?;
                        if first {
                            engine.touch_write(&file, &publishing).await?;
                        }
                    }
                    Destination::Extend(run, blocks) => {
                        publishing.store(true, Ordering::Release);
                        let size = engine.core.block_size();
                        engine
                            .volume
                            .write_blocks(size, run.physical(), data)
                            .await?;
                        let op = Operation::CompleteExtension { run, blocks };
                        engine
                            .write_exact(op, &publishing, blocks as usize * size)
                            .await?;
                    }
                }
                file.size_hint.fetch_max(end, Ordering::Relaxed);
                Ok(())
            })
        })
        .await?;
        self.started = true;
        Ok(())
    }

    async fn destination(&self, offset: u64, end: u64) -> VfsResult<Destination> {
        let engine = &self.file.fs.engine;
        engine.check_live()?;
        let bs = engine.core.block_size() as u64;
        if self.file.fs.readonly
            || !engine.core.superblock().features().has_journal()
            || end == offset
            || !offset.is_multiple_of(bs)
            || !end.is_multiple_of(bs)
        {
            return Ok(Destination::Transaction);
        }
        let hint = self.file.size_hint.load(Ordering::Relaxed);
        let blocks = (end - offset) / bs;
        let first = offset / bs;
        if end <= hint
            && let Some(destination) = self.mapped_destination(first, blocks).await?
        {
            return Ok(destination);
        }
        // The cache may have published i_size before submitting these pages.
        // Only kext4 can prove the range is still allocated and unwritten.
        let op = Operation::PrepareExtension {
            ino: self.file.ino,
            offset,
        };
        if let (Output::Extension(Some(run)), _) = engine.query(&op).await?
            && let Ok(count) = u32::try_from(blocks)
            && engine.journal.state.lock().wb.can_initialize(&run, count)
        {
            return Ok(Destination::Extend(run, count));
        }
        // A direct write or a size change may have overtaken the hint.
        // Probe the other layout before choosing transactional writeback.
        if end > hint
            && let Some(destination) = self.mapped_destination(first, blocks).await?
        {
            return Ok(destination);
        }
        Ok(Destination::Transaction)
    }

    async fn mapped_destination(&self, first: u64, blocks: u64) -> VfsResult<Option<Destination>> {
        let Some(plan) = self.file.extent(first).await?.mapped_blocks(first, blocks) else {
            return Ok(None);
        };
        let state = self.file.fs.engine.journal.state.lock();
        Ok(Some(if plan.can_overwrite(&state.wb) {
            Destination::Overwrite(plan)
        } else {
            Destination::Transaction
        }))
    }
}

impl Engine {
    async fn touch_write(
        self: &Arc<Self>,
        file: &Identity,
        publishing: &AtomicBool,
    ) -> VfsResult<()> {
        let now = ax_block::os::time::wall_time();
        let op = Operation::Touch {
            ino: file.ino,
            access: false,
            at: (
                i64::try_from(now.as_secs()).map_err(|_| VfsError::ValueOverflow)?,
                now.subsec_nanos(),
            ),
        };
        let (Output::Done, _) = self
            .run_request(Some(&op), publishing, Some(Participant::Overwrite(file)))
            .await
            .map_err(vfs_error)?
        else {
            return Err(VfsError::Io);
        };
        Ok(())
    }

    async fn write_transaction(
        self: &Arc<Self>,
        ino: u32,
        mut offset: u64,
        data: Vec<u8>,
        publishing: &AtomicBool,
    ) -> VfsResult<()> {
        if data.len() <= MAX_TRANSFER {
            let len = data.len();
            return self
                .write_exact(Operation::Write { ino, offset, data }, publishing, len)
                .await;
        }
        for bytes in data.chunks(MAX_TRANSFER) {
            let op = Operation::Write {
                ino,
                offset,
                data: bytes.to_vec(),
            };
            self.write_exact(op, publishing, bytes.len()).await?;
            offset += bytes.len() as u64;
        }
        Ok(())
    }

    async fn write_exact(
        self: &Arc<Self>,
        op: Operation,
        publishing: &AtomicBool,
        len: usize,
    ) -> VfsResult<()> {
        let out = self.run_owned(&op, publishing).await?;
        if out == Output::Written(len) {
            Ok(())
        } else {
            Err(VfsError::Io)
        }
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
