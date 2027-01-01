//! Per-inode publication. Buffered growth, truncation, range edits and
//! direct writes all hand off the same barrier before cancellable submission.

mod direct;
mod range;
mod resize;

use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use axfs_ng_vfs::{VfsError, VfsResult};

use super::{
    CacheIo, CacheMappingEvent, CacheMappingResult, CachedFileShared, PAGE_SIZE, PageCache,
    admission, growth::PreparedWrite,
};

impl CacheIo {
    pub(super) fn begin_mapping_update(&self) -> VfsResult<MappingUpdateGuard<'_>> {
        let layout = self.shared.mapping_layout_lock.lock()?;
        self.shared.recover_layout_sync()?;
        let barrier = MappingBarrier::change(&self.shared, &self.shared.io_lock.lock())?;
        Ok(MappingUpdateGuard {
            _barrier: barrier,
            _layout: layout,
        })
    }

    fn complete_layout(&self, len: u64, result: VfsResult<()>) -> VfsResult<()> {
        match result {
            Ok(()) => self.shared.finish_layout(len),
            Err(error) => {
                // A restartable shrink can publish EOF before cleanup fails.
                self.shared.settle_layout_sync()?;
                Err(error)
            }
        }
    }

    async fn complete_layout_async(&self, len: u64, result: VfsResult<()>) -> VfsResult<()> {
        match result {
            Ok(()) => self.shared.finish_layout(len),
            Err(error) => {
                self.shared.settle_layout().await?;
                Err(error)
            }
        }
    }

    // Reclaim changes only cache ownership. An admitted fill stops before
    // the first indexed page, so unrelated fills can remain valid.
    pub(super) fn begin_mapping_reclaim(&self) -> VfsResult<MappingUpdateGuard<'_>> {
        let layout = self
            .shared
            .mapping_layout_lock
            .try_lock()
            .ok_or(VfsError::ResourceBusy)?;
        let barrier = MappingBarrier::exclude_faults(&self.shared)?;
        Ok(MappingUpdateGuard {
            _barrier: barrier,
            _layout: layout,
        })
    }
}

/// Serializes a file mapping-layout change against buffered cache publication.
///
/// Linux uses `address_space::invalidate_lock` for the same boundary: buffered
/// cache population takes the shared side while truncate and hole-punch take
/// the exclusive side. `ax-sync` does not yet provide a sleepable RW lock, so
/// cached I/O and layout mutation use this exclusive sleepable lock. Faults do
/// not acquire it while holding address-space state; they observe the atomic
/// publication barrier and retry instead.
pub(super) struct MappingUpdateGuard<'a> {
    _barrier: MappingBarrier<'a>,
    _layout: admission::SyncOwner<'a>,
}

/// Excludes new faults and fills while layout admission serializes writers.
/// A submitted change can outlive its waiter. Transfer the barrier to the
/// inode before submission so only settlement can reopen the mapping.
struct MappingBarrier<'a> {
    shared: &'a CachedFileShared,
    transferred: bool,
}

impl<'a> MappingBarrier<'a> {
    // The I/O guard closes the gap between a fill checking the barrier and
    // registering its ticket. Acquiring only layout admission leaves that gap.
    fn change(shared: &'a CachedFileShared, _io: &admission::IoGuard<'_>) -> VfsResult<Self> {
        let barrier = Self::exclude_faults(shared)?;
        shared.pending_fills.invalidate();
        Ok(barrier)
    }

    fn exclude_faults(shared: &'a CachedFileShared) -> VfsResult<Self> {
        shared
            .mapping_update_in_progress
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| VfsError::ResourceBusy)?;
        Ok(Self {
            shared,
            transferred: false,
        })
    }

    // The caller holds writeback admission through the result or cancellation.
    fn transfer(mut self, change: PendingLayout) {
        *self.shared.pending_layout.lock() = Some(change);
        self.shared.layout_pending.store(true, Ordering::Release);
        self.transferred = true;
    }
}

impl Drop for MappingBarrier<'_> {
    fn drop(&mut self) {
        if !self.transferred {
            self.shared
                .mapping_update_in_progress
                .store(false, Ordering::Release);
        }
    }
}

