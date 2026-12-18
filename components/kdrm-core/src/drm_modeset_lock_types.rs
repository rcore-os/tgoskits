// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_modeset_lock.h`

use core::mem::{align_of, size_of};

use drm_kapi::{
    types::{ListHead, WwAcquireCtx},
    ww_mutex::WwMutex,
};

#[repr(C)]
/// Shared acquire context for DRM modeset locks using wound/wait ordering.
pub struct DrmModesetAcquireCtx {
    /// Underlying wound/wait acquire context and contended-lock bookkeeping.
    pub ww_ctx: WwAcquireCtx,
    /// First contended modeset lock encountered, used to unwind and retry.
    pub contended: *mut DrmModesetLock,
    /// Stack depot handle recording the contention site for diagnostics.
    pub stack_depot: u32,
    /// List of modeset locks currently owned by this acquire context.
    pub locked: ListHead,
    /// When true, fail immediately instead of sleeping while acquiring locks.
    pub trylock_only: bool,
    /// When true, sleeping lock acquisitions may be interrupted by signals.
    pub interruptible: bool,
}

#[repr(C, align(8))]
/// Preferred DRM modeset lock with an intrusive acquisition-list node.
pub struct DrmModesetLock {
    /// Wound/wait mutex that serializes mutable modeset state.
    pub mutex: WwMutex,
    /// Intrusive list node used by an acquire context to record held locks.
    pub head: ListHead,
}

const _: () = assert!(size_of::<DrmModesetAcquireCtx>() == 64);
const _: () = assert!(core::mem::offset_of!(DrmModesetAcquireCtx, ww_ctx) == 0);
const _: () = assert!(size_of::<WwAcquireCtx>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmModesetAcquireCtx, contended) == 24);
const _: () = assert!(core::mem::offset_of!(DrmModesetAcquireCtx, stack_depot) == 32);
const _: () = assert!(core::mem::offset_of!(DrmModesetAcquireCtx, locked) == 40);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModesetAcquireCtx, trylock_only) == 56);
const _: () = assert!(core::mem::offset_of!(DrmModesetAcquireCtx, interruptible) == 57);
const _: () = assert!(size_of::<DrmModesetLock>() == 48);
const _: () = assert!(align_of::<DrmModesetLock>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmModesetLock, mutex) == 0);
const _: () = assert!(size_of::<WwMutex>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmModesetLock, head) == 32);
const _: () = assert!(size_of::<ListHead>() == 16);
