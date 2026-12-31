//! File-scoped writeback rounds with lock-external owned I/O batches.

#[cfg(all(feature = "native-block", feature = "vfs"))]
use alloc::sync::Arc;
use alloc::vec::Vec;

use axfs_ng_vfs::{VfsError, VfsResult};

#[cfg(feature = "vfs")]
use super::DIRTY_PAGE_HARD_WATERMARK;
use super::{
    CacheMappingEndpoint, CacheMappingEvent, CacheMappingResult, CachedFileShared,
    DIRTY_PAGE_BACKGROUND_WATERMARK, DIRTY_PAGE_LOW_WATERMARK, PAGE_SIZE,
};

mod batch;
mod pages;

pub(super) struct Pressure {
    over_capacity: bool,
    dirty_count: usize,
}

impl Pressure {
    // Sample only after the mutable page guard has accounted for the new
    // dirty state. No callbacks or writeback are allowed under this lock.
    pub(super) fn snapshot(cache: &super::CachedPages) -> Self {
        Self {
            over_capacity: cache.len() > cache.cap().get(),
            dirty_count: cache.dirty_count(),
        }
    }

    pub(super) fn needs_balance(&self, growing: bool) -> bool {
        // Growth extends bounded retention before publishing a page. The
        // overwrite watermark applies only to writes inside the old length.
        self.over_capacity || (!growing && self.dirty_count >= DIRTY_PAGE_BACKGROUND_WATERMARK)
    }
}

// Decide whether to assist before taking writeback ownership. Only the
// owner samples the current dirty list and reserves selection storage.
enum Balance {
    Capacity,
    Watermark,
}

struct WritebackPage {
    number: u32,
    paddr: usize,
    backing: super::CachedPageBacking,
    generation: u64,
    protected: bool,
}

enum WritebackProtection {
    Required,
    Opportunistic,
}

struct WritebackPages<'a> {
    shared: &'a CachedFileShared,
    file_len: u64,
    pages: Vec<WritebackPage>,
}

impl CachedFileShared {
    pub(super) async fn flush_async(&self, barrier: Option<bool>, periodic: bool) -> VfsResult<()> {
        let _round = self.writeback_lock.reserve().await;
        self.settle_layout().await?;
        #[cfg(feature = "vfs")]
        if barrier.is_none()
            && (self.retired.load(core::sync::atomic::Ordering::Acquire)
                || self.is_unlinked()
                || self.is_closed_zero_link())
        {
            return Ok(());
        }
        let mut pages = WritebackPages::begin_async(self, None).await?;
        pages.protect(if periodic {
            WritebackProtection::Opportunistic
        } else {
            WritebackProtection::Required
        })?;
        pages.write_async().await?;
        drop(pages);
        if let Some(data_only) = barrier {
            self.backing()?.inner().sync_async(data_only).await?;
        }
        Ok(())
    }

    // Direct transfers and range edits require visibility of prior writes.
    // The caller owns writeback admission. Only an explicit sync requires
    // a durability barrier after the selected data reaches the backing file.
    pub(super) fn write_range_locked(&self, selected: &[u32]) -> VfsResult<()> {
        let mut pages = WritebackPages::begin(self, Some(selected))?;
        pages.protect(WritebackProtection::Required)?;
        pages.write_back()
    }

    pub(super) async fn write_range_locked_async(&self, selected: &[u32]) -> VfsResult<()> {
        let mut pages = WritebackPages::begin_async(self, Some(selected)).await?;
        pages.protect(WritebackProtection::Required)?;
        pages.write_async().await
    }

    pub(super) async fn balance_async(&self, pressure: Pressure) -> VfsResult<()> {
        let Some(target) = self.balance_target(&pressure) else {
            return Ok(());
        };
        let Some(_round) = self.writeback_lock.try_reserve() else {
            return Ok(());
        };
        let selected = self.oldest_dirty_pages(target)?;
        let mut round = WritebackPages::begin_async(self, Some(&selected)).await?;
        round.protect(WritebackProtection::Required)?;
        round.write_async().await?;
        drop(round);
        if pressure.over_capacity {
            self.trim_capacity();
        }
        Ok(())
    }

    /// Publish a stable page before a possible writeback. Below both
    /// thresholds a multi-page writer can retain its I/O admission.
    pub(super) fn balance_dirty_pages(
        &self,
        pressure: Pressure,
        update: &mut super::update::CacheUpdateGuard<'_>,
    ) -> VfsResult<()> {
        update.without_io(|| self.balance_sync(pressure))
    }

