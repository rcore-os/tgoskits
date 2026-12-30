//! Hold inode and mount admission until cancelled cache preparation is undone.
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::sync::atomic::Ordering;

use ::kext4::{Operation, Output, WriteClaim};
use axfs_ng_vfs::{CachedWriteBacking, CachedWriteReservation, VfsError, VfsResult};

use super::{Identity, lifecycle::Admission, runtime::Ticket, wait};

pub(super) async fn reserve(
    identity: Arc<Identity>,
    start: u64,
    end: u64,
) -> VfsResult<CachedWriteBacking> {
    let admission = identity.reservations.queue_exclusive()?;
    // Never enqueue a waiter ahead of the cleanup it needs.
    admission.drain_earlier().await;
    let engine = identity.fs.engine.clone();
    let holds = (admission, engine.admit()?);
    let writing = identity.writes.shared().await?;
    if identity.has_backing(start, end).await? {
        return Ok(None);
    }
    let mut token = Backing {
        identity,
        holds: Some(holds),
        blocks: Vec::new(),
        published: start,
    };
    // Cancellation must collect the exact new blocks even if it occurs
    // between the journal publication and completion of the reserve request.
    Ticket::new(&engine.reaper, move |publishing| {
        publishing.store(true, Ordering::Release);
        Box::pin(async move {
            let _writing = writing;
            let mut offset = start;
            while offset < end {
                let len = (end - offset).min(128 * 1024);
                let op = Operation::ReserveWrite {
                    ino: token.identity.ino,
                    offset,
                    len,
                };
                let Output::Reserved {
                    blocks, mapped_end, ..
                } = token.identity.fs.engine.run_admitted(Some(op)).await?
                else {
                    return Err(VfsError::Io);
                };
                token.blocks.extend(blocks);
                offset = mapped_end;
            }
            if token.blocks.is_empty() {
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
    blocks: Vec<WriteClaim>,
    published: u64,
}

impl CachedWriteReservation for Backing {
    fn publish_through(&mut self, end: u64) {
        self.published = self.published.max(end);
    }
}

impl Drop for Backing {
    fn drop(&mut self) {
        let used = self
            .blocks
            .partition_point(|claim| claim.offset() < self.published);
        if used == self.blocks.len() {
            return;
        }
        let blocks = self.blocks.split_off(used);
        let holds = self.holds.take();
        let writing = self.identity.writes.queue_exclusive();
        let identity = self.identity.clone();
        self.identity.fs.engine.reaper.enqueue(Box::new(move || {
            let _holds = holds;
            let result = wait(async {
                let writing = writing?;
                writing.drain_earlier().await;
                for batch in blocks.chunks(128) {
                    let op = Operation::ReleaseWrite {
                        ino: identity.ino,
                        blocks: batch.to_vec(),
                    };
                    identity.fs.engine.run_admitted(Some(op)).await?;
                }
                Ok(())
            });
            if let Err(error) = result {
                log::error!(
                    "kext4 cancelled write on inode {} retained backing: {error}",
                    identity.ino
                );
            }
        }));
    }
}
