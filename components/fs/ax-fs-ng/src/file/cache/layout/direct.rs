//! Direct data transfers still share the inode's layout with buffered opens.
//! Flush dirty aliases before reading. Before writing, also retire overlapping
//! mappings so neither an old fill nor a later writeback can restore old data.

use axfs_ng_vfs::{CachedWriteGuard, VfsError, VfsResult};

use super::{CacheIo, MappingBarrier, PAGE_SIZE, PendingLayout};

impl CacheIo {
    pub(crate) fn read_direct(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.shared.recover_layout_sync()?;
        if self.has_dirty_alias(offset, buf.len()) {
            let _round = self.shared.writeback_lock.lock()?;
            self.shared.settle_layout_sync()?;
            let (first, end) = page_range(offset, buf.len());
            let pages = self.cached_pages_in(first, end)?;
            self.shared.write_range_locked(&pages)?;
        }
        self.file.read_at(buf, offset)
    }

    pub(crate) async fn read_direct_async(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.recover_layout().await?;
        if self.has_dirty_alias(offset, buf.len()) {
            let _round = self.shared.writeback_lock.reserve().await;
            self.shared.settle_layout().await?;
            let (first, end) = page_range(offset, buf.len());
            let pages = self.cached_pages_in(first, end)?;
            self.shared.write_range_locked_async(&pages).await?;
        }
        self.file.inner().read_at_async(buf, offset).await
    }

    pub(crate) fn write_direct(&self, buf: &[u8], offset: Option<u64>) -> VfsResult<(usize, u64)> {
        let _write = CachedWriteGuard::acquire(self.file.filesystem())?;
        let _layout = self.shared.mapping_layout_lock.lock()?;
        let _round = self.shared.writeback_lock.lock()?;
        self.shared.settle_layout_sync()?;
        if buf.is_empty() {
            return Ok((0, offset.unwrap_or_else(|| self.shared.len())));
        }
        let plan = DirectWrite::new(self, offset, buf.len())?;
        let io = self.shared.io_lock.lock();
        let barrier = MappingBarrier::change(&self.shared, &io)?;
        drop(io);
        let (first, end) = page_range(plan.start, buf.len());
        self.retire_range(first, end)?.retire_invalidated();
        barrier.transfer(plan.change);
        let result = match offset {
            Some(at) => self
                .file
                .write_at(buf, at)
                .map(|n| (n, at.saturating_add(n as u64))),
            None => self.file.inner().append(buf),
        };
        match result {
            Ok(done) => self.publish_direct(done),
            Err(error) => {
                self.shared.settle_layout_sync()?;
                Err(error)
            }
        }
    }

    pub(crate) async fn write_direct_async(
        &self,
        buf: &[u8],
        offset: Option<u64>,
    ) -> VfsResult<(usize, u64)> {
        let _write = CachedWriteGuard::acquire(self.file.filesystem())?;
        let _layout = self.shared.mapping_layout_lock.reserve().await;
        let _round = self.shared.writeback_lock.reserve().await;
        self.shared.settle_layout().await?;
        if buf.is_empty() {
            return Ok((0, offset.unwrap_or_else(|| self.shared.len())));
        }
        let plan = DirectWrite::new(self, offset, buf.len())?;
        let io = self.shared.io_lock.lock_async().await;
        let barrier = MappingBarrier::change(&self.shared, &io)?;
        drop(io);
        let (first, end) = page_range(plan.start, buf.len());
        self.retire_range_async(first, end)
            .await?
            .retire_invalidated();
        // The backing write can finish after this future is dropped. Keep
        // the mapping closed until settle_layout observes its real EOF.
        barrier.transfer(plan.change);
        let file = self.file.inner();
        let result = match offset {
            Some(at) => file
                .write_at_async(buf, at)
                .await
                .map(|n| (n, at.saturating_add(n as u64))),
            None => file.append_async(buf).await,
        };
        match result {
            Ok(done) => self.publish_direct(done),
            Err(error) => {
                self.shared.settle_layout().await?;
                Err(error)
            }
        }
    }

    fn has_dirty_alias(&self, offset: u64, len: usize) -> bool {
        let (first, end) = page_range(offset, len);
        let pages = self.shared.page_cache.lock();
        pages.dirty_count() != 0
            && pages
                .iter()
                .any(|(&pn, page)| page.dirty && (first..end).contains(&u64::from(pn)))
    }

    fn publish_direct(&self, (n, end): (usize, u64)) -> VfsResult<(usize, u64)> {
        let old = self.shared.len();
        self.shared
            .finish_layout(if n == 0 { old } else { old.max(end) })?;
        Ok((n, end))
    }
}

fn page_range(offset: u64, len: usize) -> (u64, u64) {
    let page = PAGE_SIZE as u64;
    (
        offset / page,
        offset.saturating_add(len as u64).div_ceil(page),
    )
}

struct DirectWrite {
    start: u64,
    change: PendingLayout,
}

impl DirectWrite {
    // Append chooses its offset after admission, before retiring any page.
    fn new(cache: &CacheIo, offset: Option<u64>, len: usize) -> VfsResult<Self> {
        cache.shared.ensure_writeback_owner_active()?;
        let old = cache.shared.len();
        let start = offset.unwrap_or(old);
        let end = start
            .checked_add(len as u64)
            .ok_or(VfsError::FileTooLarge)?;
        let epoch = cache.shared.prepare_mapping_epoch()?;
        Ok(Self {
            start,
            change: PendingLayout::Range {
                target: old.max(end),
                epoch: Some(epoch),
                shifted: None,
            },
        })
    }
}
