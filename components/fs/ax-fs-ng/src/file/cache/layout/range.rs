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
        if self.in_memory() {
            let _barrier = MappingBarrier::change(&self.shared, &self.shared.io_lock.lock())?;
            return self.edit_resident(plan);
        }
        let target = self.begin_range(plan)?;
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
        let target = self.begin_range_async(plan).await?;
        let result = self
            .file
            .inner()
            .operate_range_async(offset, len, operation)
            .await;
        self.complete_layout_async(target, result).await
    }

    // The caller holds layout and writeback admission. Flush the old
    // prefix at the old EOF and retire its mappings before exposing a gap.
    pub(super) fn begin_range(&self, plan: RangeEdit) -> VfsResult<u64> {
        let barrier = MappingBarrier::change(&self.shared, &self.shared.io_lock.lock())?;
        let retired = plan
            .pages()
            .map(|pages| self.retire_range(pages.start, pages.end))
            .transpose()?;
        Ok(plan.submit(barrier, retired))
    }

    pub(super) async fn begin_range_async(&self, plan: RangeEdit) -> VfsResult<u64> {
        let barrier =
            MappingBarrier::change(&self.shared, &self.shared.io_lock.lock_async().await)?;
        let retired = match plan.pages() {
            Some(pages) => Some(self.retire_range_async(pages.start, pages.end).await?),
            None => None,
        };
        Ok(plan.submit(barrier, retired))
    }

    // Resident pages are the file. Keep mapped frames and zero just the
    // covered bytes after protecting writable mappings and charging growth.
    fn edit_resident(&self, plan: RangeEdit) -> VfsResult<()> {
        let pages = plan
            .pages()
            .map(|pages| self.cached_pages_in(pages.start, pages.end))
            .transpose()?
            .unwrap_or_default();
        self.shared.protect_dirty_pages_before_writeback(&pages)?;
        let _io = self.shared.io_lock.lock();
        if plan.target > self.shared.len() {
            self.resize_backing(plan.target)?;
        }
        let bytes = plan.affected;
        let mut guard = self.shared.page_cache.lock();
        for pn in pages {
            let Some(mut page) = guard.get_mut(&pn) else {
                continue;
            };
            let start = u64::from(pn) * PAGE_SIZE as u64;
            let from = bytes.start.saturating_sub(start) as usize;
            let to = (bytes.end - start).min(PAGE_SIZE as u64) as usize;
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

pub(super) struct RangeEdit {
    target: u64,
    epoch: Option<u64>,
    affected: Range<u64>,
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
        use PreallocationMode::KeepSize;
        file.shared.ensure_writeback_owner_active()?;
        let old = file.shared.len();
        let end = offset.checked_add(len).ok_or(VfsError::FileTooLarge)?;
        file.check_len(end)?;
        if file.in_memory() && matches!(operation, Allocate(KeepSize) | CollapseRange | InsertRange)
        {
            return Err(VfsError::OperationNotSupported);
        }
        let plan = file.file.plan_range(old, offset..end, operation)?;
        file.check_len(plan.size)?;
        Self::plan(
            file,
            old,
            plan.size,
            plan.affected,
            matches!(operation, CollapseRange | InsertRange),
        )
    }

    pub(super) fn write(
        file: &CacheIo,
        offset: Option<u64>,
        len: usize,
    ) -> VfsResult<(Self, usize)> {
        file.shared.ensure_writeback_owner_active()?;
        let old = file.shared.len();
        let start = offset.unwrap_or(old);
        let count = file.write_prefix(start, len)?;
        let end = start + count as u64;
        // A mapped store past a partial EOF must not become visible if the
        // direct write starts on a later page. Retire the sparse gap too.
        let plan = Self::plan(file, old, end.max(old), start.min(old)..end, false)?;
        Ok((plan, count))
    }

    fn plan(
        file: &CacheIo,
        old: u64,
        target: u64,
        affected: Range<u64>,
        shifts_tail: bool,
    ) -> VfsResult<Self> {
        let epoch = (!affected.is_empty() || old != target)
            .then(|| file.shared.prepare_mapping_epoch())
            .transpose()?;
        Ok(Self {
            target,
            epoch,
            affected,
            shifts_tail,
        })
    }

    fn pages(&self) -> Option<Range<u64>> {
        if self.affected.is_empty() {
            return None;
        }
        let end = if self.shifts_tail {
            u64::MAX
        } else {
            self.affected.end.div_ceil(PAGE_SIZE as u64)
        };
        Some(self.affected.start / PAGE_SIZE as u64..end)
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
