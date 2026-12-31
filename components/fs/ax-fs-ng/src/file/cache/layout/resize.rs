//! Truncation and growth. A prepared write may carry private page data
//! until the backend has published the length that makes it visible.

use alloc::{boxed::Box, vec::Vec};

use axfs_ng_vfs::{CachedWriteGrowth, FileNode, GrowthTarget, VfsError, VfsResult};

use super::{
    CacheIo, DetachedPageBatch, MappingBarrier, PAGE_SIZE, PendingLayout, PreparedWrite,
    ResizeState, RetiredPageBatch, admission,
};

struct PreparedPageWrite {
    page_number: u32,
    page_offset: usize,
    generation: u64,
    was_dirty: bool,
    original_data: Vec<u8>,
    zeroed_data: Vec<u8>,
}

impl CacheIo {
    /// Truncates or extends the file to `len` bytes.
    pub fn set_len(&self, len: u64) -> VfsResult<()> {
        self.check_len(len)?;
        let _write = axfs_ng_vfs::CachedWriteGuard::acquire(self.file.filesystem())?;
        let file = &self.file;
        if !self.in_memory() && file.inner().resize_zeroes_tail() {
            return self.resize_with_backend_tail(len);
        }
        loop {
            let observed_len = self.shared.len();
            // Reserve the infallible publication value before callbacks,
            // cache removal, zeroing, or backing-file mutation.  In
            // particular an exhausted epoch must not evict pages and only
            // then report ValueOverflow.
            let prepared_epoch = (observed_len != len)
                .then(|| self.shared.prepare_mapping_epoch())
                .transpose()?;
            let _mapping_update = (observed_len != len)
                .then(|| self.begin_mapping_update())
                .transpose()?;
            let _writeback = self.shared.writeback_lock.lock()?;
            self.shared.settle_layout_sync()?;
            if self.shared.len() != observed_len
                || prepared_epoch
                    .is_some_and(|epoch| !self.shared.prepared_mapping_epoch_is_current(epoch))
            {
                continue;
            }
            let affected_page =
                if observed_len < len && !observed_len.is_multiple_of(PAGE_SIZE as u64) {
                    Some((observed_len / PAGE_SIZE as u64) as u32)
                } else if len < observed_len && !len.is_multiple_of(PAGE_SIZE as u64) {
                    Some((len / PAGE_SIZE as u64) as u32)
                } else {
                    None
                };

            // Revoke writable mappings before snapshotting a partial page.
            // Callbacks may take address-space locks, so invoke them without
            // holding the cached-I/O or page-cache locks.
            if let Some(page_number) = affected_page {
                self.shared
                    .protect_dirty_pages_before_writeback(&[page_number])?;
            }

            let mut retired_pages = None;
            if len < observed_len {
                let io = self.shared.io_lock.lock();
                if self.shared.len() != observed_len
                    || prepared_epoch
                        .is_some_and(|epoch| !self.shared.prepared_mapping_epoch_is_current(epoch))
                {
                    continue;
                }
                let discarded = self.take_discarded_pages_locked(len)?;
                drop(io);
                // Revoke every mapping and complete its TLB obligation before
                // the backing truncate can make those pages invalid. Keep the
                // exact frame owners until the backing operation commits.
                let retired = self.notify_discarded_pages(discarded)?;
                if let Some(page_number) = affected_page {
                    match self.invalidate_page_mappings(page_number) {
                        Ok(true) => {}
                        Ok(false) => {
                            retired.restore(self);
                            return Err(VfsError::ResourceBusy);
                        }
                        Err(error) => {
                            retired.restore(self);
                            return Err(error);
                        }
                    }
                }
                retired_pages = Some(retired);
            }

            let io = self.shared.io_lock.lock();
            let old_len = self.shared.len();
            if old_len != observed_len
                || prepared_epoch
                    .is_some_and(|epoch| !self.shared.prepared_mapping_epoch_is_current(epoch))
            {
                drop(io);
                if let Some(retired) = retired_pages.take() {
                    retired.restore(self);
                }
                continue;
            }
            if retired_pages.is_some() != (len < old_len) {
                drop(io);
                if let Some(retired) = retired_pages.take() {
                    retired.restore(self);
                }
                return Err(VfsError::BadState);
            }

            if old_len < len {
                let Some(next_epoch) = prepared_epoch else {
                    drop(io);
                    if let Some(retired) = retired_pages.take() {
                        retired.restore(self);
                    }
                    return Err(VfsError::BadState);
                };
                let prepared = if let Some(page_number) = affected_page {
                    let page_start = u64::from(page_number) * PAGE_SIZE as u64;
                    let old_page_offset = (old_len - page_start) as usize;
                    let new_page_offset = (len - page_start).min(PAGE_SIZE as u64) as usize;
                    match self.prepare_zero_write_locked(
                        file,
                        page_number,
                        old_page_offset,
                        PAGE_SIZE,
                        new_page_offset,
                    ) {
                        Ok(prepared) => Some(prepared),
                        Err(error) => {
                            drop(io);
                            return Err(error);
                        }
                    }
                } else {
                    None
                };

                if let Err(err) = self.resize_backing(len) {
                    let length_restored =
                        self.restore_backing_length_after_error(file, old_len, old_len);
                    if length_restored && let Some(prepared) = prepared.as_ref() {
                        self.restore_prepared_cache(prepared, true);
                    }
                    drop(io);
                    return Err(err);
                }
                if let Some(prepared) = prepared.as_ref()
                    && let Err(err) = self.persist_prepared_page(file, prepared)
                {
                    if self.restore_backing_length_after_error(file, old_len, len) {
                        self.restore_prepared_cache(prepared, true);
                    }
                    drop(io);
                    return Err(err);
                }

                self.shared.set_len(len);
                self.shared.publish_mapping_epoch(next_epoch);
                if let Some(prepared) = prepared.as_ref() {
                    self.finish_prepared_page(prepared);
                }
                drop(io);
                return Ok(());
            }

            if len < old_len {
                if !self.cached_page_set_matches(len.div_ceil(PAGE_SIZE as u64), u64::MAX, &[]) {
                    // This is unreachable while the layout lock and fault
                    // publication barrier are held, but preserve exact owners
                    // if a future cache-population path violates that contract.
                    drop(io);
                    if let Some(retired) = retired_pages.take() {
                        retired.restore(self);
                    }
                    continue;
                }
                let Some(next_epoch) = prepared_epoch else {
                    drop(io);
                    if let Some(retired) = retired_pages.take() {
                        retired.restore(self);
                    }
                    return Err(VfsError::BadState);
                };
                let prepared = if let Some(page_number) = affected_page {
                    let page_start = u64::from(page_number) * PAGE_SIZE as u64;
                    let old_page_len = (old_len - page_start).min(PAGE_SIZE as u64) as usize;
                    match self.prepare_zero_write_locked(
                        file,
                        page_number,
                        (len - page_start) as usize,
                        PAGE_SIZE,
                        old_page_len,
                    ) {
                        Ok(prepared) => Some(prepared),
                        Err(error) => {
                            drop(io);
                            if let Some(retired) = retired_pages.take() {
                                retired.restore(self);
                            }
                            return Err(error);
                        }
                    }
                } else {
                    None
                };

                if let Some(prepared) = prepared.as_ref()
                    && let Err(err) = self.persist_prepared_page(file, prepared)
                {
                    let restored = self.rollback_prepared_backing(file, prepared);
                    self.restore_prepared_cache(prepared, restored);
                    drop(io);
                    if let Some(retired) = retired_pages.take() {
                        retired.restore(self);
                    }
                    return Err(err);
                }
                if let Err(err) = self.resize_backing(len) {
                    let length_restored =
                        self.restore_backing_length_after_error(file, old_len, old_len);
                    if let Some(prepared) = prepared.as_ref() {
                        let restored = self.rollback_prepared_backing(file, prepared);
                        self.restore_prepared_cache(prepared, length_restored && restored);
                    }
                    drop(io);
                    if let Some(retired) = retired_pages.take() {
                        retired.restore(self);
                    }
                    return Err(err);
                }

                self.shared.set_len(len);
                self.shared.publish_mapping_epoch(next_epoch);
                if let Some(prepared) = prepared.as_ref() {
                    self.finish_prepared_page(prepared);
                }
                drop(io);
                if let Some(retired) = retired_pages {
                    retired.retire_invalidated();
                }
                return Ok(());
            }

            self.resize_backing(len)?;
            self.shared.set_len(len);
            drop(io);
            return Ok(());
        }
    }

