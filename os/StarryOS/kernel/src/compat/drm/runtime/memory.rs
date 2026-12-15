// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Linux slab/allocation and reference-counting primitives used by the
//! source-ordered DRM bindings.  Allocation storage comes from the hosting kernel's
//! Rust global allocator; every returned pointer carries enough private
//! metadata for `kfree` to pass the exact original `Layout` back to it.
//!
//! This is deliberately not a Linux VM/reclaim emulator.  The global Rust
//! allocator has no GFP-aware or non-blocking entry point, so allocations that
//! may not sleep (including `GFP_ATOMIC` and `GFP_NOWAIT`) fail closed rather
//! than silently blocking in an IRQ/atomic context.  Sleepable allocations
//! (`GFP_KERNEL` and modifiers) use the kernel global allocator.

use alloc::alloc::{Layout, alloc, alloc_zeroed, dealloc};
use core::{
    ffi::c_void,
    mem::{align_of, size_of},
    ptr,
    sync::atomic::{AtomicBool, AtomicI32, Ordering, fence},
};

use crate::compat::drm::runtime::{
    config::{GFP_ATOMIC, GFP_KERNEL},
    types::{AtomicT, Kref, RefcountT, Spinlock},
};

// Linux 7.2.3 include/linux/gfp_types.h: ___GFP_DIRECT_RECLAIM_BIT follows
// ___GFP_UNUSED_BIT, hence bit 10 in the reference configuration used here.
const __GFP_DIRECT_RECLAIM: u32 = 1 << 10;
/// Linux 7.2.3 `___GFP_RETRY_MAYFAIL_BIT`.
pub const __GFP_RETRY_MAYFAIL: u32 = 1 << 14;
const __GFP_ZERO: u32 = 1 << 8;
const ZERO_SIZE_PTR: usize = 16;

#[repr(C)]
struct AllocationHeader {
    base: *mut u8,
    layout_size: usize,
    layout_align: usize,
    payload_size: usize,
}

/// Allocate raw bytes like Linux `kmalloc`.
///
/// `flags` must describe a sleepable allocation: this implementation rejects
/// requests lacking `__GFP_DIRECT_RECLAIM`, because the Rust global allocator
/// does not expose a GFP_ATOMIC/non-blocking allocator path.  Linux's
/// `__GFP_ZERO` modifier is honored in addition to the separate `kzalloc`
/// entry point.
pub fn kmalloc(size: usize, flags: u32) -> *mut c_void {
    allocate(size, align_of::<usize>(), flags, flags & __GFP_ZERO != 0).cast()
}

/// Allocate and zero raw bytes like Linux `kzalloc`.
pub fn kzalloc(size: usize, flags: u32) -> *mut c_void {
    allocate(size, align_of::<usize>(), flags, true).cast()
}

/// Free a non-null pointer returned by [`kmalloc`], [`kzalloc`], or one of
/// their object/array/flexible-array helpers.  Null and Linux's zero-size
/// sentinel are accepted, matching `kfree`.
///
/// # Safety
///
/// `object` must be null, the zero-size sentinel (`ZERO_SIZE_PTR`), or the exact pointer
/// returned by one of this module's allocation helpers, and must not have
/// already been freed.  As in Linux, freeing a foreign/interior/double-freed
/// pointer is invalid.
pub unsafe fn kfree<T>(object: *mut T) {
    let address = object as usize;
    if object.is_null() || address == ZERO_SIZE_PTR {
        return;
    }

    // SAFETY: `object` is verified non-null and not `ZERO_SIZE_PTR`. Per function contract, `object` was returned by `allocate()`, which placed an `AllocationHeader` immediately preceding the returned object address.
    let header = unsafe {
        (object.cast::<u8>().sub(size_of::<AllocationHeader>())).cast::<AllocationHeader>()
    };
    // SAFETY: `header` points to the valid initialized `AllocationHeader` written during allocation, aligned to `align_of::<AllocationHeader>()`.
    let metadata = unsafe { ptr::read(header) };
    let layout = Layout::from_size_align(metadata.layout_size, metadata.layout_align)
        .expect("kfree received corrupt allocation metadata");
    // SAFETY: `metadata.base` is the original allocation base pointer, `layout` matches the original allocation layout, and memory is freed exactly once.
    unsafe { dealloc(metadata.base, layout) };
}

