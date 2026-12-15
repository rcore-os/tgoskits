// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Port of Linux `drivers/gpu/drm/drm_vma_manager.c`.
//!
//! VMA offset manager for GPU memory mappings into user-space linear VMs.
//! GEM handles determine mapping permissions.

use core::ffi::{c_int, c_ulong};

use drm_kapi::{
    drm_mm::{drm_mm_init, drm_mm_insert_node_in_range, drm_mm_remove_node, drm_mm_takedown},
    gem_memory::drm_mm_node_allocated,
    locks::{write_lock, write_unlock},
};

use crate::drm_vma_manager_types::{DrmVmaOffsetManager, DrmVmaOffsetNode};

/// `DRM_FILE_PAGE_OFFSET_START` (include/drm/drm_vma_manager.h, 64-bit): the
/// first fake page offset GEM mmap offsets are handed out from.
pub const DRM_FILE_PAGE_OFFSET_START: c_ulong = (0xFFFF_FFFFu64 >> 12) as c_ulong + 1;
/// `DRM_FILE_PAGE_OFFSET_SIZE` (include/drm/drm_vma_manager.h, 64-bit).
pub const DRM_FILE_PAGE_OFFSET_SIZE: c_ulong = (0xFFFF_FFFFu64 >> 12) as c_ulong * 256;

// upstream: drivers/gpu/drm/drm_vma_manager.c drm_vma_offset_manager_init()
#[unsafe(no_mangle)]
/// # Safety
///
/// If `mgr` is non-null, it must point to properly aligned, writable, unaliased memory of at
/// least `size_of::<DrmVmaOffsetManager>()` bytes. If `mgr` is null, this function does nothing.
pub unsafe extern "C" fn drm_vma_offset_manager_init(
    mgr: *mut DrmVmaOffsetManager,
    page_offset: c_ulong,
    size: c_ulong,
) {
    if mgr.is_null() {
        return;
    }
    // SAFETY: `mgr` is verified non-null above and points to properly aligned, writable storage
    // for `DrmVmaOffsetManager`.
    // - `write_bytes` zeroes the `vm_lock` rwlock structure to an unlocked state.
    // - `drm_mm_init` initializes `vm_addr_space_mm` over `[page_offset, page_offset + size)`.
    unsafe {
        core::ptr::write_bytes(core::ptr::addr_of_mut!((*mgr).vm_lock), 0, 1);
        drm_mm_init(
            core::ptr::addr_of_mut!((*mgr).vm_addr_space_mm),
            page_offset,
            size,
        );
    }
}

// upstream: drivers/gpu/drm/drm_vma_manager.c drm_vma_offset_manager_destroy()
#[unsafe(no_mangle)]
/// # Safety
///
/// If `mgr` is non-null, it must point to an initialized, live `DrmVmaOffsetManager` that is not
/// concurrently accessed by any other thread. If `mgr` is null, this function does nothing.
pub unsafe extern "C" fn drm_vma_offset_manager_destroy(mgr: *mut DrmVmaOffsetManager) {
    if mgr.is_null() {
        return;
    }
    // SAFETY: `mgr` is checked non-null above and points to an initialized `DrmVmaOffsetManager`
    // with exclusive access. `drm_mm_takedown` cleans up nodes allocated within `vm_addr_space_mm`.
    unsafe {
        drm_mm_takedown(core::ptr::addr_of_mut!((*mgr).vm_addr_space_mm));
    }
}

