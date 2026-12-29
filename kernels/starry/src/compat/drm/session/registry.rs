// SPDX-License-Identifier: MIT
//! Device and master object numbers. Callers hold the corresponding device
//! mutex through lookup and reference acquisition.

use alloc::{boxed::Box, collections::BTreeMap};
use core::ptr::NonNull;

use crate::compat::drm::runtime::config::ENOSPC;

type Entries<T> = BTreeMap<u32, Option<NonNull<T>>>;

/// A missing entry is free. A present entry without a pointer reserves its
/// number before publication or until an authenticated file closes.
/// The nullable box lets zero-initialized DRM owners start with no allocation.
#[repr(transparent)]
pub(crate) struct Registry<T>(Option<Box<Entries<T>>>);

impl<T> Registry<T> {
    pub(crate) fn insert(&mut self, object: *mut T) -> Result<i32, i32> {
        let entries = self.0.get_or_insert_with(Box::default);
        let mut id = 1;
        for &key in entries.keys() {
            if key != id {
                break;
            }
            id += 1;
        }
        let number = i32::try_from(id).map_err(|_| -ENOSPC)?;
        entries.insert(id, NonNull::new(object));
        Ok(number)
    }

    pub(crate) fn replace(&mut self, id: u32, object: *mut T) {
        if let Some(slot) = self.0.as_mut().and_then(|entries| entries.get_mut(&id)) {
            *slot = NonNull::new(object);
        }
    }

    pub(crate) fn get(&self, id: u32) -> *mut T {
        self.0
            .as_ref()
            .and_then(|entries| *entries.get(&id)?)
            .map_or(core::ptr::null_mut(), NonNull::as_ptr)
    }

    pub(crate) fn remove(&mut self, id: u32) {
        if let Some(entries) = &mut self.0 {
            entries.remove(&id);
            if entries.is_empty() {
                self.0 = None;
            }
        }
    }

    pub(crate) fn published(&self) -> impl Iterator<Item = (u32, *mut T)> + '_ {
        self.0
            .iter()
            .flat_map(|entries| entries.iter())
            .filter_map(|(&id, value)| value.map(|ptr| (id, ptr.as_ptr())))
    }

    pub(crate) fn clear(&mut self) {
        self.0 = None;
    }
}