/// Linux `kmalloc_array()` with checked multiplication and exact caller GFP
/// policy. Atomic allocations remain fail-closed in this global-allocator
/// implementation.
///
/// # Safety
///
/// `flags` must describe an allocation policy supported by this allocator; the
/// returned pointer must be freed with this module's allocator functions.
pub unsafe extern "C" fn kmalloc_array(
    count: usize,
    element_size: usize,
    flags: u32,
) -> *mut c_void {
    let Some(size) = count.checked_mul(element_size) else {
        return ptr::null_mut();
    };
    kmalloc(size, flags)
}

/// Linux `kvfree()` accepts either kmalloc or vmalloc backing. This owner uses
/// a single virtual allocator for both paths, so both share the same header.
///
/// # Safety
///
/// `object` must be null, the zero-size sentinel, or an unfreed pointer
/// returned by this module's allocation helpers.
pub unsafe extern "C" fn kvfree(object: *mut c_void) {
    // SAFETY: `object` satisfies the preconditions of `kfree` per caller contract.
    unsafe { kfree(object) };
}

/// Allocate one zero-initialized object with `GFP_KERNEL`, as the common
/// source `kzalloc_obj` call form does.
pub fn kzalloc_obj<T>() -> *mut T {
    kzalloc_obj_flags::<T>(GFP_KERNEL)
}

/// Allocate one zero-initialized object with explicit GFP flags.
pub fn kzalloc_obj_flags<T>(flags: u32) -> *mut T {
    allocate(size_of::<T>(), align_of::<T>(), flags, true).cast()
}

/// Allocate a zero-initialized array with `GFP_KERNEL`.
pub fn kzalloc_objs<T, N>(count: N) -> *mut T
where
    N: TryInto<usize>,
{
    kzalloc_objs_flags::<T, N>(count, GFP_KERNEL)
}

/// Allocate a zero-initialized array with explicit GFP flags.
pub fn kzalloc_objs_flags<T, N>(count: N, flags: u32) -> *mut T
where
    N: TryInto<usize>,
{
    let Ok(count) = count.try_into() else {
        return ptr::null_mut();
    };
    let Some(size) = size_of::<T>().checked_mul(count) else {
        return ptr::null_mut();
    };
    allocate(size, align_of::<T>(), flags, true).cast()
}

/// Atomic read (`atomic_read`, relaxed ordering).
#[inline]
pub fn atomic_read(value: &AtomicT) -> i32 {
    atomic(value).load(Ordering::Relaxed)
}

/// Atomic subtract-and-test (`atomic_sub_and_test`, full ordering).
#[inline]
pub fn atomic_sub_and_test(subtrahend: i32, value: &AtomicT) -> bool {
    atomic(value)
        .fetch_sub(subtrahend, Ordering::SeqCst)
        .wrapping_sub(subtrahend)
        == 0
}

/// Initialize a Linux `kref` to one reference.
///
/// # Safety
///
/// `value` must point to writable, properly aligned `Kref` storage with no
/// concurrent users or previous references.
#[inline]
pub unsafe fn kref_init(value: *mut Kref) {
    // SAFETY: `value` is guaranteed by caller to be non-null, properly aligned, and exclusively accessed for initialization.
    let reference = unsafe { &(*value).refcount };
    refcount_set(reference, 1);
}

/// Increment a live `kref` (`kref_get`).
///
/// As in Linux, the caller must already own a live reference: this operation
/// is not a lookup-safe way to resurrect an object whose count reached zero.
/// A violated precondition follows `refcount_inc()`'s fail-closed invariant
/// behavior by saturating the count and warning rather than wrapping or
/// manufacturing a reference from zero.
///
/// # Safety
///
/// `value` must point to a live `kref` whose storage remains valid throughout
/// the call, and the caller must own a reference that keeps its object alive.
#[inline]
pub unsafe fn kref_get(value: *mut Kref) {
    // SAFETY: `value` points to a live `Kref` per caller contract, and `&(*value).refcount` accesses the atomic counter.
    let got_reference = unsafe { refcount_inc_not_zero(&(*value).refcount) };
    if !got_reference {
        // `refcount_inc()` warns and saturates on a zero count (a likely UAF).
        // `inc_not_zero` intentionally leaves zero unchanged, so apply that
        // same invariant handling here rather than allowing a later wrap.
        // SAFETY: `value` points to a live `Kref` whose `refs` field is valid for atomic access.
        let counter = unsafe { atomic(&(*value).refcount.refs) };
        refcount_saturate(counter, "increment from zero");
    }
}