/// Registration precedes submission. A cancelled waiter leaves the inode
/// responsible for the retired frames and for finding the authoritative EOF.
pub(super) enum PendingLayout {
    Range {
        target: u64,
        epoch: Option<u64>,
        // An insert or collapse that leaves EOF unchanged did not commit.
        // A punch or an overwrite can commit without changing EOF.
        shifted: Option<RetiredPageBatch>,
    },
    Resize(ResizeState),
}

pub(super) struct ResizeState {
    len: u64,
    epoch: u64,
    retired: Option<RetiredPageBatch>,
    write: Option<PreparedWrite>,
}

impl CachedFileShared {
    pub(super) fn recover_layout_sync(&self) -> VfsResult<()> {
        if self.layout_pending.load(Ordering::Acquire) {
            let _round = self.writeback_lock.lock()?;
            self.settle_layout_sync()?;
        }
        Ok(())
    }

    // The caller owns writeback admission. Settlement can run without
    // layout admission because the mapping barrier excludes other updates.
    pub(super) fn settle_layout_sync(&self) -> VfsResult<()> {
        if self.layout_pending.load(Ordering::Acquire) {
            let len = self.backing()?.inner().settle_layout()?;
            self.finish_layout(len)?;
        }
        Ok(())
    }

    pub(super) async fn settle_layout(&self) -> VfsResult<()> {
        if self.layout_pending.load(Ordering::Acquire) {
            let len = self.backing()?.inner().settle_layout_async().await?;
            self.finish_layout(len)?;
        }
        Ok(())
    }

    // The writeback reservation and published mapping barrier exclude
    // content mutation. All older fills were invalidated under I/O exclusion.
    fn finish_layout(&self, len: u64) -> VfsResult<()> {
        let old = self.len();
        let mut pending = self.pending_layout.lock();
        let (target, atomic_shift) = match pending.as_ref().ok_or(VfsError::BadState)? {
            PendingLayout::Resize(resize) => (resize.len, false),
            PendingLayout::Range {
                target, shifted, ..
            } => (*target, shifted.is_some()),
        };
        // A legacy backend can extend a file by issuing multiple zero writes.
        // A short allocation commits only the initialized prefix. A shrink
        // cannot be interpolated because its retired mappings are indivisible.
        if len != old && len != target && (atomic_shift || !(old < len && len < target)) {
            return Err(VfsError::BadState);
        }
        let change = pending.take().ok_or(VfsError::BadState)?;
        drop(pending);
        match change {
            PendingLayout::Resize(resize) => self.publish_resize(resize, old, len),
            PendingLayout::Range { epoch, shifted, .. } => {
                let rolled_back = shifted.is_some() && len == old;
                if let Some(frames) = shifted {
                    if rolled_back {
                        frames.restore_shared(self);
                    } else {
                        frames.retire_invalidated();
                    }
                }
                if len != old {
                    self.set_len(len);
                }
                if !rolled_back && let Some(epoch) = epoch {
                    self.publish_mapping_epoch(epoch);
                }
            }
        }
        self.mapping_update_in_progress
            .store(false, Ordering::Release);
        self.layout_pending.store(false, Ordering::Release);
        Ok(())
    }

    fn publish_resize(&self, resize: ResizeState, old: u64, len: u64) {
        if old != len {
            let boundary = old.min(len);
            let tail = (boundary % PAGE_SIZE as u64) as usize;
            let needs_write = old < len
                && self
                    .backing
                    .as_ref()
                    .is_some_and(|file| !file.inner().resize_zeroes_tail());
            if tail != 0
                && let Ok(pn) = u32::try_from(boundary / PAGE_SIZE as u64)
                && let Some(mut page) = self.page_cache.lock().get_mut(&pn)
            {
                page.data()[tail..].fill(0);
                if page.dirty || needs_write {
                    page.mark_dirty();
                }
            }
            if let Some(write) = resize.write {
                write.publish(self, len);
                self.len.store(len, Ordering::Release);
            } else {
                self.set_len(len);
            }
            self.publish_mapping_epoch(resize.epoch);
        }
        if let Some(retired) = resize.retired {
            if len == old {
                retired.restore_shared(self);
            } else {
                retired.retire_invalidated();
            }
        }
    }
}

