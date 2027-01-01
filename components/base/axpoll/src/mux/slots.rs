//! Append-only storage with constant-time growth under a short lock.

use alloc::vec::Vec;
use core::{
    mem,
    ops::{Index, IndexMut},
};

use crate::ArmError;

const FIRST: usize = 8;
const EXTRA_LEVELS: usize = (usize::BITS - FIRST.ilog2() - 1) as usize;

/// Segments hold 8, 16, 32, ... entries. Owners recycle individual entries.
pub(crate) struct Slots<T> {
    // Small sources need no directory allocation.
    first: Vec<T>,
    extra: Vec<Vec<T>>,
    len: usize,
}

/// Keep this outside the lock scope so unused allocations are freed unlocked.
pub(crate) struct Spare<T> {
    directory: Vec<Vec<T>>,
    segment: Vec<T>,
}

impl<T> Default for Slots<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Slots<T> {
    pub(crate) const fn new() -> Self {
        Self {
            first: Vec::new(),
            extra: Vec::new(),
            len: 0,
        }
    }

    /// Under the lock, install at most one segment. On failure prepare the
    /// returned index outside the lock and retry, including the free-list check.
    pub(crate) fn ensure_room(&mut self, spare: &mut Spare<T>) -> Result<(), usize> {
        let index = self.len();
        let (level, _) = location(index).ok_or(index)?;
        if level == 0 {
            if self.first.capacity() < FIRST {
                if spare.segment.capacity() < FIRST {
                    return Err(index);
                }
                mem::swap(&mut self.first, &mut spare.segment);
            }
            return Ok(());
        }
        if level <= self.extra.len() {
            return Ok(());
        }
        if spare.segment.capacity() < FIRST << level {
            return Err(index);
        }
        if self.extra.is_empty() {
            if spare.directory.capacity() < EXTRA_LEVELS {
                return Err(index);
            }
            mem::swap(&mut self.extra, &mut spare.directory);
        }
        self.extra.push(mem::take(&mut spare.segment));
        Ok(())
    }

    /// Append once after successful `ensure_room` in the same critical section.
    pub(crate) fn push(&mut self, value: T) -> usize {
        let index = self.len();
        let (level, _) = location(index).expect("slot index exhausted");
        let segment = self.segment_mut(level).expect("missing slot segment");
        assert!(segment.len() < segment.capacity());
        segment.push(value);
        self.len += 1;
        index
    }

    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn get_mut(&mut self, index: usize) -> Option<&mut T> {
        let (level, offset) = location(index)?;
        self.segment_mut(level)?.get_mut(offset)
    }

    fn segment_mut(&mut self, level: usize) -> Option<&mut Vec<T>> {
        if level == 0 {
            Some(&mut self.first)
        } else {
            self.extra.get_mut(level - 1)
        }
    }
}

impl<T> Spare<T> {
    pub(crate) const fn new() -> Self {
        Self {
            directory: Vec::new(),
            segment: Vec::new(),
        }
    }

    /// Allocate without holding the owner's lock, including on retry.
    pub(crate) fn prepare(&mut self, index: usize) -> Result<(), ArmError> {
        let (level, _) = location(index).ok_or(ArmError)?;
        if level == 1 {
            self.directory
                .try_reserve_exact(EXTRA_LEVELS)
                .map_err(|_| ArmError)?;
        }
        self.segment
            .try_reserve_exact(FIRST << level)
            .map_err(|_| ArmError)
    }
}

impl<T> Index<usize> for Slots<T> {
    type Output = T;

    fn index(&self, index: usize) -> &T {
        let (level, offset) = location(index).expect("invalid slot index");
        if level == 0 {
            &self.first[offset]
        } else {
            &self.extra[level - 1][offset]
        }
    }
}

impl<T> IndexMut<usize> for Slots<T> {
    fn index_mut(&mut self, index: usize) -> &mut T {
        self.get_mut(index).expect("invalid slot index")
    }
}

fn location(index: usize) -> Option<(usize, usize)> {
    // Bias the start of every segment to a power of two.
    let biased = index.checked_add(FIRST)?;
    let level = (biased.ilog2() - FIRST.ilog2()) as usize;
    Some((level, biased - (FIRST << level)))
}
