// SPDX-License-Identifier: MIT
//! Per-file PRIME identity. Each cached handle retains one DMA-BUF file.

use alloc::vec::Vec;
use core::{cell::UnsafeCell, ptr::NonNull};

use drm_kapi::{
    config::ENOMEM,
    mutex::{mutex_lock, mutex_unlock},
    types::Mutex,
};

use crate::{
    drm_dma_buf_upstream::{dma_buf_put, get_dma_buf},
    drm_prime_upstream::DmaBuf,
};

#[derive(Default)]
pub(crate) struct PrimeCache {
    lock: UnsafeCell<Mutex>,
    entries: UnsafeCell<Entries>,
}

impl PrimeCache {
    /// Import and export can block. Serialize the entire lookup and publication
    /// with the sleepable file mutex, always outside the GEM slot lock.
    pub(crate) fn with_locked<R>(&self, f: impl FnOnce(&mut Entries) -> R) -> R {
        struct Unlock<'a>(&'a PrimeCache);
        impl Drop for Unlock<'_> {
            fn drop(&mut self) {
                // SAFETY: Created only after acquiring this mutex on the same task.
                unsafe { mutex_unlock(self.0.lock.get()) };
            }
        }
        // SAFETY: The default mutex has a clear owner word. The file stays
        // pinned during the call and only its mutex protects the entries.
        unsafe { mutex_lock(self.lock.get()) };
        let _unlock = Unlock(self);
        // SAFETY: The guard excludes all other users until the borrow ends.
        f(unsafe { &mut *self.entries.get() })
    }

    pub(crate) fn remove(&self, handle: u32) {
        // A final file put can run exporter callbacks. Do it after unlocking.
        drop(self.with_locked(|entries| entries.remove(handle)));
    }
}

struct BufferRef(NonNull<DmaBuf>);

impl Drop for BufferRef {
    fn drop(&mut self) {
        // SAFETY: Each entry owns exactly the file reference acquired on insert.
        unsafe { dma_buf_put(self.0.as_ptr()) };
    }
}

#[derive(Default)]
pub(crate) struct Entries {
    by_handle: Vec<(u32, BufferRef)>,
    // Multiple handles may export the same object. Keep all aliases indexed.
    by_buffer: Vec<(NonNull<DmaBuf>, u32)>,
}

impl Entries {
    pub(crate) fn buffer(&self, handle: u32) -> Option<NonNull<DmaBuf>> {
        let index = self
            .by_handle
            .binary_search_by_key(&handle, |entry| entry.0)
            .ok()?;
        Some(self.by_handle[index].1.0)
    }

    pub(crate) fn handle(&self, buffer: NonNull<DmaBuf>) -> Option<u32> {
        let index = self.by_buffer.partition_point(|entry| entry.0 < buffer);
        self.by_buffer
            .get(index)
            .filter(|entry| entry.0 == buffer)
            .map(|entry| entry.1)
    }

    /// Reserve both indices before creating a handle or exporting a buffer.
    pub(crate) fn reserve(&mut self) -> Result<(), i32> {
        self.by_handle.try_reserve(1).map_err(|_| -ENOMEM)?;
        self.by_buffer.try_reserve(1).map_err(|_| -ENOMEM)
    }

    /// # Safety
    /// The caller holds a live DMA-BUF reference and has reserved space for
    /// this previously uncached handle under the same file mutex.
    pub(crate) unsafe fn insert(&mut self, handle: u32, buffer: NonNull<DmaBuf>) {
        let index = self.by_handle.partition_point(|entry| entry.0 < handle);
        let key = (buffer, handle);
        let reverse = self.by_buffer.partition_point(|entry| *entry < key);
        // SAFETY: The caller retains the original reference during insertion.
        unsafe { get_dma_buf(buffer.as_ptr()) };
        self.by_handle.insert(index, (handle, BufferRef(buffer)));
        self.by_buffer.insert(reverse, key);
    }

    fn remove(&mut self, handle: u32) -> Option<BufferRef> {
        let index = self
            .by_handle
            .binary_search_by_key(&handle, |entry| entry.0)
            .ok()?;
        let key = (self.by_handle[index].1.0, handle);
        let reverse = self
            .by_buffer
            .binary_search(&key)
            .expect("paired PRIME indices");
        self.by_buffer.remove(reverse);
        Some(self.by_handle.remove(index).1)
    }
}
