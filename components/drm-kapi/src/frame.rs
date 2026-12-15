// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Physical frame identities for PRIME scatter-gather tables.

use alloc::alloc::{alloc, alloc_zeroed, dealloc};
use core::{
    cell::UnsafeCell,
    ffi::{c_ulong, c_void},
    hint::spin_loop,
    ptr,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use crate::{
    config::{PAGE_SHIFT, PAGE_SIZE},
    kernel_services::ProviderSlot,
    types::Page,
};

const PAGE_MAGIC: u64 = 0x544b_5041_4745_7631;

/// Kernel-owned address conversions used by the scatter-gather frame registry.
///
/// These are Rust-only callbacks: the provider is installed by the hosting
/// kernel, and is not part of the LinuxKPI C ABI.
pub struct MemoryAddressOps {
    /// Translate a kernel virtual address to its device-visible physical
    /// address. Return `None` when the address is not translatable.
    pub virt_to_phys: fn(address: *const u8) -> Option<u64>,
    /// Return the kernel direct-map alias for a physical frame, or `None` when
    /// the frame is outside the direct map.
    pub phys_to_virt: fn(physical: u64) -> Option<*mut u8>,
}

static MEMORY_ADDRESS: ProviderSlot<MemoryAddressOps> = ProviderSlot::new();

/// Install the hosting kernel's virtual/physical address operations.
pub fn install_memory_address_ops(ops: &'static MemoryAddressOps) -> Result<(), &'static str> {
    MEMORY_ADDRESS.install(ops)
}

const PAGE_LAYOUT: core::alloc::Layout =
    match core::alloc::Layout::from_size_align(PAGE_SIZE, PAGE_SIZE) {
        Ok(layout) => layout,
        Err(_) => panic!("invalid page allocation layout"),
    };

struct SpinLock<T> {
    held: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: `SpinLock` owns the inner value `T` exclusively; transferring ownership
// to another thread is safe as long as `T` can be sent across threads.
unsafe impl<T: Send> Send for SpinLock<T> {}
// SAFETY: Mutual exclusion is guaranteed by the `held` atomic flag with Acquire/Release
// ordering, granting exclusive `&mut T` access to at most one guard at any time.
// Thus sharing `&SpinLock<T>` across threads requires only `T: Send`.
unsafe impl<T: Send> Sync for SpinLock<T> {}

impl<T> SpinLock<T> {
    const fn new(value: T) -> Self {
        Self {
            held: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    fn lock(&self) -> SpinLockGuard<'_, T> {
        while self
            .held
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            spin_loop();
        }
        SpinLockGuard { lock: self }
    }
}

struct SpinLockGuard<'a, T> {
    lock: &'a SpinLock<T>,
}

impl<T> core::ops::Deref for SpinLockGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        // SAFETY: The guard acquired the lock with Acquire ordering in `SpinLock::lock`
        // and holds it until dropped, ensuring exclusive read access to `value`.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> core::ops::DerefMut for SpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: The guard acquired the lock with Acquire ordering in `SpinLock::lock`
        // and holds it until dropped, ensuring exclusive mutable access to `value`.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for SpinLockGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.held.store(false, Ordering::Release);
    }
}

/// Ordinary page: owns its own `PAGE_LAYOUT` allocation.
const PAGE_KIND_OWNED: u8 = 0;
/// Head subpage of a contiguous `alloc_pages(order > 0)` block; owns `block`.
const PAGE_KIND_COMPOUND_HEAD: u8 = 1;
/// Non-head subpage of a compound block; memory belongs to the head.
const PAGE_KIND_COMPOUND_TAIL: u8 = 2;
/// Pinned frame of another owner (user memory); never freed here.
const PAGE_KIND_FOREIGN: u8 = 3;
/// Largest order accepted by `alloc_pages()` (Linux MAX_PAGE_ORDER on x86_64).
const MAX_PAGE_ORDER: u32 = 10;
/// Linux `___GFP_DIRECT_RECLAIM_BIT` in the reference configuration.
const GFP_DIRECT_RECLAIM: u32 = 1 << 10;

#[repr(C)]
struct PageRecord {
    magic: u64,
    address: *mut u8,
    physical: usize,
    refs: AtomicUsize,

    next: *mut PageRecord,
    kind: u8,
    order: u32,
    block: *mut u8,
}

// SAFETY: `PageRecord` instances are synchronized via the atomic reference count and protected by the `PAGE_REGISTRY` spinlock during list
// mutation. Raw pointers (`address`, `block`) refer to heap-allocated or pinned
// page frames that are thread-safe to transfer across threads.
unsafe impl Send for PageRecord {}