    pub(super) fn balance_sync(&self, pressure: Pressure) -> VfsResult<()> {
        let Some(target) = self.balance_target(&pressure) else {
            return Ok(());
        };
        // Buffered redirty can occur inside an explicit round's backing call.
        // It must never recursively wait for that same writeback owner.
        let Some(_writeback) = self.writeback_lock.try_lock() else {
            return Ok(());
        };
        let selected = self.oldest_dirty_pages(target)?;
        let mut round = WritebackPages::begin(self, Some(&selected))?;
        round.protect(WritebackProtection::Required)?;
        round.write_back()?;
        drop(round);
        if pressure.over_capacity {
            self.trim_capacity();
        }
        Ok(())
    }

    fn balance_target(&self, pressure: &Pressure) -> Option<Balance> {
        let dirty = pressure.dirty_count;
        let assist = dirty >= DIRTY_PAGE_BACKGROUND_WATERMARK;
        #[cfg(feature = "vfs")]
        let assist = assist && {
            // The worker clears the request when it takes this file, before
            // starting I/O. Redirty during that round can request another.
            let pending = !self.request_background_writeback();
            if pending || super::writeback_worker::request_background_writeback() {
                dirty >= DIRTY_PAGE_HARD_WATERMARK
            } else {
                self.take_background_writeback_request();
                true
            }
        };
        if (!assist && !pressure.over_capacity) || self.has_mapping_endpoint() {
            return None;
        }
        Some(if assist {
            Balance::Watermark
        } else {
            Balance::Capacity
        })
    }

    fn trim_capacity(&self) {
        loop {
            let retired = {
                let mut cache = self.page_cache.lock();
                if cache.len() <= cache.cap().get() {
                    break;
                }
                self.detach_clean_capacity_victim(&mut cache)
            };
            if retired.is_none() {
                break;
            }
            drop(retired);
        }
    }

    #[cfg(test)]
    pub(super) fn dirty_page_count(&self) -> usize {
        self.page_cache.lock().dirty_count()
    }

    fn oldest_dirty_pages(&self, target: Balance) -> VfsResult<Vec<u32>> {
        // This is only a selection hint. The round revalidates dirtiness
        // and pins frames under I/O exclusion before dispatch.
        let mut selected = Vec::new();
        loop {
            let cache = self.page_cache.lock();
            let dirty = cache.dirty_count();
            let count = match target {
                Balance::Watermark if dirty >= DIRTY_PAGE_BACKGROUND_WATERMARK => {
                    dirty - DIRTY_PAGE_LOW_WATERMARK
                }
                Balance::Capacity if cache.len() > cache.cap().get() => dirty.min(1),
                _ => 0,
            };
            if count == 0 {
                return Ok(selected);
            }
            if count > selected.capacity() {
                drop(cache);
                selected
                    .try_reserve_exact(count)
                    .map_err(|_| VfsError::NoMemory)?;
                continue;
            }

            // New writes promote their pages. For sparse dirty sets, skip
            // the newest dirty pages and stop at the last dirty page. This
            // avoids traversing a long clean tail on every writeback pass.
            let numbers = cache
                .iter()
                .filter_map(|(&number, page)| page.dirty.then_some(number));
            if cache.len() - dirty < dirty - count {
                selected.extend(numbers.rev().take(count));
            } else {
                selected.extend(numbers.skip(dirty - count).take(count));
            }
            drop(cache);
            // Dispatch in file order without allocating a second list.
            selected.sort_unstable();
            return Ok(selected);
        }
    }

    #[cfg(feature = "vfs")]
    pub(super) fn writeback_dirty_for_background(&self) -> VfsResult<()> {
        let _writeback = self.writeback_lock.lock()?;
        self.settle_layout_sync()?;
        let selected = self.oldest_dirty_pages(Balance::Watermark)?;
        if selected.is_empty() {
            return Ok(());
        }
        self.writeback_registered_pages(Some(&selected), WritebackProtection::Opportunistic)
    }

    #[cfg(any(feature = "vfs", feature = "native-block"))]
    pub(super) fn writeback_dirty_for_periodic(&self) -> VfsResult<()> {
        let _writeback = self.writeback_lock.lock()?;
        self.settle_layout_sync()?;
        self.writeback_registered_pages(None, WritebackProtection::Opportunistic)
    }

