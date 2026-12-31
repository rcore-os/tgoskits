//! Slice I/O over the same inode, frames and dirty generations as sync I/O.

use core::io::BorrowedBuf;

use axfs_ng_vfs::{CachedWriteGuard, VfsError, VfsResult, WritebackPolicy};

use super::{CacheIo, Ordering, PAGE_SIZE, index::ReadBatch, write::WriteProgress};

impl CacheIo {
    pub(super) async fn recover_layout(&self) -> VfsResult<()> {
        if self.shared.layout_pending.load(Ordering::Acquire) {
            let _round = self.shared.writeback_lock.reserve().await;
            self.shared.settle_layout().await?;
        }
        Ok(())
    }

    pub(crate) async fn read_at_async(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.recover_layout().await?;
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
                    self.recover_layout().await?;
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
        self.recover_layout().await?;
        self.shared.ensure_writeback_owner_active()?;
        let mut progress = WriteProgress {
            end: offset.unwrap_or_else(|| self.len()),
            ..Default::default()
        };
        let result = self.write_windows_async(buf, &mut progress).await;
        drop(layout);
        let accepted = progress.finish(result)?;
        if accepted.0 != 0
            && self
                .file
                .inner()
                .writeback_policy_async()
                .await?
                .contains(WritebackPolicy::SYNCHRONOUS)
        {
            self.sync_async(false).await?;
        }
        Ok(accepted)
    }

    async fn write_windows_async(
        &self,
        mut buf: &[u8],
        progress: &mut WriteProgress,
    ) -> VfsResult<()> {
        while !buf.is_empty() {
            let old = self.len();
            let at = progress.end;
            let (count, growing) = Self::write_window(at, buf.len(), old)?;
            let (data, rest) = buf.split_at(count);
            if growing {
                let result = self.grow_async(at, data).await;
                progress.grown(old, self.len(), result)?;
            } else {
                self.overwrite_async(at, data, old, progress).await?;
            }
            if progress.end - at < count as u64 {
                break;
            }
            buf = rest;
        }
        Ok(())
    }

    async fn overwrite_async(
        &self,
        offset: u64,
        buf: &[u8],
        old: u64,
        progress: &mut WriteProgress,
    ) -> VfsResult<()> {
        let end = offset + buf.len() as u64;
        let (first, stop) = Self::writeback_range(offset, end, old)?;
        let mut reservation = if self.file.needs_cached_write_reservation() {
            self.file
                .inner()
                .reserve_cached_write_async(first, stop)
                .await?
        } else {
            None
        };
        let mut stamp = self.write_time();
        let mut written = 0;
        while written < buf.len() {
            let at = offset + written as u64;
            let pn = (at / PAGE_SIZE as u64) as u32;
            let start = (at % PAGE_SIZE as u64) as usize;
            let count = (PAGE_SIZE - start).min(buf.len() - written);
            let bytes = &buf[written..written + count];
            let result = self
                .overwrite_page_async(pn, start, bytes, stamp.take())
                .await;
            let pressure = match result {
                Ok(pressure) => pressure,
                Err(_) if written > 0 => break,
                Err(error) => return Err(error),
            };
            if let Some(token) = reservation.as_mut() {
                token.publish_through(((u64::from(pn) + 1) * PAGE_SIZE as u64).min(stop));
            }
            written += count;
            if !self.in_memory() && pressure.needs_balance(false) {
                progress.balance(written, self.shared.balance_async(pressure).await)?;
            }
        }
        progress.accept(written);
        Ok(())
    }

    async fn overwrite_page_async(
        &self,
        pn: u32,
        start: usize,
        bytes: &[u8],
        stamp: Option<super::write::WriteTime<'_>>,
    ) -> VfsResult<super::writeback::Pressure> {
        if bytes.len() == PAGE_SIZE {
            let _update = self.shared.update_async().await;
            return self.write_page(pn, start, bytes, false, stamp);
        }
        loop {
            self.fill_async(pn, 1).await?;
            let _update = self.shared.update_async().await;
            let mut cache = self.shared.page_cache.lock();
            let Some(mut page) = cache.get_mut(&pn) else {
                continue;
            };
            page.data()[start..start + bytes.len()].copy_from_slice(bytes);
            if !self.in_memory() {
                page.mark_dirty();
                if let Some(stamp) = stamp {
                    stamp.publish();
                }
            }
            drop(page);
            return Ok(super::writeback::Pressure::snapshot(&cache));
        }
    }

    pub(crate) async fn set_len_async(&self, len: u64) -> VfsResult<()> {
        let _write = CachedWriteGuard::acquire(self.file.filesystem())?;
        let _layout = self.shared.mapping_layout_lock.reserve().await;
        self.resize_async(len, None, None).await
    }

    pub(crate) async fn sync_async(&self, data_only: bool) -> VfsResult<()> {
        if self.in_memory() {
            return Ok(());
        }
        self.shared.flush_async(Some(data_only), false).await
    }
}