#[derive(Default)]
struct PageRegistry {
    first: *mut PageRecord,
    count: usize,
}

// SAFETY: `PageRegistry` is exclusively accessed while holding the global `PAGE_REGISTRY`
// spinlock, ensuring no data races when moving registry pointers across threads.
unsafe impl Send for PageRegistry {}

static PAGE_REGISTRY: SpinLock<PageRegistry> = SpinLock::new(PageRegistry {
    first: ptr::null_mut(),
    count: 0,
});

/// Allocate and initialize a single heap object of type `T`.
///
/// # Safety
/// The caller assumes ownership of the raw allocation. The returned pointer,
/// if non-null, must eventually be deallocated with [`free_object`] using the
/// same type `T`.
unsafe fn alloc_object<T>(value: T) -> *mut T {
    let layout = core::alloc::Layout::new::<T>();
    // SAFETY: `layout` is non-zero-sized if `T` is not a ZST, and properly describes `T`'s size and alignment.
    let object = unsafe { alloc(layout) }.cast::<T>();
    if object.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: `object` is verified non-null from `alloc`, properly aligned and writable for `T`.
    unsafe { object.write(value) };
    object
}

/// Drop and deallocate an object previously allocated with [`alloc_object`].
///
/// # Safety
/// If non-null, `object` must point to a live, valid, unaliased instance of `T`
/// allocated via [`alloc_object::<T>`].
unsafe fn free_object<T>(object: *mut T) {
    if object.is_null() {
        return;
    }
    // SAFETY: `object` is verified non-null and was allocated with `Layout::new::<T>()`.
    // Dropping in place runs destructors before deallocating the memory.
    unsafe {
        ptr::drop_in_place(object);
        dealloc(object.cast(), core::alloc::Layout::new::<T>());
    }
}

fn phys_addr(address: *mut u8) -> Option<usize> {
    if let Some(ops) = MEMORY_ADDRESS.get() {
        return (ops.virt_to_phys)(address).and_then(|physical| usize::try_from(physical).ok());
    }

    #[cfg(all(test, not(target_os = "none")))]
    {
        // Host-only unit models have no target page tables. The pointer is
        // used only as an identity within that model, never as hardware PFN
        // evidence.
        Some(address as usize)
    }
    #[cfg(not(all(test, not(target_os = "none"))))]
    {
        None
    }
}

/// Allocate a zeroed page and register it in the global page registry.
///
/// # Safety
/// Release the returned reference with [`put_page`].
unsafe fn alloc_page() -> *mut Page {
    // SAFETY: `PAGE_LAYOUT` specifies a valid page-sized and page-aligned allocation layout.
    let address = unsafe { alloc_zeroed(PAGE_LAYOUT) };
    if address.is_null() {
        return ptr::null_mut();
    }

    let Some(physical) = phys_addr(address) else {
        // SAFETY: `address` was allocated above with `PAGE_LAYOUT` and has not yet been used.
        unsafe { dealloc(address, PAGE_LAYOUT) };
        return ptr::null_mut();
    };
    // SAFETY: Allocating a new `PageRecord` object with owned heap backing.
    let record = unsafe {
        alloc_object(PageRecord {
            magic: PAGE_MAGIC,
            address,
            physical,
            refs: AtomicUsize::new(1),

            next: ptr::null_mut(),
            kind: PAGE_KIND_OWNED,
            order: 0,
            block: ptr::null_mut(),
        })
    };
    if record.is_null() {
        // SAFETY: `address` was allocated above with `PAGE_LAYOUT` and must be deallocated on failure.
        unsafe { dealloc(address, PAGE_LAYOUT) };
        return ptr::null_mut();
    }

    {
        let mut registry = PAGE_REGISTRY.lock();
        let mut current = registry.first;
        while !current.is_null() {
            // SAFETY: `current` is non-null and points to a registered `PageRecord` while holding `PAGE_REGISTRY` lock.
            if unsafe { (*current).physical >> PAGE_SHIFT } == physical >> PAGE_SHIFT {
                drop(registry);
                // SAFETY: On duplicate detection, free both the newly allocated page frame and the record.
                unsafe {
                    dealloc(address, PAGE_LAYOUT);
                    free_object(record);
                }
                return ptr::null_mut();
            }
            // SAFETY: `current` is non-null and points to a valid `PageRecord` in the intrusive list.
            current = unsafe { (*current).next };
        }
        // SAFETY: `record` is a valid, freshly allocated `PageRecord` being linked into `PAGE_REGISTRY`.
        unsafe { (*record).next = registry.first };
        registry.first = record;
        registry.count += 1;
    }
    record.cast::<Page>()
}

