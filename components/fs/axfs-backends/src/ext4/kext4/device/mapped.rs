//! File data has no request-engine buffer or metadata completion ID.
//! An image worker owns its snapshot. Native queues can borrow disjoint
//! slices of a single snapshot while the writeback ticket retains it.

use alloc::{vec, vec::Vec};
use core::{future::poll_fn, ops::Range, task::Poll};

use ::kext4::{IoRanges, io::IoOperation};
use ax_block::{BlockFuture, IoHold};
use ax_fs_ng::block_error_to_vfs_error;
use axfs_ng_vfs::{VfsError, VfsResult};

use super::{Endpoint, Volume};

/// Bound descriptors per writer. The block queue supplies device backpressure.
const WINDOW: usize = 8;

impl Volume {
    pub(in super::super) async fn read_mapped(
        &self,
        size: usize,
        plan: IoRanges,
        output: &mut [u8],
        hold: &IoHold,
    ) -> VfsResult<()> {
        self.check_lease()?;
        if let [range] = plan.ranges() {
            let block = range.start;
            let bytes = output.len();
            if let Endpoint::Async { io, .. } = &self.endpoint {
                let lba = self.lba(size, block, bytes)?;
                return io.read(lba, output).await.map_err(block_error_to_vfs_error);
            }
            output.copy_from_slice(
                &self
                    .transfer_retained(size, IoOperation::Read { block, bytes }, Some(hold.clone()))
                    .await?,
            );
            return Ok(());
        }
        let len = output.len();
        let pieces = self.pieces(size, plan.ranges(), len)?;
        match &self.endpoint {
            Endpoint::Async { io, .. } => {
                let mut tail = output;
                let reads = pieces.into_iter().map(|(lba, range)| {
                    self.check_lease()?;
                    let (part, rest) = core::mem::take(&mut tail).split_at_mut(range.len());
                    tail = rest;
                    Ok(io.read_retained(lba, part, Some(hold.clone())))
                });
                issue(reads).await
            }
            Endpoint::Image(image) => {
                let hold = hold.clone();
                let data = image
                    .access(move |device| {
                        let _hold = hold;
                        let mut data = vec![0; len];
                        for (lba, range) in pieces {
                            device
                                .read_block(lba, &mut data[range])
                                .map_err(block_error_to_vfs_error)?;
                        }
                        Ok(data)
                    })
                    .await?;
                output.copy_from_slice(&data);
                Ok(())
            }
        }
    }

    pub(in super::super) async fn write_mapped(
        &self,
        size: usize,
        segments: &[Range<u64>],
        data: Vec<u8>,
    ) -> VfsResult<()> {
        self.check_lease()?;
        if let [range] = segments {
            return self
                .transfer(
                    size,
                    IoOperation::Write {
                        block: range.start,
                        data,
                    },
                )
                .await
                .map(|_| ());
        }
        let pieces = self.pieces(size, segments, data.len())?;
        match &self.endpoint {
            Endpoint::Async { io, .. } => {
                let writes = pieces.into_iter().map(|(lba, range)| {
                    self.check_lease()?;
                    Ok(io.write(lba, &data[range]))
                });
                issue(writes).await
            }
            Endpoint::Image(image) => {
                image
                    .access(move |device| {
                        for (lba, range) in pieces {
                            device
                                .write_block(lba, &data[range])
                                .map_err(block_error_to_vfs_error)?;
                        }
                        Ok(())
                    })
                    .await
            }
        }
    }

    // Validate the entire snapshot before any part becomes visible.
    fn pieces(
        &self,
        size: usize,
        segments: &[Range<u64>],
        len: usize,
    ) -> VfsResult<Vec<(u64, Range<usize>)>> {
        let mut parts = Vec::with_capacity(segments.len());
        let mut offset = 0usize;
        for range in segments {
            let bytes = usize::try_from(range.end - range.start)
                .ok()
                .and_then(|blocks| blocks.checked_mul(size))
                .ok_or(VfsError::ValueOverflow)?;
            let end = offset.checked_add(bytes).ok_or(VfsError::ValueOverflow)?;
            parts.push((self.lba(size, range.start, bytes)?, offset..end));
            offset = end;
        }
        if offset != len {
            return Err(VfsError::InvalidInput);
        }
        Ok(parts)
    }
}

// Refill on any completion. After the first error stop admitting segments,
// but keep all already-issued operations alive until the last one retires.
async fn issue<'a>(mut work: impl Iterator<Item = VfsResult<BlockFuture<'a>>>) -> VfsResult<()> {
    let mut pending = Vec::with_capacity(WINDOW.min(work.size_hint().0));
    let mut result = Ok(());
    loop {
        while result.is_ok() && pending.len() < WINDOW {
            match work.next() {
                Some(Ok(io)) => pending.push(io),
                Some(Err(error)) => result = Err(error),
                None => break,
            }
        }
        if pending.is_empty() {
            return result;
        }
        let completed = poll_fn(|cx| {
            for i in 0..pending.len() {
                if let Poll::Ready(done) = pending[i].as_mut().poll(cx) {
                    drop(pending.swap_remove(i));
                    return Poll::Ready(done);
                }
            }
            Poll::Pending
        })
        .await;
        result = result.and(completed.map_err(block_error_to_vfs_error));
    }
}
