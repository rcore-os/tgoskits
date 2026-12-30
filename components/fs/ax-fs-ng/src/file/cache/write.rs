//! Source acquisition can fault or call back into this inode. Layout
//! exclusion starts after acquisition and spans selection of the append EOF.

use alloc::{boxed::Box, vec::Vec};

use ax_io::{IoBuf, IoBufExt, Read};
use axfs_ng_vfs::{BufferedFileTimes, CachedWriteGrowth, FileTime, VfsError, VfsResult};

use super::{CacheIo, OwnedPage, PAGE_SIZE, PageCache, writeback::Pressure};

pub(super) const WRITE_WINDOW: usize = 128 * 1024;

impl CacheIo {
    /// Writes `buf` to the file at `offset`.
    pub fn write_at(&self, buf: impl Read + IoBuf, offset: u64) -> VfsResult<usize> {
        self.write_at_with_completion(buf, offset, |_| Ok(()))
    }

    /// Runs completion after releasing cache locks while retaining write admission.
    pub(crate) fn write_at_with_completion(
        &self,
        buf: impl Read + IoBuf,
        offset: u64,
        complete: impl FnOnce(usize) -> VfsResult<()>,
    ) -> VfsResult<usize> {
        self.write_from(buf, Some(offset), complete).map(|(n, _)| n)
    }

    /// Appends `buf` and returns the accepted length and end position.
    pub fn append(&self, buf: impl Read + IoBuf) -> VfsResult<(usize, u64)> {
        self.append_with_completion(buf, |_| Ok(()))
    }

    pub(crate) fn append_with_completion(
        &self,
        buf: impl Read + IoBuf,
        complete: impl FnOnce(usize) -> VfsResult<()>,
    ) -> VfsResult<(usize, u64)> {
        self.write_from(buf, None, complete)
    }

    fn write_from(
        &self,
        mut input: impl Read + IoBuf,
        offset: Option<u64>,
        complete: impl FnOnce(usize) -> VfsResult<()>,
    ) -> VfsResult<(usize, u64)> {
        let _write = axfs_ng_vfs::CachedWriteGuard::acquire(self.file.filesystem())?;
        let limit = input.remaining();
        let mut progress = WriteProgress::default();
        let result = if let Some(bytes) = input.try_take_slice(limit) {
            self.write_bytes(bytes, offset, &mut progress).map(drop)
        } else {
            self.write_stream(&mut input, offset, limit, &mut progress)
        };
        let accepted = progress.finish(result)?;
        complete(accepted.0)?;
        Ok(accepted)
    }

    fn write_stream(
        &self,
        input: &mut impl Read,
        offset: Option<u64>,
        limit: usize,
        progress: &mut WriteProgress,
    ) -> VfsResult<()> {
        let mut window = Vec::new();
        let mut position = offset;
        loop {
            // Append selects the offset exactly once under layout admission.
            let count = if offset.is_none() {
                limit
            } else {
                (limit - progress.done).min(WRITE_WINDOW)
            };
            read_window(input, &mut window, count)?;
            if !self.write_bytes(&window, position, progress)?
                || window.len() < count
                || progress.done == limit
            {
                return Ok(());
            }
            position = Some(progress.end);
        }
    }

    fn write_bytes(
        &self,
        bytes: &[u8],
        offset: Option<u64>,
        progress: &mut WriteProgress,
    ) -> VfsResult<bool> {
        let _layout = self.shared.mapping_layout_lock.lock()?;
        self.shared.recover_resize_sync()?;
        self.shared.ensure_writeback_owner_active()?;
        progress.end = offset.unwrap_or_else(|| self.shared.len());
        let mut remaining = bytes;
        while !remaining.is_empty() {
            let at = progress.end;
            let old = self.shared.len();
            let (count, growing) = Self::write_window(at, remaining.len(), old)?;
            let (data, rest) = remaining.split_at(count);
            if growing {
                let result = self.grow(at, data);
                progress.grown(old, self.shared.len(), result)?;
            } else {
                self.overwrite(at, data, old, progress)?;
            }
            if progress.end - at < count as u64 {
                return Ok(false);
            }
            remaining = rest;
        }
        Ok(true)
    }

    pub(super) fn write_window(offset: u64, len: usize, old: u64) -> VfsResult<(usize, bool)> {
        let end = offset
            .checked_add(len as u64)
            .ok_or(VfsError::FileTooLarge)?;
        let page = PAGE_SIZE as u64;
        if (end - 1) / page > u64::from(u32::MAX) {
            return Err(VfsError::FileTooLarge);
        }
        if end <= old {
            return Ok((len, false));
        }
        let boundary = old / page * page;
        if offset < boundary {
            return Ok(((boundary - offset) as usize, false));
        }
        Ok((len.min(WRITE_WINDOW - (offset % page) as usize), true))
    }

    fn overwrite(
        &self,
        offset: u64,
        data: &[u8],
        old: u64,
        progress: &mut WriteProgress,
    ) -> VfsResult<()> {
        let end = offset + data.len() as u64;
        let (start, stop) = Self::writeback_range(offset, end, old)?;
        let mut backing = if self.file.needs_cached_write_reservation() {
            self.file.reserve_cached_write(start, stop)?
        } else {
            None
        };
        let mut stamp = self.write_time();
        let mut update = self.shared.lock_for_update();
        let mut done = 0;
        while done < data.len() {
            let at = offset + done as u64;
            let pn = (at / PAGE_SIZE as u64) as u32;
            let from = (at % PAGE_SIZE as u64) as usize;
            let count = (PAGE_SIZE - from).min(data.len() - done);
            let pressure =
                match self.write_page(pn, from, &data[done..done + count], true, stamp.take()) {
                    Ok(pressure) => pressure,
                    Err(_) if done > 0 => break,
                    Err(error) => return Err(error),
                };
            if let Some(token) = backing.as_mut() {
                token.publish_through(((u64::from(pn) + 1) * PAGE_SIZE as u64).min(stop));
            }
            done += count;
            if !self.in_memory() && pressure.needs_balance(false) {
                progress.balance(done, self.shared.balance_dirty_pages(pressure, &mut update))?;
            }
        }
        progress.accept(done);
        Ok(())
    }

