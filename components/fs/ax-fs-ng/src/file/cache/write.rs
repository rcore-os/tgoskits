//! Buffered writes publish data, reservation progress, then dirty pressure.

use alloc::boxed::Box;

use ax_io::{IoBuf, IoBufExt, Read};
use axfs_ng_vfs::{CachedWriteGrowth, VfsError, VfsResult};

use super::{CacheIo, OwnedPage, PAGE_SIZE, PageCache, writeback::Pressure};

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
        let _write = axfs_ng_vfs::CachedWriteGuard::acquire(self.file.filesystem())?;
        let written = {
            let _layout = self.shared.mapping_layout_lock.lock()?;
            self.shared.recover_resize_sync()?;
            self.write_at_locked(buf, offset)
        }?;
        complete(written)?;
        Ok(written)
    }

    /// Appends `buf` to the end of the file. Returns `(bytes_written, new_end)`.
    pub fn append(&self, buf: impl Read + IoBuf) -> VfsResult<(usize, u64)> {
        self.append_with_completion(buf, |_| Ok(()))
    }

    /// Runs completion after releasing cache locks while retaining write admission.
    pub(crate) fn append_with_completion(
        &self,
        buf: impl Read + IoBuf,
        complete: impl FnOnce(usize) -> VfsResult<()>,
    ) -> VfsResult<(usize, u64)> {
        let _write = axfs_ng_vfs::CachedWriteGuard::acquire(self.file.filesystem())?;
        let (written, end) = {
            let _layout = self.shared.mapping_layout_lock.lock()?;
            self.shared.recover_resize_sync()?;
            let len = self.shared.len();
            self.write_at_locked(buf, len)
                .map(|written| (written, len + written as u64))
        }?;
        complete(written)?;
        Ok((written, end))
    }

    // The caller holds mapping_layout_lock through publication. Reserve
    // independent backing before the update guard. A combined extension
    // instead commits at the ordinary EOF publication point.
    fn write_at_locked(&self, mut buf: impl Read + IoBuf, offset: u64) -> VfsResult<usize> {
        self.shared.ensure_writeback_owner_active()?;
        // An empty request cannot extend the file.
        if buf.is_empty() {
            return Ok(0);
        }
        let file = &self.file;
        let end = offset
            .checked_add(buf.remaining() as u64)
            .ok_or(VfsError::FileTooLarge)?;
        let old_len = self.shared.len();
        let (start, stop) = Self::writeback_range(offset, end, old_len)?;
        let growth = self.growth_plan(old_len, start, stop);
        let mut reservation = if growth.is_none() && file.needs_cached_write_reservation() {
            file.reserve_cached_write(start, stop)?
        } else {
            None
        };
        if end > old_len {
            let _writeback = self.shared.writeback_lock.lock()?;
            self.shared.settle_resize_sync()?;
            let _update = self.shared.lock_for_update();
            let next_epoch = self.shared.prepare_mapping_epoch()?;
            if !old_len.is_multiple_of(PAGE_SIZE as u64) {
                let page_number = (old_len / PAGE_SIZE as u64) as u32;
                let page_start = u64::from(page_number) * PAGE_SIZE as u64;
                self.zero_partial_page_locked(
                    file,
                    page_number,
                    (old_len - page_start) as usize,
                    (end - page_start).min(PAGE_SIZE as u64) as usize,
                )?;
            }
            if let Some(plan) = growth {
                reservation = plan.commit()?;
            } else {
                self.resize_backing(end)?;
            }
            self.shared.update_len_max(end);
            self.shared.publish_mapping_epoch(next_epoch);
        }

        let mut update = self.shared.lock_for_update();
        let mut scratch = None;
        let mut written = 0;
        let mut current = offset;
        while current < end && buf.remaining() > 0 {
            let pn = (current / PAGE_SIZE as u64) as u32;
            let page_start = pn as u64 * PAGE_SIZE as u64;
            let page_offset = (current - page_start) as usize;
            let chunk_len =
                ((PAGE_SIZE - page_offset).min(buf.remaining())).min((end - current) as usize);
            let bytes = match buf.try_take_slice(chunk_len) {
                Some(bytes) => bytes,
                None => read_chunk(&mut buf, &mut scratch, chunk_len)?,
            };
            let n = bytes.len();
            if n == 0 {
                break;
            }
            let pressure = self.write_page(pn, page_offset, bytes, page_start < old_len)?;
            if let Some(token) = reservation.as_mut() {
                token.publish_through((page_start + PAGE_SIZE as u64).min(stop));
            }
            if !self.in_memory() && pressure.needs_balance(end > old_len) {
                self.shared.balance_dirty_pages(pressure, &mut update)?;
            }

            written += n;
            current += n as u64;
        }

        Ok(written)
    }

    /// A full overwrite initializes a missing frame in one copy. A resident
    /// frame may have active mappings and must always be updated in place.
    pub(super) fn write_page(
        &self,
        pn: u32,
        start: usize,
        bytes: &[u8],
        read_backing: bool,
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

// Streaming readers can fault or reenter the cache. Stage their bytes before
// acquiring the index or a frame lock. Slice input never needs this storage.
fn read_chunk<'a>(
    reader: &mut impl Read,
    scratch: &'a mut Option<OwnedPage>,
    limit: usize,
) -> VfsResult<&'a [u8]> {
    let page = match scratch {
        Some(page) => page,
        None => scratch.insert(OwnedPage::zeroed()?),
    };
    let bytes = &mut page.bytes_mut()[..limit];
    let len = reader.read(bytes).map_err(crate::io_error_to_vfs_error)?;
    bytes.get(..len).ok_or(VfsError::Io)
}