fn find_record(registry: &PageRegistry, page: *const Page) -> *mut PageRecord {
    if page.is_null() {
        return ptr::null_mut();
    }
    let mut current = registry.first;
    while !current.is_null() {
        if current.cast::<Page>() == page.cast_mut() {
            return current;
        }
        // SAFETY: `current` is non-null and points to a valid `PageRecord` in the list guarded by `registry`.
        current = unsafe { (*current).next };
    }
    ptr::null_mut()
}

/// Try to resolve a page identity registered by the scatter-gather frame registry.
///
/// # Safety
/// `page` must be null or a live page pointer from this module; its owning
/// reference must remain held for the duration of the lookup.
pub unsafe fn try_page_to_phys(page: *const Page) -> Option<usize> {
    let registry = PAGE_REGISTRY.lock();
    let record = find_record(&registry, page);
    if record.is_null() {
        None
    } else {
        // SAFETY: `record` was found in `PAGE_REGISTRY` for the valid `page`, so it is non-null and valid.
        Some(unsafe { (*record).physical })
    }
}

/// Bridge called by `linux::page::page_to_pfn` and the scatterlist iterator.
///
/// # Safety
/// `page` must be a live page pointer registered by this module, with an
/// owning reference held for the duration of the lookup.
pub unsafe fn page_to_phys(page: *const Page) -> usize {
    // SAFETY: Forwarding `page` to `try_page_to_phys` under the caller's guarantee of a live registered Page.
    unsafe { try_page_to_phys(page) }.expect("page_to_phys received an unregistered Page")
}

/// Bridge called by the source-derived PFN-to-page path.
pub fn pfn_to_page(pfn: c_ulong) -> *mut Page {
    let registry = PAGE_REGISTRY.lock();
    let mut current = registry.first;
    while !current.is_null() {
        // SAFETY: `current` is non-null and points to a registered `PageRecord` while holding `PAGE_REGISTRY` lock.
        if unsafe { ((*current).physical >> PAGE_SHIFT) as c_ulong } == pfn {
            return current.cast::<Page>();
        }
        // SAFETY: `current` is non-null and points to a valid `PageRecord` in the list.
        current = unsafe { (*current).next };
    }
    ptr::null_mut()
}

/// Bridge called by `linux::highmem::kmap_local_page`.
///
/// # Safety
/// `page` must be a live page pointer registered by this module, with an
/// owning reference held for the duration of the lookup.
pub unsafe fn page_address(page: *mut Page) -> *mut c_void {
    let registry = PAGE_REGISTRY.lock();
    let record = find_record(&registry, page);
    assert!(
        !record.is_null(),
        "page_address received an unregistered Page"
    );
    // SAFETY: `record` was verified non-null by the assertion above and points to a registered `PageRecord`.
    unsafe { (*record).address.cast() }
}

/// Increment the Linux page reference count.
///
/// # Safety
/// `page` must be a live page pointer registered by this module, and the
/// caller must already hold a reference that prevents its final release.
pub unsafe fn get_page(page: *mut Page) {
    let registry = PAGE_REGISTRY.lock();
    let record = find_record(&registry, page);
    assert!(!record.is_null(), "get_page received an unregistered Page");
    // SAFETY: `record` was verified non-null by the assertion above and points to a registered `PageRecord`; atomic refcount increment is safe.
    let old = unsafe { (*record).refs.fetch_add(1, Ordering::Relaxed) };
    assert!(
        old != 0 && old != usize::MAX,
        "invalid page reference count"
    );
}

