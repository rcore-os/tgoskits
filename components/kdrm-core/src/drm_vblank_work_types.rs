// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_vblank_work.h`

use core::mem::size_of;

use drm_kapi::types::ListHead;

use crate::{drm_vblank_types::DrmVblankCrtc, kernel_placeholder_types::KthreadWork};

#[repr(C)]
/// Deferred work item bound to a CRTC and a target vertical-blank count.
pub struct DrmVblankWork {
    /// Underlying kthread work item used for queueing and execution.
    pub base: KthreadWork,
    /// CRTC vblank state that owns and schedules this work item.
    pub vblank: *mut DrmVblankCrtc,
    /// Vertical-blank sequence count at which the work becomes eligible.
    pub count: u64,
    /// Nonzero once cancellation has been requested so the work will not requeue.
    pub cancelling: i32,
    /// List node linking this item on its CRTC's pending vblank work list.
    pub node: ListHead,
}

const _: () = assert!(size_of::<DrmVblankWork>() == 80);
const _: () = assert!(core::mem::offset_of!(DrmVblankWork, base) == 0);
const _: () = assert!(size_of::<KthreadWork>() == 40);
const _: () = assert!(core::mem::offset_of!(DrmVblankWork, vblank) == 40);
const _: () = assert!(core::mem::offset_of!(DrmVblankWork, count) == 48);
const _: () = assert!(core::mem::offset_of!(DrmVblankWork, cancelling) == 56);
const _: () = assert!(core::mem::offset_of!(DrmVblankWork, node) == 64);
const _: () = assert!(size_of::<ListHead>() == 16);
