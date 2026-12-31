//! Allocation, zeroing and shifting share one layout plan. A disk-backed
//! operation may outlive its waiter. Resident storage can commit in place.

use core::ops::Range;

use axfs_ng_vfs::{CachedWriteGuard, FileRangeOperation, PreallocationMode, VfsError, VfsResult};

use super::{CacheIo, MappingBarrier, PAGE_SIZE, PendingLayout, RetiredPageBatch};

impl CacheIo {
    /// Reserves backing storage and keeps the cached length coherent.
    pub fn preallocate(&self, offset: u64, len: u64, mode: PreallocationMode) -> VfsResult<()> {
        self.operate_range(offset, len, FileRangeOperation::Allocate(mode))
    }

    /// Reserves backing storage and publishes any new EOF asynchronously.
    pub async fn preallocate_async(
        &self,
        offset: u64,
        len: u64,
        mode: PreallocationMode,
    ) -> VfsResult<()> {
        self.operate_range_async(offset, len, FileRangeOperation::Allocate(mode))
            .await
    }

    /// Retires aliases before allowing the backing file to change layout.
    pub fn operate_range(
        &self,
        offset: u64,
        len: u64,
        operation: FileRangeOperation,
    ) -> VfsResult<()> {
        let _write = CachedWriteGuard::acquire(self.file.filesystem())?;
        let _layout = self.shared.mapping_layout_lock.lock()?;
        let _round = self.shared.writeback_lock.lock()?;
        self.shared.settle_layout_sync()?;
        let plan = RangeEdit::new(self, offset, len, operation)?;
        let barrier = MappingBarrier::change(&self.shared, &self.shared.io_lock.lock())?;
        if self.in_memory() {
            return self.edit_resident(plan, offset, len);
        }
        let retired = plan
            .pages
            .as_ref()
            .map(|pages| self.retire_range(pages.start, pages.end))
            .transpose()?;
        let target = plan.submit(barrier, retired);
        let result = self.file.operate_range(offset, len, operation);
        self.complete_layout(target, result)
    }

    /// A cancelled operation leaves the same publication state as truncation.
    pub async fn operate_range_async(
        &self,
        offset: u64,
        len: u64,
        operation: FileRangeOperation,
    ) -> VfsResult<()> {
        if self.in_memory() {
            return self.operate_range(offset, len, operation);
        }
        let _write = CachedWriteGuard::acquire(self.file.filesystem())?;
        let _layout = self.shared.mapping_layout_lock.reserve().await;
        let _round = self.shared.writeback_lock.reserve().await;
        self.shared.settle_layout().await?;
        let plan = RangeEdit::new(self, offset, len, operation)?;
        let barrier =
            MappingBarrier::change(&self.shared, &self.shared.io_lock.lock_async().await)?;
        let retired = match &plan.pages {
            Some(pages) => Some(self.retire_range_async(pages.start, pages.end).await?),
            None => None,
        };
        let target = plan.submit(barrier, retired);
        let result = self
            .file
            .inner()
            .operate_range_async(offset, len, operation)
            .await;
        self.complete_layout_async(target, result).await
    }

    // Resident pages are the file. Keep mapped frames and zero just the
    // covered bytes after protecting writable mappings and charging growth.
    fn edit_resident(&self, plan: RangeEdit, offset: u64, len: u64) -> VfsResult<()> {
        let pages = plan
            .pages
            .map(|pages| self.cached_pages_in(pages.start, pages.end))
            .transpose()?
            .unwrap_or_default();
        self.shared.protect_dirty_pages_before_writeback(&pages)?;
        let _io = self.shared.io_lock.lock();
        if plan.target > self.shared.len() {
            self.resize_backing(plan.target)?;
        }
        let end = (offset + len).min(plan.target);
        let mut guard = self.shared.page_cache.lock();
        for pn in pages {
            let Some(mut page) = guard.get_mut(&pn) else {
                continue;
            };
            let start = u64::from(pn) * PAGE_SIZE as u64;
            let from = offset.saturating_sub(start) as usize;
            let to = (end - start).min(PAGE_SIZE as u64) as usize;
            if from < to {
                page.data()[from..to].fill(0);
                page.dirty = false;
                page.dirty_generation = page.dirty_generation.wrapping_add(1);
            }
        }
        drop(guard);
        self.shared.update_len_max(plan.target);
        if let Some(epoch) = plan.epoch {
            self.shared.publish_mapping_epoch(epoch);
        }
        Ok(())
    }
}

struct RangeEdit {
    target: u64,
    epoch: Option<u64>,
    pages: Option<Range<u64>>,
    shifts_tail: bool,
}

impl RangeEdit {
    // Validate the entire operation before protecting or evicting any page.
    fn new(
        file: &CacheIo,
        offset: u64,
        len: u64,
        operation: FileRangeOperation,
    ) -> VfsResult<Self> {
        use FileRangeOperation::*;
        use PreallocationMode::*;
        file.shared.ensure_writeback_owner_active()?;
        let old = file.shared.len();
        let end = offset.checked_add(len).ok_or(VfsError::FileTooLarge)?;
        if file.in_memory() && matches!(operation, Allocate(KeepSize) | CollapseRange | InsertRange)
        {
            return Err(VfsError::OperationNotSupported);
        }
        let target = match operation {
            CollapseRange if len != 0 && end < old => old - len,
            InsertRange if len != 0 && offset < old => {
                old.checked_add(len).ok_or(VfsError::FileTooLarge)?
            }
            CollapseRange | InsertRange => return Err(VfsError::InvalidInput),
            Allocate(ExtendSize) | ZeroRange(ExtendSize) => end.max(old),
            _ => old,
        };
        let shifts_tail = matches!(operation, CollapseRange | InsertRange);
        let pages = if matches!(operation, Allocate(_)) {
            None
        } else {
            let last = if shifts_tail {
                u64::MAX
            } else {
                end.min(target).div_ceil(PAGE_SIZE as u64)
            };
            Some(offset / PAGE_SIZE as u64..last)
        };
        let epoch = (pages.is_some() || old != target)
            .then(|| file.shared.prepare_mapping_epoch())
            .transpose()?;
        Ok(Self {
            target,
            epoch,
            pages,
            shifts_tail,
        })
    }

    // Only a shift can use unchanged EOF to prove that retired frames
    // still contain the right bytes. For other edits refetch on next use.
    fn submit(self, barrier: MappingBarrier<'_>, retired: Option<RetiredPageBatch>) -> u64 {
        let shifted = if self.shifts_tail {
            retired
        } else {
            if let Some(frames) = retired {
                frames.retire_invalidated();
            }
            None
        };
        barrier.transfer(PendingLayout::Range {
            target: self.target,
            epoch: self.epoch,
            shifted,
        });
        self.target
    }
}