/// Decrement a Linux page reference and free backing storage on the last put.
///
/// # Safety
/// `page` must be null or a registered base-page pointer for which the caller
/// owns one reference. Do not call this for a compound-page member; release a
/// compound allocation with `free_pages` instead.
pub unsafe fn put_page(page: *mut Page) {
    if page.is_null() {
        return;
    }
    let mut free = false;
    let record = {
        let mut registry = PAGE_REGISTRY.lock();
        let mut link = &mut registry.first as *mut *mut PageRecord;
        // SAFETY: `link` points to `&mut registry.first`, a valid pointer while `PAGE_REGISTRY` is locked.
        let mut current = unsafe { *link };
        while !current.is_null() && current.cast::<Page>() != page {
            // SAFETY: `current` is non-null, so `(*current).next` is within the valid `PageRecord` allocation.
            link = unsafe { ptr::addr_of_mut!((*current).next) };
            // SAFETY: `link` points to `(*current).next`, valid to read.
            current = unsafe { *link };
        }
        assert!(!current.is_null(), "put_page received an unregistered Page");
        let record = current;
        // SAFETY: `record` is non-null, pointing to the registered `PageRecord` found in the list.
        let kind = unsafe { (*record).kind };
        assert!(
            kind == PAGE_KIND_OWNED || kind == PAGE_KIND_FOREIGN,
            "compound page subpages are released only by __free_pages"
        );
        // SAFETY: `record` is non-null and its atomic refcount is decremented.
        let old = unsafe { (*record).refs.fetch_sub(1, Ordering::AcqRel) };
        assert!(old != 0, "page reference underflow");
        if old == 1 {
            // SAFETY: Unlinking `record` from the registry list while holding `PAGE_REGISTRY` lock.
            unsafe { *link = (*record).next };
            registry.count -= 1;
            free = true;
        }
        record
    };
    if free {
        // SAFETY: `record` was unlinked above and the last reference was dropped.
        let kind = unsafe { (*record).kind };
        // SAFETY: Zeroing magic, deallocating owned page frame if `PAGE_KIND_OWNED`, and freeing the record object.
        unsafe {
            (*record).magic = 0;
            // A foreign record only describes frames owned by another subsystem.
            if kind == PAGE_KIND_OWNED {
                dealloc((*record).address, PAGE_LAYOUT);
            }
            free_object(record);
        }
    }
}

/// Linux `alloc_pages(gfp, order)`: returns `2^order` physically contiguous,
/// zeroed pages. Non-reclaiming allocations fail closed, as the global
/// allocator cannot honour them. Returns NULL when the block is not
/// physically contiguous, so the caller can fall back to a smaller order.
///
/// # Safety
/// Any non-null result is an owned allocation. Keep each returned page pointer
/// within the allocation's lifetime, and release the allocation exactly once
/// with [`free_pages`] using the same `order`; individual members of an
/// order-greater-than-zero allocation must not be released separately.
pub unsafe fn alloc_pages(gfp: u32, order: u32) -> *mut Page {
    if gfp & GFP_DIRECT_RECLAIM == 0 || order > MAX_PAGE_ORDER {
        return ptr::null_mut();
    }
    if order == 0 {
        // SAFETY: The caller takes ownership of the new page.
        return unsafe { alloc_page() };
    }
    let count = 1usize << order;
    let bytes = PAGE_SIZE << order;
    let Ok(layout) = core::alloc::Layout::from_size_align(bytes, PAGE_SIZE) else {
        return ptr::null_mut();
    };
    // SAFETY: `layout` has valid size (`bytes`) and alignment (`PAGE_SIZE`).
    let block = unsafe { alloc_zeroed(layout) };
    if block.is_null() {
        return ptr::null_mut();
    }
    let Some(base_physical) = phys_addr(block) else {
        // SAFETY: `block` was allocated above with `layout` and must be freed on failure.
        unsafe { dealloc(block, layout) };
        return ptr::null_mut();
    };
    let contiguous = (0..count).all(|index| {
        // SAFETY: `index < count`, so `index * PAGE_SIZE < bytes`, within the allocated `block`.
        phys_addr(unsafe { block.add(index * PAGE_SIZE) }).is_some_and(|physical| {
            base_physical
                .checked_add(index * PAGE_SIZE)
                .is_some_and(|expected| physical == expected)
        })
    });
    if !contiguous {
        // SAFETY: `block` was allocated above with `layout` and must be freed on non-contiguous frames.
        unsafe { dealloc(block, layout) };
        return ptr::null_mut();
    }

    let mut records = alloc::vec::Vec::with_capacity(count);
    for index in 0..count {
        // SAFETY: Allocating a `PageRecord` for each subpage within the contiguous allocation `block`.
        let record = unsafe {
            alloc_object(PageRecord {
                magic: PAGE_MAGIC,
                address: block.add(index * PAGE_SIZE),
                physical: base_physical + index * PAGE_SIZE,
                refs: AtomicUsize::new(1),

                next: ptr::null_mut(),
                kind: if index == 0 {
                    PAGE_KIND_COMPOUND_HEAD
                } else {
                    PAGE_KIND_COMPOUND_TAIL
                },
                order: if index == 0 { order } else { 0 },
                block: if index == 0 { block } else { ptr::null_mut() },
            })
        };
        if record.is_null() {
            for created in records {
                // SAFETY: Clean up previously created `PageRecord`s on allocation failure.
                unsafe { free_object(created) };
            }
            // SAFETY: Clean up the backing memory block on allocation failure.
            unsafe { dealloc(block, layout) };
            return ptr::null_mut();
        }
        records.push(record);
    }

    let mut registry = PAGE_REGISTRY.lock();
    let duplicate = records.iter().any(|record| {
        // SAFETY: `*record` is valid and points to a freshly allocated `PageRecord`.
        let physical = unsafe { (**record).physical };
        let mut current = registry.first;
        while !current.is_null() {
            // SAFETY: `current` is non-null and points to a registered `PageRecord` while holding `PAGE_REGISTRY` lock.
            if unsafe { (*current).physical } == physical {
                return true;
            }
            // SAFETY: `current` is non-null and points to a valid `PageRecord`.
            current = unsafe { (*current).next };
        }
        false
    });
    if duplicate {
        drop(registry);
        for record in records {
            // SAFETY: Clean up allocated `PageRecord` objects on duplicate detection.
            unsafe { free_object(record) };
        }
        // SAFETY: Clean up the backing memory block on duplicate detection.
        unsafe { dealloc(block, layout) };
        return ptr::null_mut();
    }
    for record in &records {
        // SAFETY: Linking the freshly allocated `record` into `PAGE_REGISTRY` while holding the lock.
        unsafe { (**record).next = registry.first };
        registry.first = *record;
        registry.count += 1;
    }
    records[0].cast::<Page>()
}

