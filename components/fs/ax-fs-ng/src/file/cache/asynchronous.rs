//! Slice I/O over the same inode, frames and dirty generations as sync I/O.

use core::io::BorrowedBuf;

use axfs_ng_vfs::{CachedWriteGuard, VfsError, VfsResult, WritebackPolicy};

use super::{CacheIo, Ordering, PAGE_SIZE, index::ReadBatch};

impl CacheIo {
    pub(super) async fn recover_resize(&self) -> VfsResult<()> {
        if self.shared.resize_pending.load(Ordering::Acquire) {
            let _round = self.shared.writeback_lock.reserve().await;
            self.shared.settle_resize().await?;
        }
        Ok(())
    }

    pub(crate) async fn read_at_async(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.recover_resize().await?;
        let end = offset.saturating_add(buf.len() as u64).min(self.len());
        if offset >= end {
            return Ok(0);
        }
        let window = if self.in_memory() {
            1
        } else {
            self.read_stream.lock().ahead.plan(offset, end).window_pages
        };
        let mut batch = ReadBatch::new(end);
        let mut done = 0;
        while offset + (done as u64) < end {
            let at = offset + done as u64;
            let pn = u32::try_from(at / PAGE_SIZE as u64).map_err(|_| VfsError::FileTooLarge)?;
            let start = (at % PAGE_SIZE as u64) as usize;
            let count = (PAGE_SIZE - start).min((end - at) as usize);
            let mut dst = BorrowedBuf::from(&mut buf[done..]);
            if let Some(n) = self.shared.try_copy_cached_page(
                &mut batch,
                pn,
                start..start + count,
                dst.unfilled(),
            ) {
                if n == 0 {
                    break;
                }
                done += n;
                if batch.over_target {
                    self.trim_clean_pages_after_read();
                }
                continue;
            }
            match self.fill_async(pn, window).await {
                Err(VfsError::ResourceBusy)
                    if self
                        .shared
                        .mapping_update_in_progress
                        .load(Ordering::Acquire) =>
                {
                    let _layout = self.shared.mapping_layout_lock.reserve().await;
                    self.recover_resize().await?;
                }
                Err(VfsError::InvalidInput) if self.len() <= at => break,
                result => result?,
            }
        }
        Ok(done)
    }

    pub(crate) async fn write_at_async(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        self.write_async(buf, Some(offset)).await.map(|(n, _)| n)
    }

    pub(crate) async fn append_async(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        self.write_async(buf, None).await
    }

    async fn write_async(&self, buf: &[u8], offset: Option<u64>) -> VfsResult<(usize, u64)> {
        let _write = CachedWriteGuard::acquire(self.file.filesystem())?;
        let layout = self.shared.mapping_layout_lock.reserve().await;
        self.recover_resize().await?;
        self.shared.ensure_writeback_owner_active()?;
        let old = self.len();
        let offset = offset.unwrap_or(old);
        if buf.is_empty() {
            return Ok((0, offset));
        }
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(VfsError::FileTooLarge)?;
        let (first, stop) = Self::writeback_range(offset, end, old)?;
        let growth = self.growth_plan(old, first, stop);
        let mut reservation = if growth.is_none() && self.file.needs_cached_write_reservation() {
            self.file
                .inner()
                .reserve_cached_write_async(first, stop)
                .await?
        } else {
            None
        };
        if end > old
            && let Some(claims) = self.resize_async(end, growth).await?
        {
            debug_assert!(reservation.is_none());
            reservation = Some(claims);
        }
        let mut written = 0;
        while written < buf.len() {
            let at = offset + written as u64;
            let pn = (at / PAGE_SIZE as u64) as u32;
            let start = (at % PAGE_SIZE as u64) as usize;
            let count = (PAGE_SIZE - start).min(buf.len() - written);
            let partial = u64::from(pn) * (PAGE_SIZE as u64) < old && count != PAGE_SIZE;
            if partial {
                self.fill_async(pn, 1).await?;
            }
            let pressure = {
                let _update = self.shared.update_async().await;
                let bytes = &buf[written..written + count];
                if partial {
                    // A concurrent reclaim can remove the asynchronous fill.
                    // Retry without falling back to synchronous backing I/O.
                    let mut cache = self.shared.page_cache.lock();
                    let Some(mut page) = cache.get_mut(&pn) else {
                        continue;
                    };
                    page.data()[start..start + count].copy_from_slice(bytes);
                    if !self.in_memory() {
                        page.mark_dirty();
                    }
                    drop(page);
                    super::writeback::Pressure::snapshot(&cache)
                } else {
                    self.write_page(pn, start, bytes, false)?
                }
            };
            if let Some(token) = reservation.as_mut() {
                token.publish_through(((u64::from(pn) + 1) * PAGE_SIZE as u64).min(stop));
            }
            written += count;
            if !self.in_memory() && pressure.needs_balance(end > old) {
                self.shared.balance_async(pressure).await?;
            }
        }
        drop(reservation);
        drop(layout);
        // Keep write admission through the inode's required durability barrier.
        if self
            .file
            .inner()
            .writeback_policy_async()
            .await?
            .contains(WritebackPolicy::SYNCHRONOUS)
        {
            self.sync_async(false).await?;
        }
        Ok((written, end))
    }

    pub(crate) async fn set_len_async(&self, len: u64) -> VfsResult<()> {
        let _write = CachedWriteGuard::acquire(self.file.filesystem())?;
        let _layout = self.shared.mapping_layout_lock.reserve().await;
        self.resize_async(len, None).await.map(|_| ())
    }

    pub(crate) async fn sync_async(&self, data_only: bool) -> VfsResult<()> {
        if self.in_memory() {
            return Ok(());
        }
        self.shared.flush_async(Some(data_only), false).await
    }
}
