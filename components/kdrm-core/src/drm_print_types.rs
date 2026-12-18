// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_print.h`

use core::{
    ffi::{c_char, c_void},
    mem::size_of,
};

#[repr(C)]
/// Line-numbering state used by line-prefixed DRM printers.
pub struct DrmPrinterLine {
    /// Series number printed before each line counter, or zero for none.
    pub series: u32,
    /// Monotonically incremented per-line counter with wrapping arithmetic.
    pub counter: u32,
}

#[repr(C)]
/// Abstract destination for DRM diagnostics, state dumps and fdinfo output.
pub struct DrmPrinter {
    /// Formatted output callback; this port passes a pointer to a Rust `&str`.
    pub printfn: Option<unsafe extern "C" fn(*mut DrmPrinter, *mut c_void)>,
    /// Raw NUL-terminated string output callback, or null to fall back to `printfn`.
    pub puts: Option<unsafe extern "C" fn(*mut DrmPrinter, *mut c_char)>,
    /// Opaque backend-specific destination state.
    pub arg: *mut c_void,
    /// Optional DRM device pointer used to prefix kernel log messages.
    pub origin: *mut c_void,
    /// Optional NUL-terminated line prefix, or null.
    pub prefix: *mut c_char,
    /// Numbering state used by line-formatted printers.
    pub line: DrmPrinterLine,
    /// Debug category used to filter debug-level printer output.
    pub category: DrmDebugCategory,
}

#[repr(C)]
/// Cursor and bounds state used by coredump output printers.
pub struct DrmPrintIterator {
    /// Destination byte buffer, or null to count output without writing.
    pub data: *mut c_void,
    /// Byte offset in the conceptual stream at which copying begins.
    pub start: isize,
    /// Number of bytes still available in `data`.
    pub remain: isize,
    /// Current byte position in the conceptual output stream.
    pub offset: isize,
}

/// DRM debug category index used for per-category debug filtering.
pub type DrmDebugCategory = u32;
/// Core DRM framework diagnostics.
pub const DRM_UT_CORE: DrmDebugCategory = 0;
/// Driver-specific diagnostics.
pub const DRM_UT_DRIVER: DrmDebugCategory = 1;
/// Kernel mode-setting diagnostics.
pub const DRM_UT_KMS: DrmDebugCategory = 2;
/// PRIME and DMA-BUF sharing diagnostics.
pub const DRM_UT_PRIME: DrmDebugCategory = 3;
/// Atomic modeset state and commit diagnostics.
pub const DRM_UT_ATOMIC: DrmDebugCategory = 4;
/// Vertical-blanking diagnostics.
pub const DRM_UT_VBL: DrmDebugCategory = 5;
/// DRM object and atomic state dump output.
pub const DRM_UT_STATE: DrmDebugCategory = 6;
/// DRM lease diagnostics.
pub const DRM_UT_LEASE: DrmDebugCategory = 7;
/// DisplayPort helper diagnostics.
pub const DRM_UT_DP: DrmDebugCategory = 8;
/// DRM-managed resource diagnostics.
pub const DRM_UT_DRMRES: DrmDebugCategory = 9;

const _: () = assert!(size_of::<DrmPrinterLine>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmPrinterLine, series) == 0);
const _: () = assert!(core::mem::offset_of!(DrmPrinterLine, counter) == 4);
const _: () = assert!(size_of::<DrmPrinter>() == 56);
const _: () = assert!(core::mem::offset_of!(DrmPrinter, printfn) == 0);
const _: () = assert!(core::mem::offset_of!(DrmPrinter, puts) == 8);
const _: () = assert!(core::mem::offset_of!(DrmPrinter, arg) == 16);
const _: () = assert!(core::mem::offset_of!(DrmPrinter, origin) == 24);
const _: () = assert!(core::mem::offset_of!(DrmPrinter, prefix) == 32);
const _: () = assert!(core::mem::offset_of!(DrmPrinter, line) == 40);
const _: () = assert!(core::mem::offset_of!(DrmPrinter, category) == 48);
const _: () = assert!(size_of::<DrmDebugCategory>() == 4);
const _: () = assert!(size_of::<DrmPrintIterator>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmPrintIterator, data) == 0);
const _: () = assert!(core::mem::offset_of!(DrmPrintIterator, start) == 8);
const _: () = assert!(core::mem::offset_of!(DrmPrintIterator, remain) == 16);
const _: () = assert!(core::mem::offset_of!(DrmPrintIterator, offset) == 24);