/// Move-only ownership of cache pages detached for one mapping update.
///
/// Every vector is reserved before a page leaves the cache index. Callback
/// failure can therefore retain every exact frame owner until it is restored.
struct DetachedPageBatch {
    pages: Vec<(u32, PageCache)>,
    retired: Vec<(u32, PageCache)>,
    replaced: Vec<PageCache>,
}

/// Detached frame owners whose reverse mappings have been retired.
///
/// Retirement is not final invalidation: the pages remain owned here until the
/// backing mutation commits. An error can therefore restore the same dirty
/// cache objects instead of reconstructing data from stale backing storage.
#[must_use = "retired cache owners must be restored or finalized after backing commit"]
pub(super) struct RetiredPageBatch {
    pages: Vec<(u32, PageCache)>,
    replaced: Vec<PageCache>,
}

impl DetachedPageBatch {
    fn prepare(capacity: usize) -> VfsResult<Self> {
        let mut pages = Vec::new();
        pages
            .try_reserve_exact(capacity)
            .map_err(|_| VfsError::NoMemory)?;
        let mut retired = Vec::new();
        retired
            .try_reserve_exact(capacity)
            .map_err(|_| VfsError::NoMemory)?;
        let mut replaced = Vec::new();
        replaced
            .try_reserve_exact(capacity)
            .map_err(|_| VfsError::NoMemory)?;
        Ok(Self {
            pages,
            retired,
            replaced,
        })
    }

    fn restore(mut self, cached: &CacheIo) {
        let mut guard = cached.shared.page_cache.lock();
        while let Some((page_number, page)) = self.pages.pop() {
            if let Some(page) = guard.put(page_number, page) {
                self.replaced.push(page);
            }
        }
        while let Some((page_number, page)) = self.retired.pop() {
            if let Some(page) = guard.put(page_number, page) {
                self.replaced.push(page);
            }
        }
        drop(guard);
        // A replaced cache owner may release its frame. Keep all final owner
        // drops outside the cache-index lock.
        drop(self.replaced);
    }

    fn into_retired(self) -> RetiredPageBatch {
        let Self {
            pages,
            retired,
            replaced,
        } = self;
        debug_assert!(pages.is_empty());
        drop(pages);
        RetiredPageBatch {
            pages: retired,
            replaced,
        }
    }
}

impl RetiredPageBatch {
    fn restore(self, cached: &CacheIo) {
        self.restore_shared(&cached.shared);
    }

    fn restore_shared(mut self, shared: &super::CachedFileShared) {
        let mut guard = shared.page_cache.lock();
        while let Some((page_number, page)) = self.pages.pop() {
            if let Some(page) = guard.put(page_number, page) {
                self.replaced.push(page);
            }
        }
        drop(guard);
        drop(self.replaced);
    }

    fn retire_invalidated(self) {
        let Self { pages, replaced } = self;
        for (_, page) in pages {
            page.retire_invalidated();
        }
        drop(replaced);
    }
}

impl CacheIo {
    // A same-length operation can commit after cancellation. Refetch the
    // affected pages even when observing EOF alone cannot detect the change.
    fn retire_range(&self, start: u64, end: u64) -> VfsResult<RetiredPageBatch> {
        let pages = self.cached_pages_in(start, end)?;
        if !pages.is_empty() {
            self.shared.write_range_locked(&pages)?;
        }
        let discarded = DetachedPageBatch::prepare(pages.len())?;
        self.retire_pages(self.shared.io_lock.lock(), start, end, &pages, discarded)
    }

    async fn retire_range_async(&self, start: u64, end: u64) -> VfsResult<RetiredPageBatch> {
        let pages = self.cached_pages_in(start, end)?;
        if !pages.is_empty() {
            self.shared.write_range_locked_async(&pages).await?;
        }
        let discarded = DetachedPageBatch::prepare(pages.len())?;
        let io = self.shared.io_lock.lock_async().await;
        self.retire_pages(io, start, end, &pages, discarded)
    }

