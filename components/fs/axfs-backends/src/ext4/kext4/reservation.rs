//! Hold inode and mount admission until cancelled cache preparation is undone.
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::sync::atomic::Ordering;

use ::kext4::{Operation, Output, WriteClaim};
use axfs_ng_vfs::{
    CachedWriteBacking, CachedWriteGrowth, CachedWriteReservation, VfsError, VfsFuture, VfsResult,
};

use super::{Identity, inode::MAX_TRANSFER, lifecycle::Admission, runtime::Ticket, wait};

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
    fn commit(self: Box<Self>) -> VfsResult<CachedWriteBacking> {
        wait(self.apply())
    }

    fn commit_async(self: Box<Self>) -> VfsFuture<'static, CachedWriteBacking> {
        Box::pin(self.apply())
    }
}

impl Growth {
    async fn apply(self) -> VfsResult<CachedWriteBacking> {
        prepare(self.identity, self.old_size, self.size, AdmissionKind::Grow).await
    }
}

pub(super) async fn reserve(
    identity: Arc<Identity>,
    start: u64,
    end: u64,
) -> VfsResult<CachedWriteBacking> {
    prepare(identity, start, end, AdmissionKind::Reserve).await
}

#[derive(Clone, Copy)]
enum AdmissionKind {
    Reserve,
    Grow,
}

async fn prepare(
    identity: Arc<Identity>,
    start: u64,
    end: u64,
    kind: AdmissionKind,
) -> VfsResult<CachedWriteBacking> {
    if identity.fs.readonly {
        return Err(VfsError::ReadOnlyFilesystem);
    }
    let admission = identity.reservations.exclusive().await?;
    let engine = identity.fs.engine.clone();
    let holds = (admission, engine.admit()?);
    let writing = match kind {
        AdmissionKind::Grow => identity.writes.exclusive().await?,
        AdmissionKind::Reserve => {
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
        blocks: Vec::new(),
        published: start,
    };
    // The same ticket must own both journal publication and collection
    // of the new claims. Otherwise a cancelled waiter can lose the result.
    Ticket::new(&engine.reaper, move |publishing| {
        Box::pin(async move {
            let _writing = writing;
            let inode = &token.identity;
            let ino = inode.ino;
            let mut offset = start;
            while offset < end {
                let op = match kind {
                    AdmissionKind::Grow => Operation::GrowWrite {
                        ino,
                        old_size: start,
                        size: end,
                    },
                    AdmissionKind::Reserve => Operation::ReserveWrite {
                        ino,
                        offset,
                        len: (end - offset).min(MAX_TRANSFER as u64),
                    },
                };
                let Output::Reserved {
                    blocks, mapped_end, ..
                } = inode.fs.engine.run_owned(&op, &publishing).await?
                else {
                    return Err(VfsError::Io);
                };
                if token.blocks.is_empty() {
                    token.blocks = blocks;
                } else {
                    token.blocks.extend(blocks);
                }
                if matches!(kind, AdmissionKind::Grow) {
                    inode.size_hint.store(end, Ordering::Relaxed);
                    break;
                }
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
