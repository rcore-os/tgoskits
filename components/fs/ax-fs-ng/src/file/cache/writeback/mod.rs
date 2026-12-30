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

struct WritebackPage {
    number: u32,
    paddr: usize,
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
        self.settle_resize().await?;
        #[cfg(feature = "vfs")]
        if barrier.is_none()
            && (self.retired.load(core::sync::atomic::Ordering::Acquire)
                || self.is_unlinked()
                || self.is_closed_zero_link())
        {
            return Ok(());
        }
        let mut pages = WritebackPages::begin_locked(self, None, self.io_lock.lock_async().await)?;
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

    pub(super) async fn balance_async(&self, pressure: Pressure) -> VfsResult<()> {
        let Some(selected) = self.balance_target(&pressure)? else {
            return Ok(());
        };
        let Some(_round) = self.writeback_lock.try_reserve() else {
            return Ok(());
        };
        let mut round =
            WritebackPages::begin_locked(self, Some(&selected), self.io_lock.lock_async().await)?;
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

    fn balance_sync(&self, pressure: Pressure) -> VfsResult<()> {
        let Some(selected) = self.balance_target(&pressure)? else {
            return Ok(());
        };
        // Buffered redirty can occur inside an explicit round's backing call.
        // It must never recursively wait for that same writeback owner.
        let Some(_writeback) = self.writeback_lock.try_lock() else {
            return Ok(());
        };
        let mut round = WritebackPages::begin(self, Some(&selected))?;
        round.protect(WritebackProtection::Required)?;
        round.write_back()?;
        drop(round);
        if pressure.over_capacity {
            self.trim_capacity();
        }
        Ok(())
    }

    fn balance_target(&self, pressure: &Pressure) -> VfsResult<Option<Vec<u32>>> {
        let dirty_count = pressure.dirty_count;
        let flush_to_low_watermark = dirty_count >= DIRTY_PAGE_BACKGROUND_WATERMARK;
        #[cfg(feature = "vfs")]
        let flush_to_low_watermark = if flush_to_low_watermark {
            self.request_background_writeback();
            if super::writeback_worker::request_background_writeback() {
                dirty_count >= DIRTY_PAGE_HARD_WATERMARK
            } else {
                self.take_background_writeback_request();
                true
            }
        } else {
            false
        };
        if (!pressure.over_capacity && !flush_to_low_watermark) || self.has_mapping_endpoint() {
            return Ok(None);
        }
        let count = if flush_to_low_watermark {
            dirty_count.saturating_sub(DIRTY_PAGE_LOW_WATERMARK)
        } else {
            1
        };
        self.oldest_dirty_pages(count).map(Some)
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

    #[cfg(any(test, feature = "vfs"))]
    pub(super) fn dirty_page_count(&self) -> usize {
        self.page_cache.lock().dirty_count()
    }

    fn oldest_dirty_pages(&self, count: usize) -> VfsResult<Vec<u32>> {
        // This is only a selection hint. The round revalidates dirtiness
        // and pins frames under I/O exclusion before dispatch.
        let mut selected = Vec::new();
        selected
            .try_reserve_exact(count)
            .map_err(|_| VfsError::NoMemory)?;
        selected.extend(
            self.page_cache
                .lock()
                .iter()
                .rev()
                .filter_map(|(&number, page)| page.dirty.then_some(number))
                .take(count),
        );
        Ok(selected)
    }

    #[cfg(feature = "vfs")]
    pub(super) fn writeback_dirty_for_background(&self) -> VfsResult<()> {
        let _writeback = self.writeback_lock.lock()?;
        self.settle_resize_sync()?;
        let count = self.dirty_page_count();
        if count < DIRTY_PAGE_BACKGROUND_WATERMARK {
            return Ok(());
        }
        let selected = self.oldest_dirty_pages(count - DIRTY_PAGE_LOW_WATERMARK)?;
        self.writeback_registered_pages(Some(&selected), WritebackProtection::Opportunistic)
    }

    #[cfg(any(feature = "vfs", feature = "native-block"))]
    pub(super) fn writeback_dirty_for_periodic(&self) -> VfsResult<()> {
        let _writeback = self.writeback_lock.lock()?;
        self.settle_resize_sync()?;
        self.writeback_registered_pages(None, WritebackProtection::Opportunistic)
    }

    #[cfg(any(feature = "vfs", feature = "native-block"))]
    pub(super) fn writeback_dirty_for_global_sync(&self) -> VfsResult<()> {
        let _writeback = self.writeback_lock.lock()?;
        self.settle_resize_sync()?;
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
        self.settle_resize_sync()?;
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
        self.settle_resize_sync()?;
        let mut round = WritebackPages::begin(self, Some(pns))?;
        round.protect(WritebackProtection::Required)?;
        round.write_back()?;
        drop(round);
        self.backing()?.sync(false)
    }

    pub(super) fn sync(&self, data_only: bool) -> VfsResult<()> {
        let _writeback = self.writeback_lock.lock()?;
        self.settle_resize_sync()?;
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
        self.settle_resize_sync()?;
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
