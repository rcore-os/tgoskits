// SPDX-License-Identifier: MIT
//! Device-local GEM mmap offsets, measured in pages.

use alloc::vec::Vec;
use core::{mem, ptr::NonNull, sync::atomic::Ordering};

use crate::compat::drm::{
    buffer::{
        gem::{drm_gem_object_get, drm_gem_object_lookup, drm_gem_object_put, has_gem_handle},
        gem_types::DrmGemObject,
    },
    runtime::{
        config::{EACCES, EINVAL, ENODEV, ENOMEM, ENOSPC, PAGE_SIZE},
        memory::kref_get_unless_zero,
        types::PiMutex,
    },
    session::{file::OpenFile, file_types::DrmFile},
};

// Linux reserves the first 4 GiB for legacy mappings on 64-bit targets.
const FIRST: u64 = (u32::MAX as u64 >> 12) + 1;
const END: u64 = FIRST + (u32::MAX as u64 >> 12) * 256;

struct Entry {
    start: u64,
    end: u64,
    object: NonNull<DrmGemObject>,
}

#[derive(Default)]
pub(crate) struct Offsets(PiMutex<Vec<Entry>>);

/// Prefer extending the last range. Once the tail fills, reuse interior gaps.
fn vacant(entries: &[Entry], pages: u64) -> Result<(usize, u64), i32> {
    let tail = entries.last().map_or(FIRST, |entry| entry.end);
    if pages <= END - tail {
        return Ok((entries.len(), tail));
    }
    let mut start = FIRST;
    for (index, entry) in entries.iter().enumerate() {
        if pages <= entry.start - start {
            return Ok((index, start));
        }
        start = entry.end;
    }
    Err(-ENOSPC)
}

impl Offsets {
    /// # Safety
    /// The caller pins the object and removes its entry before freeing it.
    unsafe fn insert(&self, object: NonNull<DrmGemObject>, pages: u64) -> Result<u64, i32> {
        if pages == 0 {
            return Err(-EINVAL);
        }
        // SAFETY: The caller pins the object. Only this index writes its offset.
        let offset = unsafe { &(*object.as_ptr()).mmap_page };
        let mut spare = Vec::new();
        loop {
            let mut entries = self.0.lock();
            let current = offset.load(Ordering::Relaxed);
            if current != 0 {
                return Ok(current);
            }
            let (index, start) = vacant(&entries, pages)?;
            if entries.len() == entries.capacity() {
                if spare.capacity() <= entries.len() {
                    let capacity = entries.len().saturating_mul(2).max(4);
                    drop(entries);
                    spare.try_reserve(capacity).map_err(|_| -ENOMEM)?;
                    continue;
                }
                spare.append(&mut entries);
                mem::swap(&mut *entries, &mut spare);
            }
            entries.insert(
                index,
                Entry {
                    start,
                    end: start + pages,
                    object,
                },
            );
            offset.store(start, Ordering::Release);
            return Ok(start);
        }
    }

    /// # Safety
    /// The object belongs to this device and its storage is still live.
    unsafe fn remove(&self, object: NonNull<DrmGemObject>) {
        let mut entries = self.0.lock();
        // SAFETY: Removal precedes deallocation and is serialized with lookup.
        let start = unsafe { (*object.as_ptr()).mmap_page.swap(0, Ordering::AcqRel) };
        if start != 0 {
            let index = entries
                .binary_search_by_key(&start, |entry| entry.start)
                .expect("published offset has a device entry");
            debug_assert_eq!(entries[index].object, object);
            entries.remove(index);
        }
    }

    /// Pin before unlocking. A final put may already be waiting to remove
    /// the entry with a zero reference count. Never resurrect that object.
    fn lookup(&self, page: u64, pages: u64) -> Option<(GemPin, u64)> {
        let entries = self.0.lock();
        let index = entries
            .partition_point(|entry| entry.start <= page)
            .checked_sub(1)?;
        let entry = &entries[index];
        if pages == 0 || page.checked_add(pages)? > entry.end {
            return None;
        }
        // SAFETY: The destructor acquires this same lock before freeing storage.
        let pinned = unsafe { kref_get_unless_zero(&(*entry.object.as_ptr()).refcount) };
        pinned.then(|| (GemPin(entry.object), page - entry.start))
    }
}