// upstream: drivers/gpu/drm/drm_vma_manager.c drm_vma_offset_lookup_locked()
#[unsafe(no_mangle)]
/// # Safety
///
/// - If `mgr` is null, returns null.
/// - If non-null, `mgr` must point to an initialized `DrmVmaOffsetManager`.
/// - Caller must hold at least a read lock on `(*mgr).vm_lock` to serialize access to the interval
///   tree in `vm_addr_space_mm`.
pub unsafe extern "C" fn drm_vma_offset_lookup_locked(
    mgr: *mut DrmVmaOffsetManager,
    start: c_ulong,
    pages: c_ulong,
) -> *mut DrmVmaOffsetNode {
    if mgr.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `mgr` is checked non-null above and caller holds read access via `(*mgr).vm_lock`.
    // - Interval tree links in `vm_addr_space_mm` are traversed while holding the lock.
    // - `offset_of!(DrmMmNode, rb)` correctly recovers the enclosing `DrmMmNode` from the `RbNode`.
    // - `offset_of!(DrmVmaOffsetNode, vm_node)` correctly recovers the enclosing `DrmVmaOffsetNode`
    //   from `best` (`DrmMmNode`), which was allocated as an embedded member of `DrmVmaOffsetNode`.
    unsafe {
        let mut iter = (*mgr).vm_addr_space_mm.interval_tree.root.node;
        let mut best: *mut drm_kapi::types::DrmMmNode = core::ptr::null_mut();

        while !iter.is_null() {
            let node = iter
                .cast::<u8>()
                .wrapping_sub(core::mem::offset_of!(drm_kapi::types::DrmMmNode, rb))
                .cast::<drm_kapi::types::DrmMmNode>();
            let offset = (*node).start;
            if start >= offset {
                iter = (*iter).right;
                best = node;
                if start == offset {
                    break;
                }
            } else {
                iter = (*iter).left;
            }
        }

        if !best.is_null() {
            let offset = (*best).start + (*best).size;
            if offset < start + pages {
                best = core::ptr::null_mut();
            }
        }

        if best.is_null() {
            core::ptr::null_mut()
        } else {
            best.cast::<u8>()
                .wrapping_sub(core::mem::offset_of!(DrmVmaOffsetNode, vm_node))
                .cast()
        }
    }
}

// upstream: drivers/gpu/drm/drm_vma_manager.c drm_vma_offset_add()
#[unsafe(no_mangle)]
/// # Safety
///
/// - If `mgr` or `node` is null, returns `-EINVAL`.
/// - If non-null, `mgr` must point to an initialized, live `DrmVmaOffsetManager`.
/// - If non-null, `node` must point to an initialized, live `DrmVmaOffsetNode` whose lifetime
///   outlasts its membership in `mgr`, and which is not concurrently inserted into another manager.
pub unsafe extern "C" fn drm_vma_offset_add(
    mgr: *mut DrmVmaOffsetManager,
    node: *mut DrmVmaOffsetNode,
    pages: c_ulong,
) -> c_int {
    if mgr.is_null() || node.is_null() {
        return -drm_kapi::config::EINVAL;
    }
    // SAFETY: `mgr` and `node` are checked non-null above.
    // - `write_lock` on `(*mgr).vm_lock` provides mutual exclusion for inserting into `(*mgr).vm_addr_space_mm`.
    // - `drm_mm_node_allocated` checks whether `(*node).vm_node` is already in an mm allocator.
    // - `drm_mm_insert_node_in_range` links `(*node).vm_node` into `mgr->vm_addr_space_mm`.
    // - `write_unlock` releases `(*mgr).vm_lock`.
    unsafe {
        let mut ret = 0;
        write_lock(core::ptr::addr_of_mut!((*mgr).vm_lock).cast());
        if !drm_mm_node_allocated(core::ptr::addr_of_mut!((*node).vm_node)) {
            ret = drm_mm_insert_node_in_range(
                core::ptr::addr_of_mut!((*mgr).vm_addr_space_mm),
                core::ptr::addr_of_mut!((*node).vm_node),
                pages,
                0,
                0,
                0,
                u64::MAX,
                0,
            );
        }
        write_unlock(core::ptr::addr_of_mut!((*mgr).vm_lock).cast());
        ret
    }
}

