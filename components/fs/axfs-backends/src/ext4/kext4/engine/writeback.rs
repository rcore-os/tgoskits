//! Page-cache snapshots retain layout exclusion until the last I/O completes.
//! Initialized runs need only a timestamp update for the first successful write.
//! For unwritten blocks the conversion itself records the time and size.

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use ::kext4::{MapIntent, Operation, Output, WritebackPlan, io::IoOperation};
use axfs_ng_vfs::{FileWriteback, VfsError, VfsFuture, VfsResult};

use super::{
    super::{inode::MAX_TRANSFER, vfs_error, wait},
    Engine, Identity, Ticket,
};

pub(in super::super) struct Writeback {
    file: Arc<Identity>,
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
        Self { file }
    }

    async fn submit(&mut self, offset: u64, data: Vec<u8>) -> VfsResult<()> {
        let file = self.file.clone();
        let engine = &self.file.fs.engine;
        let mount = engine.admit()?;
        let layout = file.writes.exclusive().await?;
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(VfsError::ValueOverflow)?;
        let plan = self.plan(offset, data.len()).await?;
        let pending = file.times.pending();
        if matches!(&plan, WritebackPlan::Transfer(t) if t.is_overwrite()) {
            layout.allow_cached_overwrite();
        }
        // A single ticket owns all device chunks and the final metadata
        // transition. Cancellation cannot recycle submitted blocks early.
        Ticket::new(&engine.cleanup, move |publishing| {
            Box::pin(async move {
                let _holds = (mount, layout);
                let engine = &file.fs.engine;
                engine.check_live()?;
                match plan {
                    WritebackPlan::Transaction => {
                        engine
                            .write_transaction(file.ino, offset, data, &publishing)
                            .await?;
                    }
                    WritebackPlan::Transfer(transfer) => {
                        // Cancellation now hands the entire transfer, including
                        // its admission guards, to the completion worker.
                        publishing.store(true, Ordering::Release);
                        let len = data.len();
                        let result = engine
                            .volume
                            .write_mapped(engine.core.block_size(), transfer.segments(), data)
                            .await;
                        let completed = transfer.complete(
                            &mut engine.journal.state.lock().wb,
                            result
                                .as_ref()
                                .map(|()| len)
                                .map_err(|_| ::kext4::Error::Io),
                        );
                        result?;
                        if let Some(op) = completed.map_err(vfs_error)? {
                            engine.write_exact(op, &publishing, len).await?;
                        }
                    }
                }
                if let Some(stamp) = pending {
                    file.publish_modified(stamp, &publishing).await?;
                }
                file.size_hint.fetch_max(end, Ordering::Relaxed);
                Ok(())
            })
        })
        .await
    }

    async fn plan(&self, offset: u64, len: usize) -> VfsResult<WritebackPlan> {
        let engine = &self.file.fs.engine;
        engine.check_live()?;
        if self.file.fs.readonly {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        let bs = engine.core.block_size();
        if !engine.core.superblock().features().has_journal()
            || len == 0
            || !offset.is_multiple_of(bs as u64)
            || !len.is_multiple_of(bs)
        {
            return Ok(WritebackPlan::Transaction);
        }
        let first = offset / bs as u64;
        let mapping = self.file.extent(first, MapIntent::Writeback, None).await?;
        Ok(mapping.writeback(offset, len, &engine.journal))
    }
}

impl Identity {
    // Namespace changes and sync may have no data writeback of their own.
    // Keep the identity and its exclusive ticket through detached publication.
    pub(in super::super) async fn flush_times(self: &Arc<Self>) -> VfsResult<()> {
        if self.times.pending().is_none() {
            return Ok(());
        }
        let engine = &self.fs.engine;
        let mount = engine.admit()?;
        let admission = self.writes.exclusive().await?;
        let Some(stamp) = self.times.pending() else {
            return Ok(());
        };
        let file = self.clone();
        Ticket::new(&engine.cleanup, move |publishing| {
            Box::pin(async move {
                let _holds = (mount, admission);
                file.publish_modified(stamp, &publishing).await
            })
        })
        .await
    }

    // The caller excludes a newer metadata publication, including at
    // cancellation. Cached redirtying may still publish a later sample.
    pub(super) async fn publish_modified(
        &self,
        pending: axfs_ng_vfs::PendingWriteTime,
        publishing: &AtomicBool,
    ) -> VfsResult<()> {
        let time = pending.time();
        let op = Operation::Touch {
            ino: self.ino,
            access: false,
            at: (time.sec(), time.nsec()),
        };
        if self.fs.engine.run_owned(&op, publishing).await? != Output::Done {
            return Err(VfsError::Io);
        }
        self.times.persisted(pending);
        Ok(())
    }
}

impl Engine {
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
                .write_exact(
                    Operation::Write { ino, offset, data }.into(),
                    publishing,
                    len,
                )
                .await;
        }
        for bytes in data.chunks(MAX_TRANSFER) {
            let op = Operation::Write {
                ino,
                offset,
                data: bytes.to_vec(),
            };
            self.write_exact(op.into(), publishing, bytes.len()).await?;
            offset += bytes.len() as u64;
        }
        Ok(())
    }

    async fn write_exact(
        self: &Arc<Self>,
        op: ::kext4::Submission<'_>,
        publishing: &AtomicBool,
        len: usize,
    ) -> VfsResult<()> {
        // A worker may write an old page after utimensat. Data and extent
        // conversion must never manufacture a new logical modification.
        let (out, _) = self
            .run_request(
                Some(op),
                publishing,
                super::RequestContext {
                    writeback: true,
                    ..Default::default()
                },
            )
            .await
            .map_err(vfs_error)?;
        if out == Output::Written(len) {
            Ok(())
        } else {
            Err(VfsError::Io)
        }
    }
}

impl Engine {
    pub(super) async fn sync_inode(self: &Arc<Self>, ino: u32, data_only: bool) -> VfsResult<()> {
        let plan = self
            .journal
            .state
            .lock()
            .wb
            .plan_sync(Some((ino, data_only)));
        self.commit_through(plan.target(), plan.needs_checkpoint())
            .await
            .map_err(vfs_error)?;
        if let Some(barrier) = plan.into_barrier() {
            self.volume.check_lease()?;
            self.volume.transfer(0, IoOperation::Flush).await?;
            self.journal.state.lock().wb.flushed(barrier);
        }
        Ok(())
    }
}