/// A live GEM reference held independently of the exporting file.
pub struct GemPin(NonNull<DrmGemObject>);

impl GemPin {
    /// Take ownership of an existing GEM reference without incrementing it.
    ///
    /// # Safety
    /// The caller must transfer one live reference and never release it again.
    pub unsafe fn from_owned(object: NonNull<DrmGemObject>) -> Self {
        Self(object)
    }

    /// Take an independent reference while the handle is still published.
    pub fn lookup(open: &OpenFile, handle: u32) -> Option<Self> {
        // SAFETY: The client outlives lookup, which transfers one owned reference.
        NonNull::new(unsafe { drm_gem_object_lookup(open.as_ptr(), handle) }).map(Self)
    }

    /// # Safety
    /// The caller must hold a live reference until this call returns.
    pub unsafe fn acquire(object: NonNull<DrmGemObject>) -> Self {
        // SAFETY: The caller pins the object while we acquire a reference.
        unsafe { drm_gem_object_get(object.as_ptr()) };
        Self(object)
    }

    pub fn as_ptr(&self) -> *mut DrmGemObject {
        self.0.as_ptr()
    }
}

impl Drop for GemPin {
    fn drop(&mut self) {
        // SAFETY: Both constructors transfer exactly one live reference.
        unsafe { drm_gem_object_put(self.as_ptr()) };
    }
}

/// Return the object's stable byte offset on its device.
///
/// # Safety
/// The caller keeps the object and its device alive.
pub unsafe fn mmap_offset(obj: *mut DrmGemObject) -> Result<u64, i32> {
    let object = NonNull::new(obj).ok_or(-EINVAL)?;
    // SAFETY: The caller pins the object and its device. Object teardown
    // removes the entry before releasing the backing storage.
    unsafe {
        let dev = (*obj).dev;
        if dev.is_null() {
            return Err(-EINVAL);
        }
        let offsets = (*dev).offsets.as_deref().ok_or(-EINVAL)?;
        let page = offsets.insert(object, ((*obj).size / PAGE_SIZE) as u64)?;
        Ok(page * PAGE_SIZE as u64)
    }
}

/// # Safety
/// The object and device must remain allocated until removal completes.
pub(crate) unsafe fn drm_gem_free_mmap_offset(obj: *mut DrmGemObject) {
    let Some(object) = NonNull::new(obj) else {
        return;
    };
    // SAFETY: Object teardown precedes device teardown.
    unsafe {
        let dev = (*obj).dev;
        if !dev.is_null()
            && let Some(offsets) = (*dev).offsets.as_deref()
        {
            offsets.remove(object);
        }
    }
}

/// Resolve a DRM file offset and pin the corresponding object. The second
/// return value is the byte offset from the start of that object.
///
/// # Safety
/// The caller pins the open file and its device throughout lookup.
pub unsafe fn lookup(
    file: NonNull<DrmFile>,
    offset: u64,
    length: u64,
) -> Result<(GemPin, u64), i32> {
    let page_size = PAGE_SIZE as u64;
    if !offset.is_multiple_of(page_size) || !length.is_multiple_of(page_size) {
        return Err(-EINVAL);
    }
    // SAFETY: The open file pins the minor and device. Only initialized
    // devices publish a table, and release waits for open files to close.
    let offsets = unsafe {
        let minor = (*file.as_ptr()).minor;
        if minor.is_null() {
            return Err(-EINVAL);
        }
        let dev = (*minor).dev;
        if dev.is_null() {
            return Err(-ENODEV);
        }
        (*dev).offsets.as_deref().ok_or(-ENODEV)?
    };
    let (pin, relative) = offsets
        .lookup(offset / page_size, length / page_size)
        .ok_or(-EINVAL)?;
    // SAFETY: The lookup reference and open file outlive this check.
    if !unsafe { has_gem_handle(file.as_ptr(), pin.as_ptr()) } {
        return Err(-EACCES);
    }
    Ok((pin, relative * page_size))
}