/// Linux `__free_pages(page, order)`. The page must be the head returned by
/// [`alloc_pages`] with no outstanding references besides the allocation's
/// own; the whole block is released together.
///
/// # Safety
/// `page` must be a live page from [`alloc_pages`] with the same `order`.
pub unsafe fn free_pages(page: *mut Page, order: u32) {
    if page.is_null() {
        return;
    }
    if order == 0 {
        // SAFETY: Order-0 pages are single pages freed via `put_page`.
        unsafe { put_page(page) };
        return;
    }
    let mut registry = PAGE_REGISTRY.lock();
    let head = find_record(&registry, page);
    assert!(
        !head.is_null(),
        "__free_pages received an unregistered Page"
    );
    assert!(
        // SAFETY: `head` is non-null and was verified present in `PAGE_REGISTRY`.
        unsafe { (*head).kind == PAGE_KIND_COMPOUND_HEAD && (*head).order == order },
        "__free_pages order does not match the allocation"
    );
    assert!(
        // SAFETY: `head` is non-null; reading atomic ref count is safe.
        unsafe { (*head).refs.load(Ordering::Acquire) } == 1,
        "__free_pages on a referenced compound page"
    );
    // SAFETY: `head` is non-null; `block` was stored when `alloc_pages` created the compound head.
    let block = unsafe { (*head).block };
    // SAFETY: `head` is non-null; reading `physical` address of compound allocation.
    let head_physical = unsafe { (*head).physical };
    let count = 1usize << order;
    let mut released = alloc::vec::Vec::with_capacity(count);
    for index in 0..count {
        let physical = head_physical + index * PAGE_SIZE;
        let mut link = &mut registry.first as *mut *mut PageRecord;
        // SAFETY: `link` points to `&mut registry.first`, a valid pointer while `PAGE_REGISTRY` is locked.
        let mut current = unsafe { *link };
        // SAFETY: `current` is non-null, pointing to a live `PageRecord` in `PAGE_REGISTRY`.
        while !current.is_null() && unsafe { (*current).physical } != physical {
            // SAFETY: `current` is non-null and points to a valid `PageRecord`.
            link = unsafe { ptr::addr_of_mut!((*current).next) };
            // SAFETY: `link` points to `(*current).next`.
            current = unsafe { *link };
        }
        assert!(
            !current.is_null(),
            "compound page subpage missing from registry"
        );
        // SAFETY: Unlinking `current` from the registry list while holding `PAGE_REGISTRY` lock.
        unsafe { *link = (*current).next };
        registry.count -= 1;
        released.push(current);
    }
    drop(registry);
    let layout = core::alloc::Layout::from_size_align(PAGE_SIZE << order, PAGE_SIZE)
        .expect("compound page layout");
    // SAFETY: `block` was allocated with `layout` in `alloc_pages`. All subpage records
    // in `released` have been unlinked from `PAGE_REGISTRY` and their references dropped.
    unsafe {
        dealloc(block, layout);
        for record in released {
            (*record).magic = 0;
            free_object(record);
        }
    }
}

