//! Hold inode and mount admission until cancelled cache preparation is undone.
use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::Ordering;

use ::kext4::{Operation, Output, ReserveMode, WriteReservations};
use axfs_ng_vfs::{
    CachedWriteBacking, CachedWriteGrowth, CachedWriteReservation, GrowthTarget, VfsError,
    VfsFuture, VfsResult,
};

use super::{
    Identity, inode::MAX_TRANSFER, lifecycle::Admission, runtime::Ticket, vfs_error, wait,
};

/// Planning holds only the file identity. Ordering starts at the
/// cache's actual publication point, after its mapping checks succeed.
struct Growth {
    identity: Arc<Identity>,
    old_size: u64,
    size: u64,
}

pub(super) fn growth(
    identity: &Arc<Identity>,
    old_size: u64,
    size: u64,
) -> Option<Box<dyn CachedWriteGrowth>> {
    let bs = identity.fs.engine.core.block_size() as u64;
    if size <= old_size || size - old_size > MAX_TRANSFER as u64 || !old_size.is_multiple_of(bs) {
        return None;
    }
    Some(Box::new(Growth {
        identity: identity.clone(),
        old_size,
        size,
    }))
}

impl CachedWriteGrowth for Growth {
    fn commit(self: Box<Self>, target: GrowthTarget) -> VfsResult<CachedWriteBacking> {
        wait(self.apply(target))
    }

    fn commit_async(
        self: Box<Self>,
        target: GrowthTarget,
    ) -> VfsFuture<'static, CachedWriteBacking> {
        Box::pin(self.apply(target))
    }
}

impl Growth {
    async fn apply(self, target: GrowthTarget) -> VfsResult<CachedWriteBacking> {
        prepare(
            self.identity,
            self.old_size,
            self.size,
            ReserveMode::GrowFromEof,
            target,
        )
        .await
    }
}

pub(super) async fn reserve(
    identity: Arc<Identity>,
    start: u64,
    end: u64,
) -> VfsResult<CachedWriteBacking> {
    prepare(
        identity,
        start,
        end,
        ReserveMode::KeepSize,
        GrowthTarget::Caller,
    )
    .await
}

async fn prepare(
    identity: Arc<Identity>,
    start: u64,
    end: u64,
    mode: ReserveMode,
    target: GrowthTarget,
) -> VfsResult<CachedWriteBacking> {
    if identity.fs.engine.is_readonly() {
        return Err(VfsError::ReadOnlyFilesystem);
    }
    let admission = identity.reservations.exclusive().await?;
    let engine = identity.fs.engine.clone();
    let holds = (admission, engine.admit()?);
    let writing = match mode {
        ReserveMode::GrowFromEof => identity.writes.exclusive().await?,
        ReserveMode::KeepSize => {
            let writing = identity.writes.shared().await?;
            if identity.has_backing(start, end).await? {
                return Ok(None);
            }
            writing
        }
    };
    let mut token = Backing {
        identity,
        holds: Some(holds),
        allocations: WriteReservations::default(),
    };
    // The same ticket must own both journal publication and collection
    // of the new claims. Otherwise a cancelled waiter can lose the result.
    Ticket::new(&engine.cleanup, move |publishing| {
        Box::pin(async move {
            let _writing = writing;
            let inode = &token.identity;
            let ino = inode.ino;
            let mut offset = start;
            while offset < end {
                let stop = end.min(offset.saturating_add(MAX_TRANSFER as u64));
                let op = Operation::Reserve {
                    ino,
                    bytes: offset..stop,
                    mode,
                };
                let previous = (mode == ReserveMode::GrowFromEof)
                    .then(|| inode.times.pending())
                    .flatten();
                let Output::Reserved(grant) = inode.fs.engine.run_owned(&op, &publishing).await?
                else {
                    return Err(VfsError::Io);
                };
                let mapped_end = grant.mapped().end;
                token.allocations.extend(grant).map_err(vfs_error)?;
                if mode == ReserveMode::GrowFromEof {
                    // Growth publishes size and the new logical write time
                    // together, superseding an older buffered overwrite.
                    if let Some(previous) = previous {
                        inode.times.persisted(previous);
                    }
                    if target == GrowthTarget::PreparedPages {
                        // The cache owns an infallible publication record.
                        // A detached ticket transfers ownership in this poll.
                        token.allocations.publish(start..end);
                    }
                    inode.size_hint.store(end, Ordering::Relaxed);
                    break;
                }
                offset = mapped_end;
            }
            if token.allocations.is_empty() {
                Ok(None)
            } else {
                Ok(Some(Box::new(token) as Box<dyn CachedWriteReservation>))
            }
        })
    })
    .await
}

struct Backing {
    identity: Arc<Identity>,
    holds: Option<(Admission, Admission)>,
    allocations: WriteReservations,
}

impl CachedWriteReservation for Backing {
    fn publish_through(&mut self, end: u64) {
        self.allocations.publish(0..end);
    }
}

impl Drop for Backing {
    fn drop(&mut self) {
        if self.allocations.is_empty() {
            return;
        }
        let mut allocations = core::mem::take(&mut self.allocations);
        let holds = self.holds.take();
        let writing = self.identity.writes.queue_exclusive();
        let identity = self.identity.clone();
        self.identity.fs.engine.reaper.enqueue(Box::new(move || {
            let _holds = holds;
            let result = wait(async {
                let writing = writing?;
                writing.drain_earlier().await;
                while let Some(step) = allocations.release() {
                    // This job is already detached and runs to completion.
                    let publishing = core::sync::atomic::AtomicBool::new(false);
                    identity.fs.engine.run_update(step, &publishing).await?;
                }
                Ok(())
            });
            if let Err(error) = result {
                // The caller has gone. Surface a lost rollback to fsync and
                // later writers before allowing another layout publication.
                identity.fs.engine.abort_journal();
                log::error!(
                    "kext4 cancelled write on inode {} retained backing: {error}",
                    identity.ino
                );
            }
        }));
    }
}