    // The provider and clock may call into another subsystem. Obtain the
    // concrete timestamp state before locking a page or the cache index.
    pub(super) fn write_time(&self) -> Option<WriteTime<'_>> {
        let times = self.file.buffered_times()?;
        let at = FileTime::from_duration_saturating(crate::os::wall_time());
        Some(WriteTime { times, at })
    }

    pub(super) fn write_page(
        &self,
        pn: u32,
        start: usize,
        bytes: &[u8],
        read_backing: bool,
        stamp: Option<WriteTime<'_>>,
    ) -> VfsResult<Pressure> {
        let whole: Option<&[u8; PAGE_SIZE]> = bytes.try_into().ok();
        let prepare = || match whole {
            Some(data) => Ok(PageCache::from_page(OwnedPage::from_bytes(data)?)),
            None => self.prepare_cache_page(&self.file, pn, read_backing),
        };
        let (_, pressure) = self.update_or_insert(pn, prepare, |page, inserted| {
            if !inserted || whole.is_none() {
                page.data()[start..start + bytes.len()].copy_from_slice(bytes);
            }
            if !self.in_memory() {
                page.mark_dirty();
                if let Some(stamp) = stamp {
                    stamp.publish();
                }
            }
        })?;
        Ok(pressure)
    }

    // One dirty page is written from its start through the visible EOF.
    pub(super) fn writeback_range(offset: u64, end: u64, old: u64) -> VfsResult<(u64, u64)> {
        let page = PAGE_SIZE as u64;
        if (end - 1) / page > u64::from(u32::MAX) {
            return Err(VfsError::FileTooLarge);
        }
        Ok((
            offset / page * page,
            end.max(old.min(end.div_ceil(page) * page)),
        ))
    }

    // An extension can share the resize transaction only when its
    // writeback range starts exactly at EOF. In particular, mmap faults
    // and partial overwrites must never publish a new file length.
    pub(super) fn growth_plan(
        &self,
        old: u64,
        start: u64,
        end: u64,
    ) -> Option<Box<dyn CachedWriteGrowth>> {
        if start == old && end > old && self.resident_resize.is_none() {
            self.file.inner().plan_cached_growth(old, end)
        } else {
            None
        }
    }
}

// One logical overwrite may dirty many pages. The first successful page
// publishes the time even if a later page faults or the caller cancels.
pub(super) struct WriteTime<'a> {
    times: &'a BufferedFileTimes,
    at: FileTime,
}

impl WriteTime<'_> {
    pub(super) fn publish(self) {
        self.times.modified(self.at);
    }
}

/// Progress is shared by every input window. A failed extension may still
/// have published a prefix, so advancing from the requested length is unsafe.
#[derive(Default)]
pub(super) struct WriteProgress {
    pub(super) done: usize,
    pub(super) end: u64,
}

impl WriteProgress {
    pub(super) fn grown(
        &mut self,
        old: u64,
        visible: u64,
        result: VfsResult<usize>,
    ) -> VfsResult<()> {
        match result {
            Ok(count) => self.accept(count),
            Err(error) => {
                if visible > old {
                    self.accept(visible.saturating_sub(self.end) as usize);
                }
                return Err(error);
            }
        }
        Ok(())
    }

    pub(super) fn balance(&mut self, count: usize, result: VfsResult<()>) -> VfsResult<()> {
        // Preserve synchronous writeback errors on an isolated overwrite.
        // When an earlier window was accepted, a short result must include
        // the bytes this window already made visible as well.
        if result.is_err() && self.done != 0 {
            self.accept(count);
        }
        result
    }

    pub(super) fn accept(&mut self, count: usize) {
        self.done += count;
        self.end += count as u64;
    }

    pub(super) fn finish(self, result: VfsResult<()>) -> VfsResult<(usize, u64)> {
        if self.done == 0 {
            result?;
        }
        Ok((self.done, self.end))
    }
}

// Streaming readers can fault or reenter the cache. Stage their bytes before
// acquiring the index or a frame lock. Slice input never needs this storage.
// A positive short read is progress. A later fault or allocation failure
// returns that prefix. No cache state is touched for a zero-byte source.
fn read_window(input: &mut impl Read, buffer: &mut Vec<u8>, count: usize) -> VfsResult<()> {
    buffer.clear();
    while buffer.len() < count {
        let old = buffer.len();
        let chunk = (count - old).min(WRITE_WINDOW);
        if buffer.try_reserve(chunk).is_err() {
            return if old > 0 {
                Ok(())
            } else {
                Err(VfsError::NoMemory)
            };
        }
        buffer.resize(old + chunk, 0);
        let mut cursor = old;
        while cursor < buffer.len() {
            match input.read(&mut buffer[cursor..]) {
                Ok(0) | Err(_) if cursor > 0 => {
                    buffer.truncate(cursor);
                    return Ok(());
                }
                Ok(0) => {
                    buffer.clear();
                    return Ok(());
                }
                Ok(n) if n <= buffer.len() - cursor => cursor += n,
                Ok(_) => return Err(VfsError::Io),
                Err(error) => return Err(crate::io_error_to_vfs_error(error)),
            }
        }
    }
    Ok(())
}
