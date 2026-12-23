// SPDX-License-Identifier: MIT
//! Per-open handle numbers. Zero is invalid and the lowest free number wins.

use alloc::vec::Vec;
use core::mem;

use crate::compat::drm::runtime::{
    config::{EBUSY, ENOMEM},
    types::PiMutex,
};

/// Per-client, one-based handles with lowest-free-number reuse.
pub struct Handles<T>(PiMutex<Slots<T>>);

struct Slots<T> {
    entries: Vec<Option<T>>,
    first_free: usize,
}

impl<T> Default for Handles<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Handles<T> {
    pub(crate) const fn new() -> Self {
        Self(PiMutex::new(Slots {
            entries: Vec::new(),
            first_free: 0,
        }))
    }

    pub fn insert(&self, value: T) -> Result<u32, i32> {
        // Allocate outside the lock. Another opener may have filled the table
        // or freed a slot while we were allocating, so recheck on each pass.
        let mut spare = Vec::new();
        loop {
            let mut slots = self.0.lock();
            let index = slots.first_free;
            let handle = u32::try_from(index + 1).map_err(|_| -EBUSY)?;
            if index == slots.entries.len() {
                if index == slots.entries.capacity() {
                    if spare.capacity() <= index {
                        drop(slots);
                        spare
                            .try_reserve(index.saturating_mul(2).max(4))
                            .map_err(|_| -ENOMEM)?;
                        continue;
                    }
                    spare.append(&mut slots.entries);
                    mem::swap(&mut slots.entries, &mut spare);
                }
                slots.entries.push(Some(value));
            } else {
                slots.entries[index] = Some(value);
            }
            slots.first_free += 1;
            while slots
                .entries
                .get(slots.first_free)
                .is_some_and(Option::is_some)
            {
                slots.first_free += 1;
            }
            return Ok(handle);
        }
    }

    pub fn remove(&self, handle: u32) -> Option<T> {
        let index = handle.checked_sub(1)? as usize;
        let mut slots = self.0.lock();
        let value = slots.entries.get_mut(index)?.take()?;
        slots.first_free = slots.first_free.min(index);
        Some(value)
    }

    pub fn get(&self, handle: u32) -> Option<T>
    where
        T: Clone,
    {
        self.0
            .lock()
            .entries
            .get(handle.checked_sub(1)? as usize)?
            .clone()
    }

    /// Run a short operation on one occupied slot without changing its number.
    pub(crate) fn update<R>(&self, handle: u32, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        let mut slots = self.0.lock();
        Some(f(slots
            .entries
            .get_mut(handle.checked_sub(1)? as usize)?
            .as_mut()?))
    }

    /// All entries stay pinned together for a batch lookup.
    pub(crate) fn read<R>(&self, f: impl FnOnce(&[Option<T>]) -> R) -> R {
        f(&self.0.lock().entries)
    }

    /// Detach the entire table before final release invokes driver callbacks.
    pub(crate) fn drain(&self) -> impl Iterator<Item = (u32, T)> + use<T> {
        let mut slots = self.0.lock();
        slots.first_free = 0;
        mem::take(&mut slots.entries)
            .into_iter()
            .enumerate()
            .filter_map(|(index, value)| Some((index as u32 + 1, value?)))
    }
}