    fn resize_with_backend_tail(&self, len: u64) -> VfsResult<()> {
        let _layout = self.shared.mapping_layout_lock.lock()?;
        let _round = self.shared.writeback_lock.lock()?;
        self.shared.settle_layout_sync()?;
        self.shared.ensure_writeback_owner_active()?;
        let old = self.shared.len();
        if old == len {
            return self.resize_backing(len);
        }
        let epoch = self.shared.prepare_mapping_epoch()?;
        self.begin_resize(self.shared.io_lock.lock(), old, len, epoch, None)?;
        self.complete_layout(len, self.resize_backing(len))
    }

    pub(in crate::file::cache) fn resize_for_write(
        &self,
        write: PreparedWrite,
        growth: Option<Box<dyn CachedWriteGrowth>>,
    ) -> VfsResult<()> {
        let _round = self.shared.writeback_lock.lock()?;
        self.shared.settle_layout_sync()?;
        let old = self.shared.len();
        let len = write.end();
        let epoch = self.shared.prepare_mapping_epoch()?;
        let _boundary = if let Some(pn) = self.resize_boundary(old, len, Some(&write))? {
            loop {
                self.populate_page_window(&self.file, pn, 1)?;
                if let Some(pin) = self.pin_cached_page_if_present(pn)? {
                    break Some(pin);
                }
            }
        } else {
            None
        };
        self.begin_resize(self.shared.io_lock.lock(), old, len, epoch, Some(write))?;
        if let Some(resize) = &self.resident_resize {
            return self.resize_resident(resize.set_len(len), old, len);
        }
        let result = match growth {
            Some(plan) => plan.commit(GrowthTarget::PreparedPages).map(drop),
            None => self.resize_backing(len),
        };
        self.complete_layout(len, result)
    }

