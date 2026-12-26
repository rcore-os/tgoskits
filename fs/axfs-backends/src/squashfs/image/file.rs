//! Sparse checkpoints for compressed block lists. No I/O holds the index lock.
use super::*;

const MIN_STRIDE: u64 = 64;
const MAX_POINTS: u64 = 128;

#[derive(Clone, Copy)]
struct BlockCursor {
    index: u64,
    start: u64,
    list: Position,
}

pub(in crate::squashfs) struct BlockIndex {
    stride: u64,
    state: Mutex<Checkpoints>,
}

#[derive(Default)]
struct Checkpoints {
    points: Vec<BlockCursor>,
    next: Option<BlockCursor>,
}

impl Image {
    pub(in crate::squashfs) fn read_file(
        &self,
        inode: &Inode,
        offset: u64,
        out: &mut [u8],
    ) -> VfsResult<usize> {
        let size = inode.metadata.size;
        let wanted = usize::try_from(size.saturating_sub(offset).min(out.len() as u64))
            .map_err(|_| CORRUPT)?;
        if wanted == 0 {
            return Ok(0);
        }
        let InodeData::File {
            start,
            fragment,
            offset: fragment_offset,
            list,
            ref index,
        } = inode.data
        else {
            return Err(VfsError::InvalidInput);
        };
        let block_size = u64::from(self.block_size);
        let file_blocks = if fragment == NO_FRAGMENT {
            size.div_ceil(block_size)
        } else {
            size / block_size
        };
        // Each four-byte record lives in a metadata block with at least a two-byte header.
        if file_blocks > (list.end - list.block).saturating_mul(META_SIZE as u64 / 8) {
            return Err(CORRUPT);
        }
        let first = offset / block_size;
        let mut cursor = BlockCursor {
            index: 0,
            start,
            list,
        };
        if first < file_blocks {
            cursor.seek(self, first, index.as_deref())?;
        }
        let mut done = 0;
        while done < wanted {
            let file_offset = add(offset, done as u64)?;
            let block_offset = (file_offset % block_size) as usize;
            let count = (wanted - done).min(block_size as usize - block_offset);
            let dst = &mut out[done..done + count];
            if file_offset / block_size == file_blocks {
                let data = self.fragment(fragment)?;
                let lo = (fragment_offset as usize)
                    .checked_add(block_offset)
                    .ok_or(CORRUPT)?;
                dst.copy_from_slice(
                    data.get(lo..lo.checked_add(count).ok_or(CORRUPT)?)
                        .ok_or(CORRUPT)?,
                );
            } else {
                let start = cursor.start;
                let encoded = cursor.advance(self, index.as_deref())?;
                if encoded == 0 {
                    dst.fill(0);
                } else {
                    let data = self.data_block(start, encoded)?;
                    dst.copy_from_slice(
                        data.get(block_offset..block_offset + count)
                            .ok_or(CORRUPT)?,
                    );
                }
            }
            done += count;
        }
        if let Some(index) = index
            && cursor.index > first
        {
            index.state.lock().next = Some(cursor);
        }
        Ok(done)
    }
}

impl BlockCursor {
    fn seek(&mut self, image: &Image, first: u64, index: Option<&BlockIndex>) -> VfsResult<()> {
        if let Some(point) = index.and_then(|index| index.nearest(first)) {
            *self = point;
        }
        while self.index < first {
            self.advance(image, index)?;
        }
        Ok(())
    }

    fn advance(&mut self, image: &Image, index: Option<&BlockIndex>) -> VfsResult<u32> {
        let mut encoded = [0; 4];
        image.metadata(&mut self.list, &mut encoded)?;
        let encoded = le32(&encoded, 0);
        self.start = add(self.start, u64::from(encoded & !UNCOMPRESSED_BLOCK))?;
        self.index += 1;
        if let Some(index) = index
            && self.index.is_multiple_of(index.stride)
        {
            index.record(*self);
        }
        Ok(encoded)
    }
}

impl BlockIndex {
    pub(super) fn for_file(size: u64, block_size: u32) -> Option<Arc<Self>> {
        let blocks = size.div_ceil(u64::from(block_size));
        (blocks > MIN_STRIDE).then(|| {
            Arc::new(Self {
                stride: blocks.div_ceil(MAX_POINTS).max(MIN_STRIDE),
                state: Mutex::new(Checkpoints::default()),
            })
        })
    }

    fn nearest(&self, first: u64) -> Option<BlockCursor> {
        let state = self.state.lock();
        let count = (first / self.stride).min(state.points.len() as u64) as usize;
        let checkpoint = state.points[..count].last().copied();
        state
            .next
            .filter(|next| next.index <= first && checkpoint.is_none_or(|p| next.index > p.index))
            .or(checkpoint)
    }

    fn record(&self, cursor: BlockCursor) {
        let mut state = self.state.lock();
        // Other readers may already have filled this prefix. Failure to grow
        // the optional index never prevents streaming the underlying data.
        if cursor.index / self.stride == state.points.len() as u64 + 1
            && state.points.try_reserve(1).is_ok()
        {
            state.points.push(cursor);
        }
    }
}
