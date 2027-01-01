//! One page traversal with separate resident and faultable destinations.

use core::io::{BorrowedBuf, BorrowedCursor};

use ax_io::{IoBufMut, Write};
use axfs_ng_vfs::{FileNode, VfsResult};

use super::{CacheIo, OwnedPage, PAGE_SIZE};

/// Request-local position and readahead; no cache lock survives a page copy.
struct CachedRead<'a> {
    cached: &'a CacheIo,
    file: &'a FileNode,
    current: u64,
    end: u64,
    window_pages: usize,
}

impl CacheIo {
    /// Reads into a resident kernel buffer without an intermediate page.
    ///
    /// The cursor's storage must remain resident and exclusively borrowed for
    /// this call. Use [`Self::read_at`] for faultable user-memory Writers.
    /// Returns this call's progress, excluding previously filled cursor bytes.
    /// Allocation or backing-I/O errors may leave a filled prefix in `dst`.
    pub fn read_buf_at(&self, mut dst: BorrowedCursor<'_, u8>, offset: u64) -> VfsResult<usize> {
        let Some(mut reader) = CachedRead::new(self, offset, dst.capacity())? else {
            return Ok(0);
        };
        let mut total = 0;
        while reader.current < reader.end {
            total += reader.read_page(dst.reborrow())?;
        }
        if total > 0 {
            // A buffered read can be served entirely from cached pages and
            // never reach the on-disk reader, so record the access here.
            // Bookkeeping is best-effort and must not fail a completed read
            // (a read-only mount declines the update by design).
            let _ = self.file.record_read_access(crate::os::wall_time());
        }
        Ok(total)
    }

    /// Reads data from the file at `offset` into `dst`.
    pub fn read_at(&self, dst: impl Write + IoBufMut, offset: u64) -> VfsResult<usize> {
        let total = self.read_at_storage(dst, offset)?;
        if total > 0 {
            // A buffered read can be served entirely from cached pages and
            // never reach the on-disk reader, so record the access here.
            // Bookkeeping is best-effort and must not fail a completed read
            // (a read-only mount declines the update by design).
            let _ = self.file.record_read_access(crate::os::wall_time());
        }
        Ok(total)
    }

    /// Reads data without recording read access.
    ///
    /// `FileStorage` implementations delegate raw storage I/O through this
    /// cache. Pure storage I/O must not touch timestamps, so the access record
    /// belongs to the user-facing `read_at` entry only.
    pub(crate) fn read_at_storage(
        &self,
        mut dst: impl Write + IoBufMut,
        offset: u64,
    ) -> VfsResult<usize> {
        let Some(mut reader) = CachedRead::new(self, offset, dst.remaining_mut())? else {
            return Ok(0);
        };
        let mut scratch = OwnedPage::zeroed()?;
        let mut total = 0;
        while reader.current < reader.end {
            let mut snapshot = BorrowedBuf::from(scratch.bytes_mut());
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
    fn new(cached: &'a CacheIo, offset: u64, capacity: usize) -> VfsResult<Option<Self>> {
        let end = offset
            .saturating_add(capacity as u64)
            .min(cached.shared.len());
        if end <= offset {
            return Ok(None);
        }
        let window_pages = if cached.in_memory() {
            1
        } else {
            cached.readahead.lock().plan(offset, end).window_pages
        };
        Ok(Some(Self {
            cached,
            file: &cached.file,
            current: offset,
            end,
            window_pages,
        }))
    }

    fn read_page(&mut self, mut dst: BorrowedCursor<'_, u8>) -> VfsResult<usize> {
        let page_number = (self.current / PAGE_SIZE as u64) as u32;
        let page_start = u64::from(page_number) * PAGE_SIZE as u64;
        let page_offset = (self.current - page_start) as usize;
        let copied = ((self.end - self.current) as usize)
            .min(PAGE_SIZE - page_offset)
            .min(dst.capacity());
        let source = page_offset..page_offset + copied;

        let mut filled = false;
        loop {
            if let Some(copied) =
                self.cached
                    .shared
                    .try_copy_cached_page(page_number, source.clone(), dst.reborrow())
            {
                self.current += copied as u64;
                if copied == 0 {
                    self.end = self.current;
                }
                if filled {
                    self.cached.trim_clean_pages_after_read();
                }
                self.cached.prefetch_after_read(page_number);
                return Ok(copied);
            }
            match self
                .cached
                .populate_page_window(self.file, page_number, self.window_pages)
            {
                Ok(()) => filled = true,
                Err(axfs_ng_vfs::VfsError::ResourceBusy) => {
                    // Ordinary buffered readers may wait for a layout mutation;
                    // fault preparation uses the same fill API and retries in MM.
                    drop(self.cached.shared.mapping_layout_lock.lock());
                }
                Err(error) => return Err(error),
            }
        }
    }
}