    // The pin bridges the last fill and installation of the mapping barrier.
    // The barrier then excludes eviction even after caller cancellation.
    fn resize_boundary(
        &self,
        old: u64,
        len: u64,
        write: Option<&PreparedWrite>,
    ) -> VfsResult<Option<u32>> {
        if self.in_memory()
            || old >= len
            || old.is_multiple_of(PAGE_SIZE as u64)
            || (self.file.inner().resize_zeroes_tail()
                && !write.is_some_and(|w| w.needs_prefix(old)))
        {
            return Ok(None);
        }
        Ok(Some(
            u32::try_from(old / PAGE_SIZE as u64).map_err(|_| VfsError::FileTooLarge)?,
        ))
    }

    // Resident quota accounting cannot outlive the caller. There is no
    // backing file to ask for a second opinion after a quota failure.
    fn resize_resident(&self, result: VfsResult<()>, old: u64, len: u64) -> VfsResult<()> {
        self.shared
            .finish_layout(if result.is_ok() { len } else { old })?;
        result
    }
}

impl CacheIo {
    // The caller owns layout admission, including append offset selection.
    pub(in crate::file::cache) async fn resize_async(
        &self,
        len: u64,
        write: Option<PreparedWrite>,
        growth: Option<Box<dyn CachedWriteGrowth>>,
    ) -> VfsResult<()> {
        self.check_len(len)?;
        let _round = self.shared.writeback_lock.reserve().await;
        self.shared.settle_layout().await?;
        self.shared.ensure_writeback_owner_active()?;
        let old = self.shared.len();
        if old == len {
            if let Some(resize) = &self.resident_resize {
                return resize.set_len(len);
            }
            return self.file.inner().set_len_async(len).await;
        }
        let epoch = self.shared.prepare_mapping_epoch()?;
        // Preserve the prefix and sanitize the old EOF tail even when the
        // backing device retains unused bytes in a partially allocated block.
        let _boundary_pin = if let Some(pn) = self.resize_boundary(old, len, write.as_ref())? {
            loop {
                self.fill_async(pn, 1).await?;
                if let Some(pin) = self.pin_cached_page_if_present(pn)? {
                    break Some(pin);
                }
            }
        } else {
            None
        };
        let io = self.shared.io_lock.lock_async().await;
        self.begin_resize(io, old, len, epoch, write)?;
        if let Some(resize) = &self.resident_resize {
            // Resident quota accounting is local. Publish it and the new EOF
            // in the same poll, with no cancellable interval between them.
            return self.resize_resident(resize.set_len(len), old, len);
        }
        let result = match growth {
            Some(plan) => plan
                .commit_async(GrowthTarget::PreparedPages)
                .await
                .map(drop),
            None => self.file.inner().set_len_async(len).await,
        };
        self.complete_layout_async(len, result).await
    }

