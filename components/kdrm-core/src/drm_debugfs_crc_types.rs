// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_debugfs_crc.h`

use core::{
    ffi::c_char,
    mem::{align_of, size_of},
};

use drm_kapi::types::{Spinlock, WaitQueueHead};

#[repr(C)]
/// One queued frame containing CRTC cyclic-redundancy-check values.
pub struct DrmCrtcCrcEntry {
    /// Whether `frame` holds a valid frame counter for this record.
    pub has_frame_counter: bool,
    /// Frame counter associated with the captured CRC values.
    pub frame: u32,
    /// Captured CRC values, one per configured CRC component.
    pub crcs: [u32; 10],
}

#[repr(C, align(8))]
/// Per-CRTC CRC capture state exposed through debugfs.
pub struct DrmCrtcCrc {
    /// Spinlock protecting the CRC ring buffer and capture flags.
    pub lock: Spinlock,
    /// NUL-terminated name of the active CRC source, or null when disabled.
    pub source: *mut c_char,
    /// Whether the debugfs CRC channel is open and capture is active.
    pub opened: bool,
    /// Whether capture dropped records because the ring buffer filled.
    pub overflow: bool,
    /// Pointer to the circular buffer of CRC entry records.
    pub entries: *mut DrmCrtcCrcEntry,
    /// Index of the next record slot to write.
    pub head: i32,
    /// Index of the oldest unread record slot.
    pub tail: i32,
    /// Number of CRC values stored in each ring-buffer entry.
    pub values_cnt: usize,
    /// Wait queue woken when CRC records are produced or capture stops.
    pub wq: WaitQueueHead,
}

const _: () = assert!(size_of::<DrmCrtcCrcEntry>() == 48);
const _: () = assert!(core::mem::offset_of!(DrmCrtcCrcEntry, has_frame_counter) == 0);
const _: () = assert!(core::mem::offset_of!(DrmCrtcCrcEntry, frame) == 4);
const _: () = assert!(core::mem::offset_of!(DrmCrtcCrcEntry, crcs) == 8);
const _: () = assert!(size_of::<[u32; 10]>() == 40);
const _: () = assert!(size_of::<DrmCrtcCrc>() == 72);
const _: () = assert!(align_of::<DrmCrtcCrc>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmCrtcCrc, lock) == 0);
const _: () = assert!(size_of::<Spinlock>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmCrtcCrc, source) == 8);
const _: () = assert!(core::mem::offset_of!(DrmCrtcCrc, opened) == 16);
const _: () = assert!(core::mem::offset_of!(DrmCrtcCrc, overflow) == 17);
const _: () = assert!(core::mem::offset_of!(DrmCrtcCrc, entries) == 24);
const _: () = assert!(core::mem::offset_of!(DrmCrtcCrc, head) == 32);
const _: () = assert!(core::mem::offset_of!(DrmCrtcCrc, tail) == 36);
const _: () = assert!(core::mem::offset_of!(DrmCrtcCrc, values_cnt) == 40);
const _: () = assert!(core::mem::offset_of!(DrmCrtcCrc, wq) == 48);
const _: () = assert!(size_of::<WaitQueueHead>() == 24);