// upstream: drivers/gpu/drm/drm_vma_manager.c drm_vma_offset_remove()
#[unsafe(no_mangle)]
/// # Safety
///
/// - If `mgr` or `node` is null, this function does nothing.
/// - If non-null, `mgr` must point to an initialized, live `DrmVmaOffsetManager`.
/// - If non-null, `node` must point to a live `DrmVmaOffsetNode` that, if allocated, belongs
///   to `mgr`.
pub unsafe extern "C" fn drm_vma_offset_remove(
    mgr: *mut DrmVmaOffsetManager,
    node: *mut DrmVmaOffsetNode,
) {
    if mgr.is_null() || node.is_null() {
        return;
    }
    // SAFETY: `mgr` and `node` are checked non-null above.
    // - `write_lock` on `(*mgr).vm_lock` synchronizes removal from `(*mgr).vm_addr_space_mm`.
    // - `drm_mm_node_allocated` checks whether `(*node).vm_node` is currently inserted.
    // - `drm_mm_remove_node` unlinks the node from `vm_addr_space_mm`, and `write_bytes` zeroes
    //   `(*node).vm_node` to mark it unallocated.
    // - `write_unlock` releases `(*mgr).vm_lock`.
    unsafe {
        write_lock(core::ptr::addr_of_mut!((*mgr).vm_lock).cast());
        if drm_mm_node_allocated(core::ptr::addr_of_mut!((*node).vm_node)) {
            drm_mm_remove_node(core::ptr::addr_of_mut!((*node).vm_node));
            core::ptr::write_bytes(core::ptr::addr_of_mut!((*node).vm_node), 0, 1);
        }
        write_unlock(core::ptr::addr_of_mut!((*mgr).vm_lock).cast());
    }
}

// upstream: include/drm/drm_vma_manager.h drm_vma_node_has_offset()
#[unsafe(no_mangle)]
/// # Safety
///
/// - If `node` is null, returns false.
/// - If non-null, `node` must point to an initialized, readable `DrmVmaOffsetNode`.
pub unsafe extern "C" fn drm_vma_node_has_offset(node: *const DrmVmaOffsetNode) -> bool {
    if node.is_null() {
        return false;
    }
    // SAFETY: `node` is checked non-null above; `addr_of!((*node).vm_node)` generates a pointer
    // to the embedded `DrmMmNode` without creating an intermediate reference.
    unsafe { drm_mm_node_allocated(core::ptr::addr_of!((*node).vm_node)) }
}

// upstream: include/drm/drm_vma_manager.h drm_vma_node_start()
#[unsafe(no_mangle)]
/// # Safety
///
/// - If `node` is null, returns 0.
/// - If non-null, `node` must point to an initialized, readable `DrmVmaOffsetNode`.
pub unsafe extern "C" fn drm_vma_node_start(node: *const DrmVmaOffsetNode) -> c_ulong {
    if node.is_null() {
        return 0;
    }
    // SAFETY: `node` is verified non-null above, aligned, and readable per caller contract,
    // permitting dereferencing field `(*node).vm_node.start`.
    unsafe { (*node).vm_node.start as c_ulong }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_vma_offset_allocation_and_lookup() {
        // SAFETY: Stack-allocated test variables `mgr` and `node` are properly initialized and discarded at test end.
        unsafe {
            let mut mgr: DrmVmaOffsetManager = core::mem::zeroed();
            drm_vma_offset_manager_init(&mut mgr, 0x1000, 0x10000);

            let mut node: DrmVmaOffsetNode = core::mem::zeroed();
            assert!(!drm_vma_node_has_offset(&node));

            assert_eq!(drm_vma_offset_add(&mut mgr, &mut node, 4), 0);
            assert!(drm_vma_node_has_offset(&node));
            let start = drm_vma_node_start(&node);
            assert!(start >= 0x1000);

            // Lookup
            let found = drm_vma_offset_lookup_locked(&mut mgr, start, 4);
            assert_eq!(found, &mut node as *mut _);

            // Remove
            drm_vma_offset_remove(&mut mgr, &mut node);
            assert!(!drm_vma_node_has_offset(&node));

            drm_vma_offset_manager_destroy(&mut mgr);
        }
    }
}
