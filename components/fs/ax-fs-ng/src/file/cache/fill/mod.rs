//! Bounded read preparation, coalesced misses and validated publication.

mod pending;

use alloc::vec::Vec;

use axfs_ng_vfs::{FileNode, VfsError, VfsResult};
pub(super) use pending::PendingFills;
use pending::{FillAdmission, FillOwner};

use super::{CacheIo, CacheMappingEvent, CacheMappingResult, OwnedPage, PAGE_SIZE, PageCache};

impl CacheIo {
    pub(super) fn populate_page_window(
        &self,
        file: &FileNode,
        pn: u32,
        window_pages: usize,
    ) -> VfsResult<()> {
        self.fill_page_window(file, pn, window_pages, FillPurpose::Demand)
            .map(|_| ())
    }

    /// Advises the page cache that `[start_pn, end_pn)` will soon be read.
    ///
    /// Non-resident disk-backed pages within the current file length are
    /// queued in bounded readahead windows for asynchronous background
    /// population up to the cache's retention target without blocking the
    /// caller on backing I/O. In-memory files (such as tmpfs/memfd) already
    /// reside in RAM and skip backing I/O without materializing untouched sparse
    /// holes. Scheduling stops promptly on caller cancellation, concurrent
    /// truncation, unavailable background runtime, or when the readahead queue
    /// is full; ownership or protocol errors still surface.
    pub fn prefetch_pages(
        &self,
        start_pn: u32,
        end_pn: u32,
        mut should_stop: impl FnMut() -> bool,
    ) -> VfsResult<usize> {
        if start_pn > end_pn {
            return Err(VfsError::InvalidInput);
        }
        if start_pn == end_pn || self.in_memory() {
            return Ok(0);
        }
        self.shared.ensure_writeback_owner_active()?;

        let file_pages = self
            .shared
            .len()
            .div_ceil(PAGE_SIZE as u64)
            .min(u64::from(u32::MAX) + 1);
        let cap_pages = self.shared.page_cache.lock().cap().get() as u64;
        let start = u64::from(start_pn);
        let end = u64::from(end_pn)
            .min(file_pages)
            .min(start.saturating_add(cap_pages));
        if start >= end {
            return Ok(0);
        }

        let mut scheduled = 0usize;
        let mut cursor = start;
        while cursor < end {
            if should_stop() {
                break;
            }
            let current_file_pages = self
                .shared
                .len()
                .div_ceil(PAGE_SIZE as u64)
                .min(u64::from(u32::MAX) + 1);
            let current_end = end.min(current_file_pages);
            if cursor >= current_end {
                break;
            }

            let window = {
                let cache = self.shared.page_cache.lock();
                while cursor < current_end && cache.contains(&(cursor as u32)) {
                    cursor += 1;
                }
                if cursor >= current_end {
                    break;
                }
                let max_end =
                    current_end.min(cursor + super::readahead::MAX_READAHEAD_PAGES as u64);
                let mut run_end = cursor + 1;
                while run_end < max_end && !cache.contains(&(run_end as u32)) {
                    run_end += 1;
                }
                (run_end - cursor) as usize
            };

            if !self.enqueue_advisory_prefetch(cursor as u32, window) {
                break;
            }
            scheduled += window;
            cursor += window as u64;
        }
        Ok(scheduled)
    }

    pub(super) fn prefetch_page_window(&self, pn: u32, window_pages: usize) -> VfsResult<bool> {
        let file = &self.file;
        let end = (u64::from(pn) + window_pages.min(super::readahead::MAX_READAHEAD_PAGES) as u64)
            .min(self.shared.len().div_ceil(PAGE_SIZE as u64))
            .min(u64::from(u32::MAX) + 1);
        // Another handle may have populated any prefix or interior page.
        // Walk the bounded window instead of treating its first cache hit as
        // successful prefetch of every remaining page.
        for number in u64::from(pn)..end {
            if !self.fill_page_window(
                file,
                number as u32,
                (end - number) as usize,
                FillPurpose::Prefetch,
            )? {
                return Ok(false);
            }
        }
        Ok(end > u64::from(pn))
    }

