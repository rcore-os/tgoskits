//! File growth owns initialized pages before the backing inode may change
//! size. Cancellation can abandon a waiter, never an already published EOF.

use alloc::vec::Vec;

use axfs_ng_vfs::{CachedWriteBacking, VfsError, VfsResult};

use super::{CacheIo, CachedFileShared, OwnedPage, PAGE_SIZE, PageCache, writeback::Pressure};

const PAGE: u64 = PAGE_SIZE as u64;

/// One bounded, contiguous prefix. Candidates stay private and clean until
/// settlement either publishes them or discards them with their reservation.
pub(super) struct PreparedWrite {
    offset: u64,
    end: u64,
    pages: Vec<PageCache>,
    pub(super) backing: CachedWriteBacking,
}

impl CacheIo {
    pub(super) fn grow(&self, offset: u64, data: &[u8]) -> VfsResult<usize> {
        let old = self.shared.len();
        let mut write = PreparedWrite::stage(offset, data)?;
        let end = write.end;
        let start = offset / PAGE * PAGE;
        let growth = self.growth_plan(old, start, end);
        if growth.is_none() && self.file.needs_cached_write_reservation() {
            write.backing = self.file.reserve_cached_write(start, end)?;
        }
        self.resize_for_write(write, growth)?;
        if !self.in_memory() {
            let pressure = Pressure::snapshot(&self.shared.page_cache.lock());
            if pressure.needs_balance(true) {
                self.shared.balance_sync(pressure)?;
            }
        }
        Ok((end - offset) as usize)
    }

    pub(super) async fn grow_async(&self, offset: u64, data: &[u8]) -> VfsResult<usize> {
        let old = self.shared.len();
        let mut write = PreparedWrite::stage(offset, data)?;
        let end = write.end;
        let start = offset / PAGE * PAGE;
        let growth = self.growth_plan(old, start, end);
        if growth.is_none() && self.file.needs_cached_write_reservation() {
            write.backing = self
                .file
                .inner()
                .reserve_cached_write_async(start, end)
                .await?;
        }
        self.resize_async(end, Some(write), growth).await?;
        if !self.in_memory() {
            let pressure = Pressure::snapshot(&self.shared.page_cache.lock());
            if pressure.needs_balance(true) {
                self.shared.balance_async(pressure).await?;
            }
        }
        Ok((end - offset) as usize)
    }
}

impl PreparedWrite {
    pub(super) fn needs_prefix(&self, old: u64) -> bool {
        self.offset / PAGE == old / PAGE && !self.offset.is_multiple_of(PAGE)
    }

    pub(super) fn end(&self) -> u64 {
        self.end
    }

    fn stage(offset: u64, mut data: &[u8]) -> VfsResult<Self> {
        let mut pages = Vec::new();
        let mut end = offset;
        let skip = (offset % PAGE) as usize;
        pages
            .try_reserve_exact((skip + data.len()).div_ceil(PAGE_SIZE))
            .map_err(|_| VfsError::NoMemory)?;
        while !data.is_empty() {
            let start = (end % PAGE) as usize;
            let len = data.len().min(PAGE_SIZE - start);
            let (next, rest) = data.split_at(len);
            let candidate = match next.try_into() {
                Ok(whole) => OwnedPage::from_bytes(whole),
                Err(_) => OwnedPage::zeroed().map(|mut page| {
                    page.bytes_mut()[start..start + len].copy_from_slice(next);
                    page
                }),
            };
            match candidate {
                Ok(page) => pages.push(PageCache::from_page(page)),
                Err(_) if !pages.is_empty() => break,
                Err(error) => return Err(error),
            }
            data = rest;
            end += len as u64;
        }
        Ok(Self {
            offset,
            end,
            pages,
            backing: None,
        })
    }

    // The mapping barrier and writeback admission exclude old fills, faults
    // and writeback. Keep an existing frame's address and its latest prefix.
    // A miss transfers the fully initialized page without a second copy.
    pub(super) fn publish(mut self, shared: &CachedFileShared, committed: u64) {
        shared.update_disk_reclaim_target(committed);
        if committed <= self.offset {
            return;
        }
        let first = self.offset / PAGE;
        for (i, mut prepared) in self.pages.into_iter().enumerate() {
            let pn = first + i as u64;
            let start = self.offset.saturating_sub(pn * PAGE) as usize;
            if pn * PAGE >= committed {
                break;
            }
            let stop = (committed - pn * PAGE).min(PAGE) as usize;
            if stop < PAGE_SIZE && committed < self.end {
                prepared.data()[stop..].fill(0);
            }
            let source = prepared.backing();
            shared.insert_after_miss(pn as u32, prepared, |page, inserted| {
                if !inserted {
                    page.data()[start..stop].copy_from_slice(&source.read_bytes()[start..stop]);
                }
                if shared.backing.is_some() {
                    page.mark_dirty();
                }
            });
        }
        if let Some(claims) = self.backing.as_mut() {
            claims.publish_through(committed);
        }
    }
}
