//! Stable cache-hit reads while another page is being loaded from storage.

use core::{io::BorrowedCursor, ops::Range, sync::atomic::Ordering};

use super::{CachedFileShared, admission::IoGuard, index::ReadBatch};

/// Keeps tentative content changes hidden until commit or rollback completes.
pub(super) struct CacheUpdateGuard<'a> {
    shared: &'a CachedFileShared,
    io: Option<IoGuard<'a>>,
}

#[cfg(axtest)]
impl super::CacheIo {
    /// Holds the same update exclusion as a cached overwrite while a kernel
    /// test attempts to publish an already prepared file mapping.
    pub fn hold_update_for_test(&self) -> impl Drop + '_ {
        self.shared.lock_for_update()
    }
}

impl CacheUpdateGuard<'_> {
    /// Publishes completed bytes before a potentially blocking writeback step.
    /// The caller retains mapping-layout serialization throughout this phase.
    pub(super) fn without_io<R>(&mut self, operation: impl FnOnce() -> R) -> R {
        self.shared.updating.store(false, Ordering::Release);
        drop(self.io.take());
        let result = operation();
        self.io = Some(self.shared.io_lock.lock());
        self.shared.pending_fills.invalidate();
        self.shared.updating.store(true, Ordering::Release);
        result
    }
}

impl CachedFileShared {
    pub(super) fn lock_for_update(&self) -> CacheUpdateGuard<'_> {
        self.start_update(self.io_lock.lock())
    }

    pub(super) async fn update_async(&self) -> CacheUpdateGuard<'_> {
        self.start_update(self.io_lock.lock_async().await)
    }

    fn start_update<'a>(&'a self, io: IoGuard<'a>) -> CacheUpdateGuard<'a> {
        self.pending_fills.invalidate();
        // Only this lock's owner can publish or clear the update state. Every
        // content mutation subsequently takes page_cache, in that order.
        self.updating.store(true, Ordering::Release);
        CacheUpdateGuard {
            shared: self,
            io: Some(io),
        }
    }

    /// Copies only into resident kernel storage, never an arbitrary Writer.
    pub(super) fn try_copy_cached_page(
        &self,
        batch: &mut ReadBatch,
        page_number: u32,
        source: Range<usize>,
        mut dst: BorrowedCursor<'_, u8>,
    ) -> Option<usize> {
        if let Some(candidate) = batch.candidate(&self.page_cache, page_number)
            && let Some(count) = candidate.frame.copy_cached(
                source.start,
                || {
                    self.page_cache
                        .confirm_read(&candidate, || self.readable_end(page_number, source.end))
                },
                &mut dst,
            )
        {
            return Some(count);
        }

        // Drop the frame lock before waiting for an editor. A changing index
        // is not a cache miss and must not force a wait on unrelated file I/O.
        batch.clear();
        let mut cache = self.page_cache.lock();
        batch.over_target = cache.len() > cache.cap().get();
        let end = self.readable_end(page_number, source.end)?;
        if end <= source.start {
            return Some(0);
        }
        let mut page = cache.get_mut(&page_number)?;
        page.data()
            .copy_range(source.start..end, |chunk| dst.append(chunk));
        Some(end - source.start)
    }

    fn readable_end(&self, page_number: u32, end: usize) -> Option<usize> {
        if self.updating.load(Ordering::Acquire)
            || self.mapping_update_in_progress.load(Ordering::Acquire)
        {
            return None;
        }
        let remaining = self
            .len()
            .saturating_sub(u64::from(page_number) * super::PAGE_SIZE as u64);
        Some(end.min(usize::try_from(remaining).unwrap_or(usize::MAX)))
    }
}

impl Drop for CacheUpdateGuard<'_> {
    fn drop(&mut self) {
        // Publish stable bytes before dropping io, including all error paths.
        self.shared.updating.store(false, Ordering::Release);
    }
}
