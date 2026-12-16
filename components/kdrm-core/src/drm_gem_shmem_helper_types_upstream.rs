// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Linux v7.2.3 include/drm/drm_gem_shmem_helper.h, defined from its source
// field order and x86_64 ABI. The three Linux bool bitfields share one byte.
//! Linux DRM shmem-helper object definition.

use core::{
    ffi::c_void,
    mem::{align_of, offset_of, size_of},
};

use drm_kapi::types::{ListHead, Page, RefcountT, SgTable};

use crate::drm_gem_types::DrmGemObject;

#[repr(C, align(8))]
/// Reference-counted GEM object backed by shmem pages.
pub struct DrmGemShmemObject {
    /// Embedded GEM object carrying common GEM and dma-buf state.
    pub base: DrmGemObject,
    /// Array of pointers to the object's backing pages, or null while purged.
    pub pages: *mut *mut Page,
    /// Reference count protecting the current `pages` array.
    pub pages_use_count: RefcountT,
    /// Pin count preventing the backing pages from being released.
    pub pages_pin_count: RefcountT,
    /// Current madvise state; `DRM_GEM_SHMEM_PURGED` marks purged pages.
    pub madv: i32,
    /// Intrusive list node used when the object is tracked for madvise reclamation.
    pub madv_list: ListHead,
    /// Cached scatter-gather table for DMA mappings, or null.
    pub sgt: *mut SgTable,
    /// Kernel virtual mapping while `vmap_use_count` is nonzero.
    pub vaddr: *mut c_void,
    /// Number of active kernel virtual mappings of the object.
    pub vmap_use_count: RefcountT,
    /// Linux `pages_mark_dirty_on_put`, `pages_mark_accessed_on_put`, and
    /// `map_wc` one-bit fields, in declaration order.
    pub flags: u8,
}

/// Object flag requesting that backing pages be marked dirty when their page table is released.
pub const DRM_GEM_SHMEM_PAGES_MARK_DIRTY_ON_PUT: u8 = 1 << 0;
/// Object flag requesting that backing pages be marked accessed when their page table is released.
pub const DRM_GEM_SHMEM_PAGES_MARK_ACCESSED_ON_PUT: u8 = 1 << 1;
/// Object flag selecting write-combining for kernel virtual mappings.
pub const DRM_GEM_SHMEM_MAP_WC: u8 = 1 << 2;
/// Madvise sentinel value indicating that the object's pages were purged.
pub const DRM_GEM_SHMEM_PURGED: i32 = -1;

const _: () = assert!(align_of::<DrmGemShmemObject>() == 8);
const _: () = assert!(offset_of!(DrmGemShmemObject, base) == 0);
const _: () = assert!(offset_of!(DrmGemShmemObject, pages) == size_of::<DrmGemObject>());
const _: () =
    assert!(offset_of!(DrmGemShmemObject, pages_use_count) == size_of::<DrmGemObject>() + 8);
const _: () =
    assert!(offset_of!(DrmGemShmemObject, pages_pin_count) == size_of::<DrmGemObject>() + 12);
const _: () = assert!(offset_of!(DrmGemShmemObject, madv) == size_of::<DrmGemObject>() + 16);
const _: () = assert!(offset_of!(DrmGemShmemObject, madv_list) == size_of::<DrmGemObject>() + 24);
const _: () = assert!(offset_of!(DrmGemShmemObject, sgt) == size_of::<DrmGemObject>() + 40);
const _: () = assert!(offset_of!(DrmGemShmemObject, vaddr) == size_of::<DrmGemObject>() + 48);
const _: () =
    assert!(offset_of!(DrmGemShmemObject, vmap_use_count) == size_of::<DrmGemObject>() + 56);
const _: () = assert!(offset_of!(DrmGemShmemObject, flags) == size_of::<DrmGemObject>() + 60);
const _: () = assert!(size_of::<DrmGemShmemObject>() == size_of::<DrmGemObject>() + 64);
