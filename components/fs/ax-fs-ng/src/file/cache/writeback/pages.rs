//! Finite page reservations, retired on every success and failure path.

use alloc::borrow::Cow;

use super::{super::PageCache, *};

impl<'a> WritebackPages<'a> {
    pub(super) fn begin(
        shared: &'a CachedFileShared,
        requested: Option<&[u32]>,
    ) -> VfsResult<Self> {
        let mut round = Self::new(shared);
        let requested = requested.map(Self::sorted_unique).transpose()?;
        while let Some(count) = round.capture(requested.as_deref(), shared.io_lock.lock())? {
            round.reserve(count)?;
        }
        Ok(round.ordered(requested.is_none()))
    }

    pub(super) async fn begin_async(
        shared: &'a CachedFileShared,
        requested: Option<&[u32]>,
    ) -> VfsResult<Self> {
        let mut round = Self::new(shared);
        let requested = requested.map(Self::sorted_unique).transpose()?;
        while let Some(count) =
            round.capture(requested.as_deref(), shared.io_lock.lock_async().await)?
        {
            round.reserve(count)?;
        }
        Ok(round.ordered(requested.is_none()))
    }

    fn new(shared: &'a CachedFileShared) -> Self {
        Self {
            shared,
            file_len: shared.len(),
            pages: Vec::new(),
        }
    }

    // Return a capacity requirement without pinning any pages. Retrying
    // after allocation takes a fresh sample under I/O and index exclusion.
    fn capture(
        &mut self,
        requested: Option<&[u32]>,
        _io: super::super::admission::IoGuard<'_>,
    ) -> VfsResult<Option<usize>> {
        let mut cache = self.shared.page_cache.lock();
        let dirty = cache.dirty_count();
        let count = requested.map_or(dirty, |ids| dirty.min(ids.len()));
        if count > self.pages.capacity() {
            return Ok(Some(count));
        }
        if let Some(numbers) = requested {
            for &number in numbers {
                if let Some(mut page) = cache.peek_mut(&number)
                    && page.dirty
                {
                    self.pin(number, &mut page)?;
                }
            }
        } else {
            // New writes are at the LRU head. Stop after the last dirty
            // page, including any still-pinned page beyond a shortened EOF.
            let dirty = cache.dirty_count();
            for (&number, mut page) in cache.iter_mut().filter(|(_, page)| page.dirty).take(dirty) {
                self.pin(number, &mut page)?;
            }
        }
        Ok(None)
    }

    fn reserve(&mut self, count: usize) -> VfsResult<()> {
        self.pages
            .try_reserve(count)
            .map_err(|_| VfsError::NoMemory)
    }

    fn ordered(mut self, unsorted: bool) -> Self {
        if unsorted {
            self.pages.sort_unstable_by_key(|page| page.number);
        }
        self
    }

    fn sorted_unique(numbers: &[u32]) -> VfsResult<Cow<'_, [u32]>> {
        if numbers.windows(2).all(|pair| pair[0] < pair[1]) {
            return Ok(Cow::Borrowed(numbers));
        }
        let mut copy = Vec::new();
        copy.try_reserve_exact(numbers.len())
            .map_err(|_| VfsError::NoMemory)?;
        copy.extend_from_slice(numbers);
        copy.sort_unstable();
        copy.dedup();
        Ok(Cow::Owned(copy))
    }

    fn pin(&mut self, number: u32, page: &mut PageCache) -> VfsResult<()> {
        if u64::from(number) * (PAGE_SIZE as u64) >= self.file_len {
            return Ok(());
        }
        let paddr = page.paddr()?;
        let pins = page.pins.checked_add(1).ok_or(VfsError::ValueOverflow)?;
        page.begin_writeback()?;
        page.pins = pins;
        self.pages.push(WritebackPage {
            number,
            paddr,
            backing: page.backing(),
            generation: page.dirty_generation,
            protected: false,
        });
        Ok(())
    }

    pub(super) fn protect(&mut self, policy: WritebackProtection) -> VfsResult<()> {
        if self.pages.is_empty() {
            return Ok(());
        }
        // The pins already identify stable frames. Keep one mapping owner
        // alive for the round, without holding its publication lock. A new
        // writable fault after capture redirties the page before installing
        // its PTE, so even a later endpoint cannot lose that write.
        let endpoint = self.shared.mapping_endpoint();
        for page in &mut self.pages {
            if let Some(owner) = &endpoint {
                match self
                    .shared
                    .protect_frame(owner.as_ref(), page.number, page.paddr)
                {
                    Ok(()) => {}
                    Err(VfsError::ResourceBusy)
                        if matches!(policy, WritebackProtection::Opportunistic) =>
                    {
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            }
            page.protected = true;
        }
        Ok(())
    }

    pub(super) fn numbers(&self) -> VfsResult<Vec<u32>> {
        let mut numbers = Vec::new();
        numbers
            .try_reserve_exact(self.pages.len())
            .map_err(|_| VfsError::NoMemory)?;
        numbers.extend(self.pages.iter().map(|page| page.number));
        Ok(numbers)
    }
}

impl Drop for WritebackPages<'_> {
    fn drop(&mut self) {
        if self.pages.is_empty() {
            return;
        }
        let mut cache = self.shared.page_cache.lock();
        for tracked in &self.pages {
            if let Some(mut page) = cache.peek_mut(&tracked.number)
                && page.matches_backing(&tracked.backing)
                && page.pins != 0
            {
                page.finish_writeback();
                page.pins -= 1;
            } else {
                warn!("writeback reservation lost cached page {}", tracked.number);
            }
        }
    }
}
