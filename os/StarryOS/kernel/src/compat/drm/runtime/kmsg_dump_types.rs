// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/linux/kmsg_dump.h`

use core::mem::size_of;

use crate::compat::drm::runtime::types::ListHead;

#[repr(C)]
/// Registered kernel-log dumper that receives panic and shutdown notifications.
pub struct KmsgDumper {
    /// List linkage in the global registry of kmsg dumpers.
    pub list: ListHead,
    /// Callback invoked to dump kernel log records for the requested reason.
    pub dump: Option<unsafe extern "C" fn(*mut KmsgDumper, *mut KmsgDumpDetail)>,
    /// Highest-severity reason for which this dumper requests notification.
    pub max_reason: KmsgDumpReason,
    /// Whether this dumper is currently linked in the global registry.
    pub registered: bool,
}

/// Reason indicating why kernel-log dumping was triggered.
pub type KmsgDumpReason = u32;

#[repr(C)]
/// Opaque kernel-log snapshot details passed to a `KmsgDumper` callback.
pub struct KmsgDumpDetail {
    _opaque: [u8; 0],
}

const _: () = assert!(size_of::<KmsgDumper>() == 32);
const _: () = assert!(core::mem::offset_of!(KmsgDumper, list) == 0);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(KmsgDumper, dump) == 16);
const _: () = assert!(core::mem::offset_of!(KmsgDumper, max_reason) == 24);
const _: () = assert!(size_of::<KmsgDumpReason>() == 4);
const _: () = assert!(core::mem::offset_of!(KmsgDumper, registered) == 28);
