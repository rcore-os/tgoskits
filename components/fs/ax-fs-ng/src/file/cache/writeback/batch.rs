//! Owned, bounded contiguous bytes spanning backing I/O without cache locks.

use super::*;

const MAX_BATCH_PAGES: usize = 256;

struct WritebackBatch {
    offset: u64,
    bytes: Vec<u8>,
    versions: Vec<PageVersion>,
}

struct PageVersion {
    selection_index: usize,
    generation: u64,
}

impl WritebackPages<'_> {
    pub(super) fn write_back(&self) -> VfsResult<()> {
        let mut cursor = 0;
        let mut writer = None;
        while let Some(batch) = self.prepare_batch(&mut cursor, self.shared.io_lock.lock())? {
            let file = self.shared.backing()?;
            match writer.get_or_insert_with(|| file.begin_writeback()) {
                Some(round) => round.write(batch.offset, batch.bytes)?,
                None => super::super::backing::write_all_at(file, &batch.bytes, batch.offset)?,
            }
            self.complete_batch(&batch.versions, self.shared.io_lock.lock());
        }
        Ok(())
    }

    pub(super) async fn write_async(&self) -> VfsResult<()> {
        let mut cursor = 0;
        let mut writer = None;
        while let Some(batch) =
            self.prepare_batch(&mut cursor, self.shared.io_lock.lock_async().await)?
        {
            let file = self.shared.backing()?;
            match writer.get_or_insert_with(|| file.begin_writeback()) {
                Some(round) => round.write_async(batch.offset, batch.bytes).await?,
                None => {
                    super::super::backing::write_all_at_async(file, &batch.bytes, batch.offset)
                        .await?
                }
            }
            self.complete_batch(&batch.versions, self.shared.io_lock.lock_async().await);
        }
        Ok(())
    }

    fn prepare_batch(
        &self,
        cursor: &mut usize,
        _io: super::super::admission::IoGuard<'_>,
    ) -> VfsResult<Option<WritebackBatch>> {
        while let Some(first) = self.pages.get(*cursor) {
            #[cfg(feature = "vfs")]
            if self.shared.is_unlinked() || self.shared.is_closed_zero_link() {
                return Ok(None);
            }
            if !first.protected {
                *cursor += 1;
                continue;
            }

            let end = self.protected_run_end(*cursor);
            let mut batch = WritebackBatch::new(end - *cursor)?;
            self.snapshot_run(cursor, end, &mut batch);
            if !batch.bytes.is_empty() {
                return Ok(Some(batch));
            }
            // All pages in the run went stale. Later runs may still be dirty.
        }
        Ok(None)
    }

    fn protected_run_end(&self, start: usize) -> usize {
        let mut end = start + 1;
        while end < self.pages.len() && end - start < MAX_BATCH_PAGES {
            let next = &self.pages[end];
            if !next.protected || self.pages[end - 1].number.checked_add(1) != Some(next.number) {
                break;
            }
            end += 1;
        }
        end
    }

    fn snapshot_run(&self, cursor: &mut usize, end: usize, batch: &mut WritebackBatch) {
        // The immutable selection bounds both vectors before taking the cache lock.
        let mut cache = self.shared.page_cache.lock();
        while *cursor < end {
            let tracked = &self.pages[*cursor];
            let current = cache
                .peek_mut(&tracked.number)
                .filter(|page| page.paddr() == Ok(tracked.paddr) && page.dirty);
            let Some(mut page) = current else {
                if batch.bytes.is_empty() {
                    *cursor += 1;
                    continue;
                }
                break;
            };
            let offset = u64::from(tracked.number) * PAGE_SIZE as u64;
            if batch.bytes.is_empty() {
                batch.offset = offset;
            }
            let len = self.file_len.saturating_sub(offset).min(PAGE_SIZE as u64) as usize;
            // The fixed selection excludes pages at/after its captured EOF.
            debug_assert!(len != 0);
            batch.bytes.extend_from_slice(&page.data()[..len]);
            batch.versions.push(PageVersion {
                selection_index: *cursor,
                generation: page.dirty_generation,
            });
            *cursor += 1;
        }
    }

    fn complete_batch(&self, versions: &[PageVersion], _io: super::super::admission::IoGuard<'_>) {
        let mut cache = self.shared.page_cache.lock();
        for version in versions {
            let tracked = &self.pages[version.selection_index];
            if let Some(mut page) = cache.peek_mut(&tracked.number)
                && page.paddr() == Ok(tracked.paddr)
            {
                page.complete_writeback(version.generation);
            }
        }
    }
}

impl WritebackBatch {
    fn new(pages: usize) -> VfsResult<Self> {
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(pages * PAGE_SIZE)
            .map_err(|_| VfsError::NoMemory)?;
        let mut versions = Vec::new();
        versions
            .try_reserve_exact(pages)
            .map_err(|_| VfsError::NoMemory)?;
        Ok(Self {
            offset: 0,
            bytes,
            versions,
        })
    }
}