/// Drop one `kref` reference and call `release` only for the final reference.
///
/// Returns `1` exactly when this call performed the 1-to-0 transition and
/// invoked `release`; otherwise returns `0`, matching Linux's `int` result.
/// The callback is non-null by type, matching Linux's requirement that callers
/// provide the object's release function rather than `NULL` or a generic
/// `kfree`.
///
/// # Safety
///
/// `value` must point to a live `kref` with one reference owned by the caller.
/// `release` must be the correct destructor for the containing object and may
/// free it; it is called at most once for this decrement.
#[inline]
pub unsafe fn kref_put(value: *mut Kref, release: unsafe extern "C" fn(*mut Kref)) -> i32 {
    // SAFETY: `value` points to a live `Kref` per caller contract.
    if unsafe { refcount_dec_and_test(&(*value).refcount) } {
        // SAFETY: The reference count reached zero, so the final reference is dropped and `release` is invoked to destroy the object.
        unsafe { release(value) };
        1
    } else {
        0
    }
}

/// Read a reference count.  The generic view accepts the embedded `refcount_t`
/// used by dma-fence as well as the enclosing `kref` used by DRM objects.
#[inline]
pub fn kref_read<T: RefcountView + ?Sized>(value: &T) -> u32 {
    value.counter().load(Ordering::Relaxed) as u32
}

/// Increment a `kref` unless it has reached zero (`kref_get_unless_zero`).
#[inline]
pub fn kref_get_unless_zero(value: &Kref) -> bool {
    refcount_inc_not_zero(&value.refcount)
}

/// Set a Linux `refcount_t` using its relaxed initialization ordering.
#[inline]
pub fn refcount_set(value: &RefcountT, new_value: i32) {
    atomic(&value.refs).store(new_value, Ordering::Relaxed);
}

/// Increment a `refcount_t` unless it is zero.  Invalid overflows saturate at
/// Linux's `REFCOUNT_SATURATED` value instead of wrapping back to zero.
pub fn refcount_inc_not_zero(value: &RefcountT) -> bool {
    let counter = atomic(&value.refs);
    let mut old = counter.load(Ordering::Relaxed);
    loop {
        if old == 0 {
            return false;
        }
        if old < 0 || old == i32::MAX {
            refcount_saturate(counter, "increment overflow");
            return true;
        }
        match counter.compare_exchange_weak(old, old + 1, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(observed) => old = observed,
        }
    }
}

/// Decrement a `refcount_t`, returning true only for the valid 1-to-0
/// transition (`refcount_dec_and_test`).
pub fn refcount_dec_and_test(value: &RefcountT) -> bool {
    let counter = atomic(&value.refs);
    let old = counter.fetch_sub(1, Ordering::Release);
    if old == 1 {
        fence(Ordering::Acquire);
        return true;
    }
    if old <= 0 {
        refcount_saturate(counter, "decrement underflow");
    }
    false
}

