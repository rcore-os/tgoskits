// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_mm.h`

use core::mem::size_of;

use drm_kapi::types::DrmMm;

#[repr(C)]
/// Parameters and result state for scanning a DRM memory manager for free space.
pub struct DrmMmScan {
    /// Memory manager whose address space is being scanned.
    pub mm: *mut DrmMm,
    /// Requested allocation size in bytes.
    pub size: u64,
    /// Required power-of-two alignment in bytes.
    pub alignment: u64,
    /// Mask used to align candidate starts, or zero when alignment is unrestricted.
    pub remainder_mask: u64,
    /// Inclusive lower bound of the scan range in bytes.
    pub range_start: u64,
    /// Exclusive upper bound of the scan range in bytes.
    pub range_end: u64,
    /// Start address in bytes of the free range found by the scan.
    pub hit_start: u64,
    /// End address in bytes of the free range found by the scan.
    pub hit_end: u64,
    /// Color key that candidate nodes must match, or zero to ignore color.
    pub color: u64,
    /// Placement policy applied to the scan.
    pub mode: DrmMmInsertMode,
}

/// Placement policy bitmask for DRM memory-manager allocations.
pub type DrmMmInsertMode = u32;
/// Choose the smallest hole that satisfies the allocation.
pub const DRM_MM_INSERT_BEST: DrmMmInsertMode = 0;
/// Prefer the lowest address in the selected range.
pub const DRM_MM_INSERT_LOW: DrmMmInsertMode = 1;
/// Prefer the highest address in the selected range.
pub const DRM_MM_INSERT_HIGH: DrmMmInsertMode = 2;
/// Allow evicting compatible nodes when no hole is available.
pub const DRM_MM_INSERT_EVICT: DrmMmInsertMode = 3;
/// Perform a single scanning pass instead of retrying after eviction.
pub const DRM_MM_INSERT_ONCE: DrmMmInsertMode = 2147483648;
/// Scan once from the highest address downward.
pub const DRM_MM_INSERT_HIGHEST: DrmMmInsertMode = 2147483650;
/// Scan once from the lowest address upward.
pub const DRM_MM_INSERT_LOWEST: DrmMmInsertMode = 2147483649;

const _: () = assert!(size_of::<DrmMmScan>() == 80);
const _: () = assert!(core::mem::offset_of!(DrmMmScan, mm) == 0);
const _: () = assert!(core::mem::offset_of!(DrmMmScan, size) == 8);
const _: () = assert!(core::mem::offset_of!(DrmMmScan, alignment) == 16);
const _: () = assert!(core::mem::offset_of!(DrmMmScan, remainder_mask) == 24);
const _: () = assert!(core::mem::offset_of!(DrmMmScan, range_start) == 32);
const _: () = assert!(core::mem::offset_of!(DrmMmScan, range_end) == 40);
const _: () = assert!(core::mem::offset_of!(DrmMmScan, hit_start) == 48);
const _: () = assert!(core::mem::offset_of!(DrmMmScan, hit_end) == 56);
const _: () = assert!(core::mem::offset_of!(DrmMmScan, color) == 64);
const _: () = assert!(core::mem::offset_of!(DrmMmScan, mode) == 72);
const _: () = assert!(size_of::<DrmMmInsertMode>() == 4);
