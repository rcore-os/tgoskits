//! File data has no request-engine buffer or metadata completion ID.
//! An image worker owns its snapshot. Native queues can borrow disjoint
//! slices of a single snapshot while the writeback ticket retains it.

use alloc::{vec, vec::Vec};
use core::{future::poll_fn, ops::Range, task::Poll};

use ::kext4::{
    FilesystemBlock, IoRanges,
    io::{Geometry, IoOperation},
};
use ax_block::{BlockFuture, IoHold};
use ax_fs_ng::block_error_to_vfs_error;
use axfs_ng_vfs::{VfsError, VfsResult};

use super::{Endpoint, Volume};

/// Bound descriptors per writer. The block queue supplies device backpressure.
const WINDOW: usize = 8;

impl Volume {
    pub(in super::super) async fn read_mapped(
        &self,
        geometry: Geometry,
        plan: IoRanges,
        output: &mut [u8],
        hold: &IoHold,
    ) -> VfsResult<()> {
        self.check_lease()?;
        let len = output.len();
        match &self.endpoint {
            Endpoint::Async { io, .. } => {
                // The queue owns layout admission even if the caller drops
                // the future. A contiguous run follows the same rule.
                let submit = |lba, part| io.read_retained(lba, part, Some(hold.clone()));
                if let [range] = plan.ranges() {
                    let lba = self.mapped_lba(geometry, range, len)?;
                    return submit(lba, output).await.map_err(block_error_to_vfs_error);
                }
                let pieces = self.pieces(geometry, plan.ranges(), len)?;
                let mut tail = output;
                let reads = pieces.into_iter().map(|(lba, range)| {
                    self.check_lease()?;
                    let (part, rest) = core::mem::take(&mut tail).split_at_mut(range.len());
                    tail = rest;
                    Ok(submit(lba, part))
                });
                issue(reads).await
            }
            Endpoint::Image(image) => {
                let pieces = self.pieces(geometry, plan.ranges(), len)?;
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
        geometry: Geometry,
        segments: &[Range<u64>],
        data: Vec<u8>,
    ) -> VfsResult<()> {
        self.check_lease()?;
        if let [range] = segments {
            return self
                .transfer_at(
                    self.mapped_lba(geometry, range, data.len())?,
                    IoOperation::Write {
                        block: range.start,
                        data,
                    },
                    None,
                )
                .await
                .map(|_| ());
        }
        let pieces = self.pieces(geometry, segments, data.len())?;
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
        geometry: Geometry,
        segments: &[Range<u64>],
        len: usize,
    ) -> VfsResult<Vec<(u64, Range<usize>)>> {
        let mut parts = Vec::with_capacity(segments.len());
        let mut offset = 0usize;
        for range in segments {
            let bytes = usize::try_from(range.end.saturating_sub(range.start))
                .ok()
                .and_then(|blocks| blocks.checked_mul(geometry.block_size()))
                .ok_or(VfsError::ValueOverflow)?;
            let end = offset.checked_add(bytes).ok_or(VfsError::ValueOverflow)?;
            parts.push((self.mapped_lba(geometry, range, bytes)?, offset..end));
            offset = end;
        }
        if offset != len {
            return Err(VfsError::InvalidInput);
        }
        Ok(parts)
    }

    fn mapped_lba(&self, geometry: Geometry, range: &Range<u64>, bytes: usize) -> VfsResult<u64> {
        let blocks = range
            .end
            .checked_sub(range.start)
            .ok_or(VfsError::InvalidInput)?;
        let offset = geometry
            .offset(FilesystemBlock::new(range.start), blocks, bytes)
            .map_err(|_| VfsError::InvalidInput)?;
        Ok(self.lba(offset))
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
