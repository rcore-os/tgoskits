//! Direct data transfers still share the inode's layout with buffered opens.
//! Flush dirty aliases before reading. Before writing, also retire overlapping
//! mappings so neither an old fill nor a later writeback can restore old data.

use core::sync::atomic::Ordering;

use axfs_ng_vfs::{CachedWriteGuard, VfsResult};

use super::{CacheIo, PAGE_SIZE, range::RangeEdit};

impl CacheIo {
    pub(crate) fn read_direct(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let epoch = self.mapping_epoch();
        let read = self.read_backing(buf, offset)?;
        if self.read_layout_current(epoch) {
            return Ok(read);
        }
        let _layout = self.shared.mapping_layout_lock.lock()?;
        self.read_backing(buf, offset)
    }

    pub(crate) async fn read_direct_async(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let epoch = self.mapping_epoch();
        let read = self.read_backing_async(buf, offset).await?;
        if self.read_layout_current(epoch) {
            return Ok(read);
        }
        let _layout = self.shared.mapping_layout_lock.reserve().await;
        self.read_backing_async(buf, offset).await
    }

    // The backing inode can grow between the dirty-page check and the
    // device read. Retry once under layout admission on a conflict. Clean
    // readers on a stable inode never serialize with one another.
    fn read_layout_current(&self, epoch: u64) -> bool {
        !self
            .shared
            .mapping_update_in_progress
            .load(Ordering::Acquire)
            && self.mapping_epoch() == epoch
    }

    fn read_backing(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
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

    async fn read_backing_async(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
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
        let (plan, count) = RangeEdit::write(self, offset, buf.len())?;
        self.begin_range(plan)?;
        let buf = &buf[..count];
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
        let (plan, count) = RangeEdit::write(self, offset, buf.len())?;
        self.begin_range_async(plan).await?;
        let buf = &buf[..count];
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