    #[cfg(any(feature = "vfs", feature = "native-block"))]
    pub(super) fn writeback_dirty_for_global_sync(&self) -> VfsResult<()> {
        let _writeback = self.writeback_lock.lock()?;
        self.settle_layout_sync()?;
        self.writeback_registered_pages(None, WritebackProtection::Required)
    }

    #[cfg(any(feature = "vfs", feature = "native-block"))]
    fn writeback_registered_pages(
        &self,
        requested: Option<&[u32]>,
        protection: WritebackProtection,
    ) -> VfsResult<()> {
        #[cfg(feature = "vfs")]
        if self.retired.load(core::sync::atomic::Ordering::Acquire)
            || self.unlinked.load(core::sync::atomic::Ordering::Acquire)
            || self.is_closed_zero_link()
        {
            return Ok(());
        }
        let mut round = WritebackPages::begin(self, requested)?;
        round.protect(protection)?;
        round.write_back()
    }

    pub(super) fn writeback(&self) -> VfsResult<Vec<u32>> {
        let _writeback = self.writeback_lock.lock()?;
        self.settle_layout_sync()?;
        let mut round = WritebackPages::begin(self, None)?;
        let numbers = round.numbers()?;
        round.protect(WritebackProtection::Required)?;
        round.write_back()?;
        drop(round);
        self.backing()?.sync(false)?;
        Ok(numbers)
    }

    pub(super) fn writeback_pages(&self, pns: &[u32]) -> VfsResult<()> {
        let _writeback = self.writeback_lock.lock()?;
        self.settle_layout_sync()?;
        self.write_range_locked(pns)?;
        self.backing()?.sync(false)
    }

    pub(super) fn sync(&self, data_only: bool) -> VfsResult<()> {
        let _writeback = self.writeback_lock.lock()?;
        self.settle_layout_sync()?;
        let mut round = WritebackPages::begin(self, None)?;
        round.protect(WritebackProtection::Required)?;
        round.write_back()?;
        drop(round);
        self.backing()?.sync(data_only)
    }

    #[cfg(all(feature = "native-block", feature = "vfs"))]
    pub(super) fn retire_from_writeback_registry(self: &Arc<Self>) -> VfsResult<()> {
        #[cfg(test)]
        self.notify_retirement_lock_attempt();
        let _writeback = self.writeback_lock.lock()?;
        self.settle_layout_sync()?;
        if self.is_closed_zero_link() {
            super::reclaim::reclaim_closed_zero_link(self);
            return Ok(());
        }
        {
            let _io = self.io_lock.lock();
            self.retired
                .store(true, core::sync::atomic::Ordering::Release);
        }
        let result = (|| {
            let mut round = WritebackPages::begin(self, None)?;
            round.protect(WritebackProtection::Required)?;
            round.write_back()
        })();
        if let Err(error) = result {
            let _io = self.io_lock.lock();
            self.retired
                .store(false, core::sync::atomic::Ordering::Release);
            return Err(error);
        }
        if self.is_closed_zero_link() {
            super::reclaim::reclaim_closed_zero_link(self);
        } else {
            super::reclaim::release_cached_file(self);
        }
        Ok(())
    }

    pub(super) fn protect_dirty_pages_before_writeback(&self, pns: &[u32]) -> VfsResult<()> {
        for &pn in pns {
            let paddr = self
                .page_cache
                .lock()
                .peek_mut(&pn)
                .map(|page| page.paddr())
                .transpose()?;
            if let Some(paddr) = paddr
                && let Some(endpoint) = self.mapping_endpoint()
            {
                self.protect_frame(endpoint.as_ref(), pn, paddr)?;
            }
        }
        Ok(())
    }

    fn protect_frame(
        &self,
        endpoint: &dyn CacheMappingEndpoint,
        pn: u32,
        paddr: usize,
    ) -> VfsResult<()> {
        let id = self.cache_page_identity(pn, paddr);
        match endpoint.publish(CacheMappingEvent::WritebackProtect(id)) {
            CacheMappingResult::Protected => Ok(()),
            CacheMappingResult::Busy | CacheMappingResult::Quarantined => {
                Err(VfsError::ResourceBusy)
            }
            CacheMappingResult::Retired | CacheMappingResult::Failed => Err(VfsError::BadState),
        }
    }
}