fn allocate(size: usize, alignment: usize, flags: u32, zero: bool) -> *mut u8 {
    if size == 0 {
        return ZERO_SIZE_PTR as *mut u8;
    }
    if !supports_sleepable_allocation(flags) {
        return ptr::null_mut();
    }

    let Ok(payload) = Layout::from_size_align(size, alignment.max(1)) else {
        return ptr::null_mut();
    };
    let Ok((layout, payload_offset)) = Layout::new::<AllocationHeader>().extend(payload) else {
        return ptr::null_mut();
    };
    let layout = layout.pad_to_align();
    // SAFETY: `layout` has non-zero size and valid alignment calculated from `Layout::extend`.
    let base = unsafe {
        if zero {
            alloc_zeroed(layout)
        } else {
            alloc(layout)
        }
    };
    if base.is_null() {
        return ptr::null_mut();
    }

    // `Layout::extend` aligns the payload after the header.  The header itself
    // is placed immediately before the returned address; because the payload
    // alignment is at least the header alignment, this address is aligned too.
    // SAFETY: `base` is non-null and valid for `layout.size()` bytes; `payload_offset <= layout.size()`.
    let object = unsafe { base.add(payload_offset) };
    // SAFETY: `payload_offset >= size_of::<AllocationHeader>()` per `Layout::extend`, so `object.sub(...)` is within the allocation and aligned to `AllocationHeader`.
    let header = unsafe { object.sub(size_of::<AllocationHeader>()) }.cast::<AllocationHeader>();
    // SAFETY: `header` is properly aligned and points to valid uninitialized header memory within `base`.
    unsafe {
        ptr::write(
            header,
            AllocationHeader {
                base,
                layout_size: layout.size(),
                layout_align: layout.align(),
                payload_size: size,
            },
        );
    }
    object
}

fn supports_sleepable_allocation(flags: u32) -> bool {
    // GFP_ATOMIC contains __GFP_HIGH and __GFP_KSWAPD_RECLAIM, but not
    // __GFP_DIRECT_RECLAIM.  Testing the source direct-reclaim bit also rejects
    // GFP_NOWAIT and other non-sleepable combinations.  The `GFP_KERNEL` check
    // documents the only base policy enabled by this compatibility layer.
    let _known_sleepable_base = GFP_KERNEL;
    flags & __GFP_DIRECT_RECLAIM != 0 && flags & GFP_ATOMIC != GFP_ATOMIC
}

fn atomic(value: &AtomicT) -> &AtomicI32 {
    &value.counter
}

/// Read-only view of the atomic counter embedded in either `refcount_t` or
/// `kref` layout bindings.
pub trait RefcountView {
    #[doc(hidden)]
    fn counter(&self) -> &AtomicI32;
}

impl RefcountView for RefcountT {
    fn counter(&self) -> &AtomicI32 {
        atomic(&self.refs)
    }
}

impl RefcountView for Kref {
    fn counter(&self) -> &AtomicI32 {
        atomic(&self.refcount.refs)
    }
}

fn refcount_saturate(counter: &AtomicI32, reason: &'static str) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    counter.store(i32::MIN / 2, Ordering::Relaxed);
    if !WARNED.swap(true, Ordering::Relaxed) {
        log::warn!("DRM refcount saturated: {}", reason);
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    #[repr(C, align(64))]
    struct CacheLine([u8; 73]);

    #[test]
    fn allocation_tracks_layout_and_zeroing() {
        // SAFETY: Test validates allocation, access, and freeing of a typed object and raw byte slice via `kfree`.
        unsafe {
            let object = kzalloc_obj_flags::<CacheLine>(GFP_KERNEL);
            assert!(!object.is_null());
            assert_eq!(object as usize % align_of::<CacheLine>(), 0);
            assert!((*object).0.iter().all(|byte| *byte == 0));
            (*object).0[0] = 7;
            kfree(object);

            let bytes = kmalloc(17, GFP_KERNEL).cast::<u8>();
            assert!(!bytes.is_null());
            kfree(bytes);
        }
    }

    #[test]
    fn unsupported_atomic_allocation_fails_closed() {
        assert!(kmalloc(8, GFP_ATOMIC).is_null());
    }

    #[test]
    fn oversized_array_is_rejected() {
        let too_many = kzalloc_objs::<u64, _>(u128::MAX);
        assert!(too_many.is_null());
    }

    #[test]
    fn shared_reference_counts_have_one_final_owner() {
        let reference = RefcountT {
            refs: AtomicT {
                counter: AtomicI32::new(1),
            },
        };
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let reference = &reference;
                scope.spawn(move || {
                    for _ in 0..128 {
                        assert!(refcount_inc_not_zero(reference));
                        assert!(!refcount_dec_and_test(reference));
                    }
                });
            }
        });

        assert!(refcount_dec_and_test(&reference));
        assert!(!refcount_inc_not_zero(&reference));
    }
}
