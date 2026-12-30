//! One LRU index with short lookups and exclusive edits.
//!
//! The editable index moves out of the lookup slot while an owner may wait,
//! allocate or walk the LRU. No spin guard covers those operations. Readers
//! pin just the frame, take its byte lock outside the index and confirm its
//! identity before copying. A miss falls back to the serialized lookup.

use alloc::boxed::Box;
use core::{
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicU64, Ordering},
};

use super::{CachedPageBacking, CachedPages, PAGE_SIZE};
use crate::os::sync::{Mutex, MutexGuard, RawSpinLock};

pub(super) struct PageIndex {
    owner: Mutex<()>,
    resident: RawSpinLock<Option<Box<CachedPages>>>,
    // Invalidated on entry to *every* editor, including eviction and
    // replacement with no change to the file's mapping epoch.
    revision: AtomicU64,
}

pub(super) struct IndexEdit<'a> {
    index: &'a PageIndex,
    pages: Option<Box<CachedPages>>,
    _owner: MutexGuard<'a, ()>,
}

impl PageIndex {
    pub(super) fn new(pages: CachedPages) -> Self {
        Self {
            owner: Mutex::new_initialized(()),
            resident: RawSpinLock::new_initialized(Some(Box::new(pages))),
            revision: AtomicU64::new(0),
        }
    }

    pub(super) fn lock(&self) -> IndexEdit<'_> {
        let owner = self.owner.lock();
        let pages = self.take_index(&mut self.resident.lock_irqsave());
        IndexEdit {
            index: self,
            pages,
            _owner: owner,
        }
    }

    #[cfg(any(test, feature = "vfs"))]
    pub(super) fn try_lock(&self) -> Option<IndexEdit<'_>> {
        let owner = self.owner.try_lock()?;
        let mut resident = self.resident.try_lock_irqsave()?;
        let pages = self.take_index(&mut resident);
        Some(IndexEdit {
            index: self,
            pages,
            _owner: owner,
        })
    }

    fn take_index(&self, slot: &mut Option<Box<CachedPages>>) -> Option<Box<CachedPages>> {
        // The sleeping owner serializes increments. Publication must
        // precede any edit, not merely the return of the modified index.
        let revision = self.revision.load(Ordering::Relaxed);
        self.revision
            .store(revision.saturating_add(1), Ordering::Release);
        slot.take()
    }

    // The caller holds the frame's byte lock. An editor may be waiting
    // for that same lock, so never wait for the sleeping owner here.
    pub(super) fn confirm_read(
        &self,
        candidate: &ReadCandidate,
        readable_end: impl Fn() -> Option<usize>,
    ) -> Option<usize> {
        let end = readable_end()?;
        if candidate.revision != u64::MAX
            && candidate.revision == self.revision.load(Ordering::Acquire)
        {
            return Some(end);
        }
        let mut slot = self.resident.lock_irqsave();
        let pages = slot.as_mut()?;
        let end = readable_end()?;
        pages
            .get(&candidate.number)?
            .matches_backing(&candidate.frame)
            .then_some(end)
    }

    pub(super) fn over_target(&self) -> bool {
        let slot = self.resident.lock_irqsave();
        if let Some(pages) = slot.as_ref() {
            return pages.len() > pages.cap().get();
        }
        drop(slot);
        let pages = self.lock();
        pages.len() > pages.cap().get()
    }
}

// Bound both interrupt-off work and references retained over a faultable
// writer. Candidates never pin a page in the index or block truncation.
const READ_BATCH: usize = 8;

pub(super) struct ReadBatch {
    last: u32,
    first: u32,
    revision: u64,
    frames: [Option<CachedPageBacking>; READ_BATCH - 1],
    pub(super) over_target: bool,
}

pub(super) struct ReadCandidate {
    number: u32,
    revision: u64,
    pub(super) frame: CachedPageBacking,
}

impl ReadBatch {
    pub(super) fn new(end: u64) -> Self {
        let last = end.saturating_sub(1) / PAGE_SIZE as u64;
        Self {
            last: u32::try_from(last).unwrap_or(u32::MAX),
            first: 0,
            revision: 0,
            frames: [const { None }; READ_BATCH - 1],
            over_target: false,
        }
    }

    pub(super) fn candidate(&mut self, index: &PageIndex, number: u32) -> Option<ReadCandidate> {
        let frame = number
            .checked_sub(self.first)
            .and_then(|i| self.frames.get_mut(i as usize))
            .and_then(Option::take)
            .or_else(|| self.refill(index, number))?;
        Some(ReadCandidate {
            number,
            revision: self.revision,
            frame,
        })
    }

    fn refill(&mut self, index: &PageIndex, number: u32) -> Option<CachedPageBacking> {
        // A retained frame can be the final reference. Drop any leftovers
        // before disabling interrupts. Never take a frame lock in the slot.
        self.clear();
        let mut slot = index.resident.lock_irqsave();
        let pages = slot.as_mut()?;
        self.revision = index.revision.load(Ordering::Relaxed);
        self.over_target = pages.len() > pages.cap().get();
        let first = pages.get(&number)?.backing();
        if number < self.last {
            self.first = number + 1;
            for (frame, pn) in self.frames.iter_mut().zip(self.first..=self.last) {
                let Some(page) = pages.get(&pn) else { break };
                *frame = Some(page.backing());
            }
        }
        Some(first)
    }

    pub(super) fn clear(&mut self) {
        self.frames = [const { None }; READ_BATCH - 1];
    }
}

impl Deref for IndexEdit<'_> {
    type Target = CachedPages;

    fn deref(&self) -> &Self::Target {
        self.pages.as_deref().expect("editor owns the page index")
    }
}

impl DerefMut for IndexEdit<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.pages
            .as_deref_mut()
            .expect("editor owns the page index")
    }
}

impl Drop for IndexEdit<'_> {
    fn drop(&mut self) {
        // Publish before releasing the sleeping mutex to the next editor.
        let mut slot = self.index.resident.lock_irqsave();
        debug_assert!(slot.is_none());
        *slot = self.pages.take();
    }
}