    fn retire_pages(
        &self,
        io: super::admission::IoGuard<'_>,
        start: u64,
        end: u64,
        pages: &[u32],
        mut discarded: DetachedPageBatch,
    ) -> VfsResult<RetiredPageBatch> {
        if !self.cached_page_set_matches(start, end, pages) {
            return Err(VfsError::ResourceBusy);
        }
        self.detach_clean_pages(pages, &mut discarded)?;
        drop(io);
        self.notify_discarded_pages(discarded)
    }

    fn detach_clean_pages(
        &self,
        affected_pages: &[u32],
        discarded: &mut DetachedPageBatch,
    ) -> VfsResult<()> {
        let mut guard = self.shared.page_cache.lock();
        if affected_pages.iter().any(|pn| {
            guard
                .get(pn)
                .is_some_and(|page| page.pins != 0 || page.dirty)
        }) {
            return Err(VfsError::ResourceBusy);
        }
        for &pn in affected_pages {
            if let Some(page) = guard.pop(&pn) {
                discarded.pages.push((pn, page));
            }
        }
        Ok(())
    }

    fn cached_pages_from(&self, start_page: u64) -> VfsResult<Vec<u32>> {
        self.cached_pages_in(start_page, u64::MAX)
    }

    /// Takes a sorted cache-index snapshot without growing a vector while the
    /// cache lock is held. The first pass only measures, allocation happens
    /// lock-free, and the second pass retries if concurrent insertion exceeded
    /// the prepared capacity.
    pub(super) fn cached_pages_in(&self, start_page: u64, end_page: u64) -> VfsResult<Vec<u32>> {
        let contains = |page_number: u32| {
            let page = u64::from(page_number);
            start_page <= page && page < end_page
        };
        let mut pages = Vec::new();
        loop {
            pages.clear();
            let required = {
                let guard = self.shared.page_cache.lock();
                guard
                    .iter()
                    .filter(|(page_number, _)| contains(**page_number))
                    .count()
            };
            if pages.capacity() < required {
                pages
                    .try_reserve_exact(required)
                    .map_err(|_| VfsError::NoMemory)?;
            }

            let guard = self.shared.page_cache.lock();
            let mut overflowed = false;
            for (&page_number, _) in guard.iter() {
                if !contains(page_number) {
                    continue;
                }
                if pages.len() == pages.capacity() {
                    overflowed = true;
                    break;
                }
                pages.push(page_number);
            }
            drop(guard);
            if overflowed {
                continue;
            }
            pages.sort_unstable();
            return Ok(pages);
        }
    }

    /// Rechecks a sorted snapshot without allocating. Callers hold both the
    /// mapping-layout guard and `io_lock`; mmap faults are excluded by the
    /// mapping-update publication barrier.
    fn cached_page_set_matches(&self, start_page: u64, end_page: u64, expected: &[u32]) -> bool {
        let guard = self.shared.page_cache.lock();
        let mut actual_len = 0;
        for (&page_number, _) in guard.iter() {
            let page = u64::from(page_number);
            if page < start_page || page >= end_page {
                continue;
            }
            actual_len += 1;
            if expected.binary_search(&page_number).is_err() {
                return false;
            }
        }
        actual_len == expected.len()
    }

    fn notify_discarded_pages(&self, mut batch: DetachedPageBatch) -> VfsResult<RetiredPageBatch> {
        while let Some((page_number, page)) = batch.pages.pop() {
            let result = page
                .paddr()
                .map(|paddr| {
                    self.shared.publish_mapping_event(CacheMappingEvent::Evict(
                        self.cache_page_identity(page_number, paddr),
                    ))
                })
                .unwrap_or(CacheMappingResult::Failed);
            let error = match result {
                CacheMappingResult::Retired => {
                    batch.retired.push((page_number, page));
                    continue;
                }
                CacheMappingResult::Busy | CacheMappingResult::Quarantined => {
                    VfsError::ResourceBusy
                }
                CacheMappingResult::Protected | CacheMappingResult::Failed => VfsError::BadState,
            };
            batch.pages.push((page_number, page));
            batch.restore(self);
            return Err(error);
        }
        Ok(batch.into_retired())
    }
}
