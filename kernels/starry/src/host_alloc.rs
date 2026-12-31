//! Thread-local allocation accounting and failure injection for host tests.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

pub(crate) mod signal;

std::thread_local! {
    static AUDIT_ENABLED: Cell<bool> = const { Cell::new(false) };
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

pub(crate) fn audit_allocations(operation: impl FnOnce()) -> usize {
    AUDIT_ENABLED.with(|enabled| {
        assert!(!enabled.replace(true));
        ALLOCATIONS.with(|allocations| allocations.set(0));
        operation();
        enabled.set(false);
        ALLOCATIONS.with(Cell::get)
    })
}

fn count_allocation() {
    let enabled = AUDIT_ENABLED.try_with(Cell::get).unwrap_or(false);
    if enabled {
        let _ = ALLOCATIONS.try_with(|allocations| {
            allocations.set(allocations.get() + 1);
        });
    }
}

std::thread_local! {
    static REJECT_ALLOCATION: std::cell::Cell<Option<Layout>> = const { std::cell::Cell::new(None) };
    static ALLOCATION_REJECTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static ALLOCATION_BALANCE: std::cell::Cell<Option<isize>> = const { std::cell::Cell::new(None) };
}

struct HostTestAllocator;

#[global_allocator]
static HOST_TEST_ALLOCATOR: HostTestAllocator = HostTestAllocator;

fn record_allocation(change: isize) {
    let _ = ALLOCATION_BALANCE.try_with(|balance| {
        if let Some(current) = balance.get() {
            balance.set(Some(current + change));
        }
    });
}

// SAFETY: All successful allocations and deallocations use System with the
// original layout. A one-shot, thread-local rejection returns null as allowed
// by GlobalAlloc. The const-initialized TLS cells never allocate recursively.
unsafe impl GlobalAlloc for HostTestAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        signal::record_heap_operation();
        let reject = REJECT_ALLOCATION
            .try_with(|next| {
                if next.get() == Some(layout) {
                    next.set(None);
                    ALLOCATION_REJECTED.set(true);
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);
        if reject {
            return core::ptr::null_mut();
        }
        // SAFETY: Forward the caller's allocation layout unchanged.
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            count_allocation();
            record_allocation(1);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        signal::record_heap_operation();
        record_allocation(-1);
        // SAFETY: The caller returns the original System pointer and layout.
        unsafe { System.dealloc(pointer, layout) };
    }
}

/// Reject one real allocation of `layout` in this thread and report whether
/// it was reached and how many successful allocations remain after `run`.
pub fn with_allocation_failure<T>(layout: Layout, run: impl FnOnce() -> T) -> (T, bool, isize) {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            REJECT_ALLOCATION.set(None);
            ALLOCATION_BALANCE.set(None);
        }
    }
    assert!(ALLOCATION_BALANCE.get().is_none());
    ALLOCATION_REJECTED.set(false);
    ALLOCATION_BALANCE.set(Some(0));
    REJECT_ALLOCATION.set(Some(layout));
    let restore = Restore;
    let result = run();
    let rejected = ALLOCATION_REJECTED.get();
    let balance = ALLOCATION_BALANCE.get().unwrap();
    drop(restore);
    (result, rejected, balance)
}