    // Both callers hold layout and writeback admission. Transfer the fault
    // barrier and detached frames to the inode before submitting any I/O.
    fn begin_resize(
        &self,
        io: admission::IoGuard<'_>,
        old: u64,
        len: u64,
        epoch: u64,
        write: Option<PreparedWrite>,
    ) -> VfsResult<()> {
        let barrier = MappingBarrier::change(&self.shared, &io)?;
        let retired = self.prepare_resize(io, old, len)?;
        barrier.transfer(PendingLayout::Resize(ResizeState {
            len,
            epoch,
            retired,
            write,
        }));
        Ok(())
    }

    fn prepare_resize(
        &self,
        io: admission::IoGuard<'_>,
        old: u64,
        len: u64,
    ) -> VfsResult<Option<RetiredPageBatch>> {
        let discarded = (len < old)
            .then(|| self.take_discarded_pages_locked(len))
            .transpose()?;
        drop(io);
        let boundary = old.min(len);
        let retired = discarded
            .map(|pages| self.notify_discarded_pages(pages))
            .transpose()?;
        if !boundary.is_multiple_of(PAGE_SIZE as u64)
            && let Ok(pn) = u32::try_from(boundary / PAGE_SIZE as u64)
        {
            let result = if len < old {
                self.invalidate_page_mappings(pn).and_then(|ok| {
                    if ok {
                        Ok(())
                    } else {
                        Err(VfsError::ResourceBusy)
                    }
                })
            } else {
                self.shared.protect_dirty_pages_before_writeback(&[pn])
            };
            if let Err(error) = result {
                if let Some(retired) = retired {
                    retired.restore(self);
                }
                return Err(error);
            }
        }
        Ok(retired)
    }
}

impl CacheIo {
    fn prepare_zero_write_locked(
        &self,
        file: &FileNode,
        page_number: u32,
        zero_start: usize,
        zero_end: usize,
        persist_end: usize,
    ) -> VfsResult<PreparedPageWrite> {
        self.shared.ensure_writeback_owner_active()?;
        let original_len = zero_end
            .checked_sub(zero_start)
            .filter(|_| zero_end <= PAGE_SIZE)
            .ok_or(VfsError::InvalidInput)?;
        let zeroed_len = persist_end
            .checked_sub(zero_start)
            .filter(|_| persist_end <= PAGE_SIZE)
            .ok_or(VfsError::InvalidInput)?;
        let mut original_data = Vec::new();
        original_data
            .try_reserve_exact(original_len)
            .map_err(|_| VfsError::NoMemory)?;
        let mut zeroed_data = Vec::new();
        zeroed_data
            .try_reserve_exact(zeroed_len)
            .map_err(|_| VfsError::NoMemory)?;
        let (was_dirty, generation) =
            self.with_page_or_insert(file, page_number, true, |page| {
                let was_dirty = page.dirty;
                original_data.extend_from_slice(&page.data()[zero_start..zero_end]);
                page.data()[zero_start..zero_end].fill(0);
                if !self.in_memory() {
                    page.mark_dirty();
                }
                let generation = page.dirty_generation;
                zeroed_data.extend_from_slice(&page.data()[zero_start..persist_end]);
                (was_dirty, generation)
            })?;
        Ok(PreparedPageWrite {
            page_number,
            page_offset: zero_start,
            generation,
            was_dirty,
            original_data,
            zeroed_data,
        })
    }