/// Return the registered page for a physical frame, taking one reference. A
/// frame that has no record yet becomes a `FOREIGN` record for the duration of
/// the pin; the frame itself stays owned by its original allocator. Compound
/// allocation members are not pinnable individually and return null because
/// their references are released only by `free_pages` on the head.
///
/// # Safety
/// `physical` must identify a live RAM frame that remains allocated and
/// accessible through the installed direct map for as long as the returned
/// page reference is held. A non-null result is one owned page reference and
/// must be released with [`put_page`]; this function does not acquire ownership
/// of the underlying frame.
pub unsafe fn pin_physical_frame(physical: usize) -> *mut Page {
    let frame = physical & !(PAGE_SIZE - 1);
    {
        let registry = PAGE_REGISTRY.lock();
        let mut current = registry.first;
        while !current.is_null() {
            // SAFETY: `current` is non-null and points to a registered `PageRecord` while holding `PAGE_REGISTRY` lock.
            if unsafe { (*current).physical } == frame {
                // SAFETY: `current` is non-null and points to a registered `PageRecord`.
                let kind = unsafe { (*current).kind };
                if kind != PAGE_KIND_OWNED && kind != PAGE_KIND_FOREIGN {
                    return ptr::null_mut();
                }
                // SAFETY: Atomic refcount increment on a live registered `PageRecord`.
                unsafe { (*current).refs.fetch_add(1, Ordering::AcqRel) };
                return current.cast::<Page>();
            }
            // SAFETY: `current` is non-null and points to a valid `PageRecord`.
            current = unsafe { (*current).next };
        }
    }
    let address = direct_map_address(frame);
    if address.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: Allocating a `PageRecord` of kind `PAGE_KIND_FOREIGN` for the pinned frame.
    let record = unsafe {
        alloc_object(PageRecord {
            magic: PAGE_MAGIC,
            address,
            physical: frame,
            refs: AtomicUsize::new(1),

            next: ptr::null_mut(),
            kind: PAGE_KIND_FOREIGN,
            order: 0,
            block: ptr::null_mut(),
        })
    };
    if record.is_null() {
        return ptr::null_mut();
    }
    let mut registry = PAGE_REGISTRY.lock();
    let mut current = registry.first;
    while !current.is_null() {
        // SAFETY: `current` is non-null and points to a registered `PageRecord` while holding `PAGE_REGISTRY` lock.
        if unsafe { (*current).physical } == frame {
            // Lost a race with another pin of the same frame; use that record.
            // SAFETY: Atomic refcount increment on the existing live `PageRecord`.
            unsafe { (*current).refs.fetch_add(1, Ordering::AcqRel) };
            drop(registry);
            // SAFETY: Free the duplicate `record` allocated above.
            unsafe { free_object(record) };
            return current.cast::<Page>();
        }
        // SAFETY: `current` is non-null and points to a valid `PageRecord`.
        current = unsafe { (*current).next };
    }
    // SAFETY: Linking the new `record` into `PAGE_REGISTRY` while holding the lock.
    unsafe { (*record).next = registry.first };
    registry.first = record;
    registry.count += 1;
    record.cast::<Page>()
}

/// Kernel direct-map alias of a physical frame.
fn direct_map_address(physical: usize) -> *mut u8 {
    if let Some(ops) = MEMORY_ADDRESS.get() {
        return u64::try_from(physical)
            .ok()
            .and_then(|physical| (ops.phys_to_virt)(physical))
            .filter(|address| !address.is_null())
            .unwrap_or(ptr::null_mut());
    }

    #[cfg(all(test, not(target_os = "none")))]
    {
        physical as *mut u8
    }
    #[cfg(not(all(test, not(target_os = "none"))))]
    {
        ptr::null_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_physical_frame_rejects_compound_members() {
        // SAFETY: Unit test exercising module page allocation and physical frame pinning APIs.
        unsafe {
            let head = alloc_pages(GFP_DIRECT_RECLAIM, 1);
            assert!(!head.is_null());
            let base_physical = try_page_to_phys(head).unwrap();

            assert!(pin_physical_frame(base_physical).is_null());
            assert!(pin_physical_frame(base_physical + PAGE_SIZE).is_null());

            // Failed pins must not add references that prevent whole-block release.
            free_pages(head, 1);
        }
    }
}
