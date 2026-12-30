//! One LRU index with short lookups and exclusive edits.
//!
//! The editable index moves out of the lookup slot while an owner may wait,
//! allocate or walk the LRU. No spin guard covers those operations. Readers
//! pin just the frame, take its byte lock outside the index and confirm its
//! identity before copying. A miss falls back to the serialized lookup.

use alloc::boxed::Box;
use core::ops::{Deref, DerefMut};

use super::{CachedPageBacking, CachedPages};
use crate::os::sync::{Mutex, MutexGuard, RawSpinLock};

pub(super) struct PageIndex {
    owner: Mutex<()>,
    resident: RawSpinLock<Option<Box<CachedPages>>>,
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
        }
    }

    pub(super) fn lock(&self) -> IndexEdit<'_> {
        let owner = self.owner.lock();
        let pages = self.resident.lock_irqsave().take();
        IndexEdit {
            index: self,
            pages,
            _owner: owner,
        }
    }

    #[cfg(any(test, feature = "vfs"))]
    pub(super) fn try_lock(&self) -> Option<IndexEdit<'_>> {
        let owner = self.owner.try_lock()?;
        let pages = self.resident.try_lock_irqsave()?.take();
        Some(IndexEdit {
            index: self,
            pages,
            _owner: owner,
        })
    }

    pub(super) fn candidate(&self, number: u32) -> Option<CachedPageBacking> {
        self.resident.lock_irqsave().as_ref()?.candidate(number)
    }

    // The caller holds this frame's bytes. Never wait for an editor here:
    // it may itself be trying to take the frame lock. Only membership and
    // the atomic layout/EOF sample are checked inside this critical section.
    pub(super) fn confirm_read(
        &self,
        number: u32,
        frame: &CachedPageBacking,
        readable_end: impl FnOnce() -> Option<usize>,
    ) -> Option<usize> {
        let mut slot = self.resident.lock_irqsave();
        let pages = slot.as_mut()?;
        let end = readable_end()?;
        pages.get(&number)?.matches_backing(frame).then_some(end)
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
