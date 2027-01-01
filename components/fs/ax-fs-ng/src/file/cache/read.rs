//! One page traversal with separate resident and faultable destinations.

use alloc::vec::Vec;
use core::{
    io::{BorrowedBuf, BorrowedCursor},
    mem,
};

use ax_io::{IoBufMut, Write};
use axfs_ng_vfs::{FileNode, VfsError, VfsResult};

use super::{
    CacheIo, PAGE_SIZE,
    index::ReadBatch,
    readahead::{ReadAheadPlan, ReadAheadState},
};

/// Open-description state. Independent opens never compete for scratch space.
pub(super) struct ReadStream {
    pub(super) ahead: ReadAheadState,
    spare: Vec<u8>,
}

/// Private snapshot storage, detached before any faultable Writer call.
struct Snapshot<'a> {
    cached: &'a CacheIo,
    bytes: Vec<u8>,
}

/// Request-local position and readahead; no cache lock survives a page copy.
struct CachedRead<'a> {
    cached: &'a CacheIo,
    file: &'a FileNode,
    current: u64,
    end: u64,
    plan: ReadAheadPlan,
    batch: ReadBatch,
}

impl CacheIo {
    /// Reads into a resident kernel buffer without an intermediate page.
    ///
    /// The cursor's storage must remain resident and exclusively borrowed for
    /// this call. Use [`Self::read_at`] for faultable user-memory Writers.
    /// Returns this call's progress, excluding previously filled cursor bytes.
    /// Allocation or backing-I/O errors may leave a filled prefix in `dst`.
    pub fn read_buf_at(&self, mut dst: BorrowedCursor<'_, u8>, offset: u64) -> VfsResult<usize> {
        let Some(mut reader) = CachedRead::new(self, offset, dst.capacity(), None)? else {
            return Ok(0);
        };
        let mut total = 0;
        while reader.current < reader.end {
            total += reader.read_page(dst.reborrow())?;
        }
        Ok(total)
    }

    /// Reads data from the file at `offset` into `dst`.
    pub fn read_at(&self, mut dst: impl Write + IoBufMut, offset: u64) -> VfsResult<usize> {
        let mut scratch = Snapshot {
            cached: self,
            bytes: Vec::new(),
        };
        let Some(mut reader) =
            CachedRead::new(self, offset, dst.remaining_mut(), Some(&mut scratch))?
        else {
            return Ok(0);
        };
        let capacity = (reader.end - offset).min(PAGE_SIZE as u64) as usize;
        scratch
            .bytes
            .try_reserve_exact(capacity)
            .map_err(|_| VfsError::NoMemory)?;
        let mut total = 0;
        while reader.current < reader.end {
            let mut snapshot =
                BorrowedBuf::from(&mut scratch.bytes.spare_capacity_mut()[..capacity]);
            let copied = reader.read_page(snapshot.unfilled())?;
            // A Writer may fault, block, or reenter this cache. read_page has
            // released every cache lock, and short writes consume this same
            // stable snapshot before the next page is fetched.
            dst.write_all(snapshot.filled())
                .map_err(crate::io_error_to_vfs_error)?;
            total += copied;
        }
        Ok(total)
    }
}

impl<'a> CachedRead<'a> {
    fn new(
        cached: &'a CacheIo,
        offset: u64,
        capacity: usize,
        scratch: Option<&mut Snapshot<'_>>,
    ) -> VfsResult<Option<Self>> {
        cached.shared.recover_layout_sync()?;
        let end = offset
            .saturating_add(capacity as u64)
            .min(cached.shared.len());
        if end <= offset {
            return Ok(None);
        }
        let mut plan = ReadAheadPlan {
            window_pages: 1,
            prefetch_at: None,
        };
        let resident = cached.in_memory();
        if !resident || scratch.is_some() {
            let mut stream = cached.read_stream.lock();
            if !resident {
                plan = stream.ahead.plan(offset, end);
            }
            if let Some(snapshot) = scratch {
                snapshot.bytes = mem::take(&mut stream.spare);
            }
        }
        Ok(Some(Self {
            cached,
            file: &cached.file,
            current: offset,
            end,
            plan,
            batch: ReadBatch::new(end),
        }))
    }

    fn read_page(&mut self, mut dst: BorrowedCursor<'_, u8>) -> VfsResult<usize> {
        let page_number =
            u32::try_from(self.current / PAGE_SIZE as u64).map_err(|_| VfsError::FileTooLarge)?;
        let page_start = u64::from(page_number) * PAGE_SIZE as u64;
        let page_offset = (self.current - page_start) as usize;
        let copied = ((self.end - self.current) as usize)
            .min(PAGE_SIZE - page_offset)
            .min(dst.capacity());
        let source = page_offset..page_offset + copied;

        let mut filled = false;
        loop {
            if let Some(copied) = self.cached.shared.try_copy_cached_page(
                &mut self.batch,
                page_number,
                source.clone(),
                dst.reborrow(),
            ) {
                self.current += copied as u64;
                if copied == 0 {
                    self.end = self.current;
                }
                if filled {
                    self.cached.trim_clean_pages_after_read();
                    // A demand fill can publish a new speculative window.
                    self.plan.prefetch_at = Some(u64::from(page_number));
                }
                if self
                    .plan
                    .prefetch_at
                    .is_some_and(|at| u64::from(page_number) >= at)
                {
                    self.cached.prefetch_after_read(page_number);
                }
                return Ok(copied);
            }
            match self
                .cached
                .populate_page_window(self.file, page_number, self.plan.window_pages)
            {
                Ok(()) => filled = true,
                Err(VfsError::ResourceBusy) => {
                    // Ordinary buffered readers may wait for a layout mutation;
                    // fault preparation uses the same fill API and retries in MM.
                    let _layout = self.cached.shared.mapping_layout_lock.lock()?;
                    self.cached.shared.recover_layout_sync()?;
                }
                Err(VfsError::InvalidInput) if self.cached.len() <= self.current => {
                    self.end = self.current;
                    return Ok(0);
                }
                Err(error) => return Err(error),
            }
        }
    }
}

impl ReadStream {
    pub(super) const fn new() -> Self {
        Self {
            ahead: ReadAheadState::new(),
            spare: Vec::new(),
        }
    }
}

impl Drop for Snapshot<'_> {
    fn drop(&mut self) {
        // One spare per open description. A reentrant or parallel reader can
        // use a separate allocation. Release any excess outside the lock.
        if self.bytes.capacity() > 0
            && let Some(mut stream) = self.cached.read_stream.try_lock()
            && self.bytes.capacity() > stream.spare.capacity()
        {
            mem::swap(&mut stream.spare, &mut self.bytes);
        }
    }
}
