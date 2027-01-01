//! A round pins frames and their dirty generations. The index protects
//! selection, never allocation, byte copies, or a device transfer.

use super::*;
use crate::file::cache::admission::IoGuard;

const MAX_BATCH_PAGES: usize = 256;

impl WritebackPages<'_> {
    pub(super) fn write_back(&self) -> VfsResult<()> {
        let mut cursor = 0;
        let mut writer = None;
        while let Some(run) = self.next_run(&mut cursor, self.shared.io_lock.lock()) {
            let (offset, bytes) = self.snapshot_run(run)?;
            if self.discarded() {
                break;
            }
            let file = self.shared.backing()?;
            match writer.get_or_insert_with(|| file.begin_writeback()) {
                Some(round) => round.write(offset, bytes)?,
                None => super::super::backing::write_all_at(file, &bytes, offset)?,
            }
            self.complete_batch(run, self.shared.io_lock.lock());
        }
        Ok(())
    }

    pub(super) async fn write_async(&self) -> VfsResult<()> {
        let mut cursor = 0;
        let mut writer = None;
        while let Some(run) = self.next_run(&mut cursor, self.shared.io_lock.lock_async().await) {
            let (offset, bytes) = self.snapshot_run(run)?;
            if self.discarded() {
                break;
            }
            let file = self.shared.backing()?;
            match writer.get_or_insert_with(|| file.begin_writeback()) {
                Some(round) => round.write_async(offset, bytes).await?,
                None => super::super::backing::write_all_at_async(file, &bytes, offset).await?,
            }
            self.complete_batch(run, self.shared.io_lock.lock_async().await);
        }
        Ok(())
    }

    fn next_run(&self, cursor: &mut usize, _io: IoGuard<'_>) -> Option<&[WritebackPage]> {
        if *cursor == self.pages.len() || self.discarded() {
            return None;
        }
        let mut cache = self.shared.page_cache.lock();
        let mut start = *cursor;
        while let Some(page) = self.pages.get(*cursor) {
            if start != *cursor
                && (*cursor - start == MAX_BATCH_PAGES
                    || self.pages[*cursor - 1].number.checked_add(1) != Some(page.number))
            {
                break;
            }
            let current = page.protected
                && cache
                    .peek_mut(&page.number)
                    .is_some_and(|p| p.dirty && p.matches_backing(&page.backing));
            if !current && start != *cursor {
                break;
            }
            *cursor += 1;
            if !current {
                start = *cursor;
            }
        }
        (start != *cursor).then(|| &self.pages[start..*cursor])
    }

    fn discarded(&self) -> bool {
        #[cfg(feature = "vfs")]
        {
            self.shared.is_unlinked() || self.shared.is_closed_zero_link()
        }
        #[cfg(not(feature = "vfs"))]
        {
            false
        }
    }

    fn snapshot_run(&self, run: &[WritebackPage]) -> VfsResult<(u64, Vec<u8>)> {
        let offset = u64::from(run[0].number) * PAGE_SIZE as u64;
        let len = (self.file_len - offset).min((run.len() * PAGE_SIZE) as u64) as usize;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(len)
            .map_err(|_| VfsError::NoMemory)?;
        #[cfg(test)]
        {
            let observer = self.shared.before_snapshot.lock().take();
            if let Some(observer) = observer {
                observer();
            }
        }
        // No lock acquisition after taking the individual frame lock. A
        // concurrent fault or write leaves Redirtied set for the next round.
        for page in run {
            page.backing
                .append_snapshot((len - bytes.len()).min(PAGE_SIZE), &mut bytes);
        }
        Ok((offset, bytes))
    }

    fn complete_batch(&self, run: &[WritebackPage], _io: IoGuard<'_>) {
        let mut cache = self.shared.page_cache.lock();
        for tracked in run {
            if let Some(mut page) = cache.peek_mut(&tracked.number)
                && page.matches_backing(&tracked.backing)
            {
                page.complete_writeback(tracked.generation);
            }
        }
    }
}