    fn admit_fill(
        &self,
        _io: super::admission::IoGuard<'_>,
        file: &FileNode,
        pn: u32,
        window_pages: usize,
    ) -> VfsResult<Option<FillAdmission<'_>>> {
        self.shared.ensure_writeback_owner_active()?;
        if self
            .shared
            .mapping_update_in_progress
            .load(core::sync::atomic::Ordering::Acquire)
        {
            return Err(VfsError::ResourceBusy);
        }
        if self.shared.page_cache.lock().contains(&pn) {
            return Ok(None);
        }
        if self.in_memory() {
            self.ensure_page_locked(file, pn, false)?;
            return Ok(None);
        }
        let file_len = self.shared.len();
        if u64::from(pn) >= file_len.div_ceil(PAGE_SIZE as u64) {
            return Err(VfsError::InvalidInput);
        }
        let end = (u64::from(pn)
            + window_pages.clamp(1, super::readahead::MAX_READAHEAD_PAGES) as u64)
            .min(file_len.div_ceil(PAGE_SIZE as u64))
            .min(u64::from(u32::MAX) + 1);
        Ok(Some(self.shared.pending_fills.admit(
            pn,
            end,
            file_len,
            &self.shared.page_cache.lock(),
        )?))
    }

    pub(super) async fn fill_async(&self, pn: u32, window: usize) -> VfsResult<()> {
        let Some(admission) = self.admit_fill(
            self.shared.io_lock.lock_async().await,
            &self.file,
            pn,
            window,
        )?
        else {
            return Ok(());
        };
        match admission {
            FillAdmission::Wait(fill) => self.shared.pending_fills.wait_async(Some(&fill)).await,
            FillAdmission::Capacity => self.shared.pending_fills.wait_async(None).await,
            FillAdmission::Load(owner) => {
                let range = owner.range();
                let prepared = owner.prepare_async(&self.file).await;
                let result =
                    self.publish_fill(self.shared.io_lock.lock_async().await, &owner, prepared);
                if matches!(result, Ok(true)) {
                    self.read_stream.lock().ahead.loaded(range);
                }
                owner.finish(result.map(|_| ()))
            }
        }
    }

    fn publish_fill(
        &self,
        io: super::admission::IoGuard<'_>,
        owner: &FillOwner<'_>,
        prepared: VfsResult<Vec<(u32, PageCache)>>,
    ) -> VfsResult<bool> {
        if !owner.is_valid() {
            drop(io);
            return Ok(false);
        }
        let mut pages = prepared?;
        pages.rotate_left(1);
        for (number, page) in pages {
            self.insert_prepared_page_locked(&self.file, number, page)?;
        }
        Ok(true)
    }

    fn fill_page_window(
        &self,
        file: &FileNode,
        pn: u32,
        window_pages: usize,
        purpose: FillPurpose,
    ) -> VfsResult<bool> {
        let Some(admission) =
            self.admit_fill(self.shared.io_lock.lock(), file, pn, window_pages)?
        else {
            return Ok(true);
        };
        match admission {
            FillAdmission::Wait(_) | FillAdmission::Capacity
                if purpose == FillPurpose::Prefetch =>
            {
                Ok(false)
            }
            FillAdmission::Wait(fill) => fill.wait().map(|_| false),
            FillAdmission::Capacity => self.shared.pending_fills.wait_for_capacity().map(|_| false),
            FillAdmission::Load(owner) => {
                let range = owner.range();
                let prepared = owner.prepare(file);
                let result = match self.publish_fill(self.shared.io_lock.lock(), &owner, prepared) {
                    Ok(false) => return owner.finish(Ok(())).map(|_| false),
                    result => result.map(|_| ()),
                };
                if result.is_ok() && purpose == FillPurpose::Demand {
                    self.read_stream.lock().ahead.loaded(range);
                }
                if purpose == FillPurpose::Prefetch {
                    // A demand that joined speculative I/O retries on failure.
                    // It must not inherit the speculative owner's transient error.
                    owner.finish(Ok(()))?;
                    result.map(|_| true)
                } else {
                    owner.finish(result).map(|_| true)
                }
            }
        }
    }

    /// Retires clean cache owners after a buffered read has copied its demand
    /// page. A live endpoint prevents the insertion path from detaching pages;
    /// its typed callback invalidates any PTE before a frame is freed.
    pub(super) fn trim_clean_pages_after_read(&self) {
        if !self.shared.page_cache.over_target() || !self.shared.has_mapping_endpoint() {
            return;
        }

        let _mapping_update = match self.begin_mapping_reclaim() {
            Ok(guard) => guard,
            Err(VfsError::ResourceBusy) => return,
            Err(error) => {
                log::warn!("clean mapped cache trim deferred: {error:?}");
                return;
            }
        };

        const BATCH: usize = 64;
        let mut candidates = [0u32; BATCH];
        let mut count = 0;
        {
            let cache = self.shared.page_cache.lock();
            if cache.len() <= cache.cap().get() {
                return;
            }
            for (&number, page) in cache.iter().rev() {
                if !page.dirty && page.pins == 0 {
                    candidates[count] = number;
                    count += 1;
                    if count == BATCH {
                        break;
                    }
                }
            }
        }

        for number in candidates.into_iter().take(count) {
            let Some(io) = self.shared.io_lock.try_lock() else {
                return;
            };
            let candidate = {
                let mut cache = self.shared.page_cache.lock();
                if cache.len() <= cache.cap().get() {
                    return;
                }
                let removable = cache
                    .peek_mut(&number)
                    .is_some_and(|page| !page.dirty && page.pins == 0);
                if removable { cache.pop(&number) } else { None }
            };
            drop(io);
            let Some(page) = candidate else {
                continue;
            };

            let result = match page.paddr() {
                Ok(paddr) => self.shared.publish_mapping_event(CacheMappingEvent::Evict(
                    self.cache_page_identity(number, paddr),
                )),
                Err(error) => {
                    log::warn!("clean mapped cache trim deferred: {error:?}");
                    CacheMappingResult::Failed
                }
            };
            match result {
                CacheMappingResult::Retired => {}
                CacheMappingResult::Busy | CacheMappingResult::Quarantined => {
                    let replaced = self.shared.page_cache.lock().put(number, page);
                    drop(replaced);
                }
                CacheMappingResult::Protected | CacheMappingResult::Failed => {
                    let replaced = self.shared.page_cache.lock().put(number, page);
                    drop(replaced);
                    log::warn!("clean mapped cache trim failed for page {number}: {result:?}");
                    return;
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FillPurpose {
    Demand,
    Prefetch,
}

impl FillOwner<'_> {
    fn prepare(&self, file: &FileNode) -> VfsResult<Vec<(u32, PageCache)>> {
        let (mut bytes, offset, readable) = self.stage()?;
        let filled = read_into(file, offset, &mut bytes[..readable], || self.is_valid())?;
        self.pages(bytes, filled)
    }

    async fn prepare_async(&self, file: &FileNode) -> VfsResult<Vec<(u32, PageCache)>> {
        let (mut bytes, offset, readable) = self.stage()?;
        let mut filled = 0;
        while filled < readable && self.is_valid() {
            let position = offset + filled as u64;
            let count = file
                .inner()
                .read_at_async(&mut bytes[filled..readable], position)
                .await?;
            if count == 0 {
                check_eof(position, file.inner().len_async().await?)?;
                break;
            }
            if count > readable - filled {
                return Err(VfsError::Io);
            }
            filled += count;
        }
        self.pages(bytes, filled)
    }

    fn stage(&self) -> VfsResult<(Vec<u8>, u64, usize)> {
        let range = self.range();
        let page_count =
            usize::try_from(range.end - range.start).map_err(|_| VfsError::InvalidInput)?;
        let run_len = page_count
            .checked_mul(PAGE_SIZE)
            .ok_or(VfsError::InvalidInput)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(run_len)
            .map_err(|_| VfsError::NoMemory)?;
        bytes.resize(run_len, 0);
        let offset = range.start * PAGE_SIZE as u64;
        let readable = self.file_len().saturating_sub(offset).min(run_len as u64) as usize;
        Ok((bytes, offset, readable))
    }

    fn pages(&self, mut bytes: Vec<u8>, filled: usize) -> VfsResult<Vec<(u32, PageCache)>> {
        if !self.is_valid() {
            // Publication rechecks validity under the I/O lock and retries.
            return Ok(Vec::new());
        }
        let range = self.range();
        let page_count = bytes.len() / PAGE_SIZE;
        bytes[filled..].fill(0);
        let mut pages = Vec::new();
        pages
            .try_reserve_exact(page_count)
            .map_err(|_| VfsError::NoMemory)?;
        for (number, source) in range.zip(bytes.as_chunks::<PAGE_SIZE>().0) {
            let page = OwnedPage::from_bytes(source)?;
            pages.push((number as u32, PageCache::from_page(page)));
        }
        Ok(pages)
    }
}

// A short read can be a transfer boundary inside a page. Only the prefix
// reported by the backend is initialized, even if it also touched the tail.
pub(super) fn read_into(
    file: &FileNode,
    offset: u64,
    bytes: &mut [u8],
    valid: impl Fn() -> bool,
) -> VfsResult<usize> {
    let mut filled = 0;
    while filled < bytes.len() && valid() {
        let position = offset + filled as u64;
        let count = file.read_at(&mut bytes[filled..], position)?;
        if count == 0 {
            check_eof(position, file.inner().len()?)?;
            break;
        }
        if count > bytes.len() - filled {
            return Err(VfsError::Io);
        }
        filled += count;
    }
    Ok(filled)
}

// Cache-only growth can leave a gap above backing EOF. A zero read below
// that EOF must fail instead of silently turning existing data into a hole.
fn check_eof(position: u64, backing_len: u64) -> VfsResult<()> {
    if position < backing_len {
        return Err(VfsError::Io);
    }
    Ok(())
}