    fn prepared_offset(prepared: &PreparedPageWrite) -> u64 {
        u64::from(prepared.page_number) * PAGE_SIZE as u64 + prepared.page_offset as u64
    }

    fn persist_prepared_page(
        &self,
        file: &FileNode,
        prepared: &PreparedPageWrite,
    ) -> VfsResult<()> {
        if self.in_memory() {
            return Ok(());
        }
        if file.write_at(&prepared.zeroed_data, Self::prepared_offset(prepared))?
            != prepared.zeroed_data.len()
        {
            return Err(VfsError::Io);
        }
        Ok(())
    }

    fn finish_prepared_page(&self, prepared: &PreparedPageWrite) {
        if self.in_memory() || prepared.was_dirty {
            return;
        }
        let mut guard = self.shared.page_cache.lock();
        if let Some(mut page) = guard.get_mut(&prepared.page_number)
            && page.dirty
            && page.dirty_generation == prepared.generation
        {
            page.dirty = false;
        }
    }

    fn restore_prepared_cache(&self, prepared: &PreparedPageWrite, backing_restored: bool) {
        let mut guard = self.shared.page_cache.lock();
        if let Some(mut page) = guard.get_mut(&prepared.page_number)
            && page.dirty_generation == prepared.generation
        {
            let end = prepared.page_offset + prepared.original_data.len();
            page.data()[prepared.page_offset..end].copy_from_slice(&prepared.original_data);
            page.dirty_generation = page.dirty_generation.wrapping_add(1);
            page.dirty = prepared.was_dirty || (!self.in_memory() && !backing_restored);
        }
    }

    fn rollback_prepared_backing(&self, file: &FileNode, prepared: &PreparedPageWrite) -> bool {
        if self.in_memory() {
            return true;
        }
        let original_backing_data = &prepared.original_data[..prepared.zeroed_data.len()];
        match file.write_at(original_backing_data, Self::prepared_offset(prepared)) {
            Ok(written) if written == original_backing_data.len() => true,
            Ok(_) => {
                warn!("short write while rolling back a failed cached-file resize");
                false
            }
            Err(err) => {
                warn!(
                    "failed to restore backing data after cached-file resize error: {:?}",
                    err
                );
                false
            }
        }
    }

    fn restore_backing_length_after_error(
        &self,
        file: &FileNode,
        old_len: u64,
        fallback_len: u64,
    ) -> bool {
        match self.resize_backing(old_len) {
            Ok(()) => true,
            Err(err) => {
                warn!(
                    "failed to restore backing length after cached-file resize error: {:?}",
                    err
                );
                self.shared.set_len(file.len().unwrap_or(fallback_len));
                false
            }
        }
    }

    fn take_discarded_pages_locked(&self, len: u64) -> VfsResult<DetachedPageBatch> {
        let first_discarded_page = len.div_ceil(PAGE_SIZE as u64);
        let keys = self.cached_pages_from(first_discarded_page)?;
        let mut discarded = DetachedPageBatch::prepare(keys.len())?;
        let mut guard = self.shared.page_cache.lock();
        if keys
            .iter()
            .any(|page_number| guard.get(page_number).is_some_and(|page| page.pins != 0))
        {
            return Err(VfsError::ResourceBusy);
        }
        for page_number in keys {
            if let Some(page) = guard.pop(&page_number) {
                discarded.pages.push((page_number, page));
            }
        }
        Ok(discarded)
    }
}
