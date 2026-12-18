// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_vblank.h`

use core::{
    ffi::c_void,
    mem::{ManuallyDrop, align_of, size_of},
};

use drm_kapi::types::{
    AtomicT, AtomicT64, Hrtimer, ListHead, Seqlock, Spinlock, TimerList, WaitQueueHead,
};

use crate::{
    drm_crtc_types::DrmCrtc,
    drm_device_types::DrmDevice,
    drm_file_types::DrmPendingEvent,
    drm_modes_types::DrmDisplayMode,
    uapi_drm_types::{DrmEvent, DrmEventCrtcSequence, DrmEventVblank},
};

#[repr(C)]
/// Event payload union whose active member matches the pending event type.
pub union DrmPendingVblankEventEvent {
    /// Generic DRM event payload.
    pub base: ManuallyDrop<DrmEvent>,
    /// Vertical-blank event payload.
    pub vbl: ManuallyDrop<DrmEventVblank>,
    /// CRTC sequence event payload.
    pub seq: ManuallyDrop<DrmEventCrtcSequence>,
}

#[repr(C)]
/// A vblank or page-flip event waiting for its target vertical blank.
pub struct DrmPendingVblankEvent {
    /// Common pending-event ownership, fence and list state.
    pub base: DrmPendingEvent,
    /// CRTC pipe index whose vblank will complete the event.
    pub pipe: u32,
    /// Target vblank sequence count, or zero for immediate delivery.
    pub sequence: u64,
    /// Event payload copied to userspace when delivered.
    pub event: DrmPendingVblankEventEvent,
}

#[repr(C)]
/// Runtime configuration for vblank interrupt lifetime on a CRTC.
pub struct DrmVblankCrtcConfig {
    /// Delay in milliseconds before disabling interrupts after the last user;
    /// zero keeps them enabled and a negative value disables immediately.
    pub offdelay_ms: i32,
    /// Whether hardware can disable vblank interrupts immediately after the last user.
    pub disable_immediate: bool,
}

#[repr(C, align(8))]
/// High-resolution timer state used for vblank disable and scheduling work.
pub struct DrmVblankCrtcTimer {
    /// Underlying high-resolution timer.
    pub timer: Hrtimer,
    /// Spinlock protecting updates to `interval`.
    pub interval_lock: Spinlock,
    /// Vblank frame interval stored as nanoseconds.
    pub interval: i64,
    /// CRTC that owns this timer.
    pub crtc: *mut DrmCrtc,
}

#[repr(C, align(8))]
/// Per-CRTC vertical-blanking tracking and scheduling state.
pub struct DrmVblankCrtc {
    /// DRM device that owns this vblank state.
    pub dev: *mut DrmDevice,
    /// Wait queue for tasks waiting on vblank completion.
    pub queue: WaitQueueHead,
    /// Timer used to disable vblank interrupts after the off-delay expires.
    pub disable_timer: TimerList,
    /// Sequence lock coordinating reads of `count` and `time`.
    pub seqlock: Seqlock,
    /// Monotonic software vblank sequence count.
    pub count: AtomicT64,
    /// Timestamp of the most recent vblank in nanoseconds.
    pub time: i64,
    /// Number of active users keeping vblank tracking enabled.
    pub refcount: AtomicT,
    /// Most recent raw hardware vblank counter value.
    pub last: u32,
    /// Per-CRTC hardware vblank counter wrap mask, or zero to use the device default.
    pub max_vblank_count: u32,
    /// Nonzero while a modeset suppresses or reinitializes vblank tracking.
    pub inmodeset: u32,
    /// CRTC pipe index used to select this state.
    pub pipe: u32,
    /// Nominal frame duration in nanoseconds.
    pub framedur_ns: i32,
    /// Nominal scanline duration in nanoseconds.
    pub linedur_ns: i32,
    /// Hardware display mode used to derive line and frame durations.
    pub hwmode: DrmDisplayMode,
    /// Vblank configuration active for the current mode.
    pub config: DrmVblankCrtcConfig,
    /// Whether vblank accounting and interrupts are currently enabled.
    pub enabled: bool,
    /// Kthread worker that executes pending vblank work items.
    pub worker: *mut c_void,
    /// List of `DrmVblankWork` items awaiting their target vblank count.
    pub pending_work: ListHead,
    /// Wait queue woken when pending vblank work is queued or drained.
    pub work_wait_queue: WaitQueueHead,
    /// High-resolution timer bound to this CRTC.
    pub vblank_timer: DrmVblankCrtcTimer,
}

const _: () = assert!(size_of::<DrmPendingVblankEventEvent>() == 32);
const _: () = assert!(size_of::<DrmPendingVblankEvent>() == 120);
const _: () = assert!(core::mem::offset_of!(DrmPendingVblankEvent, base) == 0);
const _: () = assert!(size_of::<DrmPendingEvent>() == 72);
const _: () = assert!(core::mem::offset_of!(DrmPendingVblankEvent, pipe) == 72);
const _: () = assert!(core::mem::offset_of!(DrmPendingVblankEvent, sequence) == 80);
const _: () = assert!(core::mem::offset_of!(DrmPendingVblankEvent, event) == 88);
const _: () = assert!(size_of::<DrmVblankCrtcConfig>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtcConfig, offdelay_ms) == 0);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtcConfig, disable_immediate) == 4);
const _: () = assert!(size_of::<DrmVblankCrtcTimer>() == 104);
const _: () = assert!(align_of::<DrmVblankCrtcTimer>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtcTimer, timer) == 0);
const _: () = assert!(size_of::<Hrtimer>() == 80);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtcTimer, interval_lock) == 80);
const _: () = assert!(size_of::<Spinlock>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtcTimer, interval) == 88);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtcTimer, crtc) == 96);
const _: () = assert!(size_of::<DrmVblankCrtc>() == 416);
const _: () = assert!(align_of::<DrmVblankCrtc>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtc, dev) == 0);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtc, queue) == 8);
const _: () = assert!(size_of::<WaitQueueHead>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtc, disable_timer) == 32);
const _: () = assert!(size_of::<TimerList>() == 40);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtc, seqlock) == 72);
const _: () = assert!(size_of::<Seqlock>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtc, count) == 80);
const _: () = assert!(size_of::<AtomicT64>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtc, time) == 88);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtc, refcount) == 96);
const _: () = assert!(size_of::<AtomicT>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtc, last) == 100);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtc, max_vblank_count) == 104);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtc, inmodeset) == 108);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtc, pipe) == 112);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtc, framedur_ns) == 116);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtc, linedur_ns) == 120);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtc, hwmode) == 128);
const _: () = assert!(size_of::<DrmDisplayMode>() == 120);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtc, config) == 248);
const _: () = assert!(size_of::<DrmVblankCrtcConfig>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtc, enabled) == 256);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtc, worker) == 264);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtc, pending_work) == 272);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtc, work_wait_queue) == 288);
const _: () = assert!(size_of::<WaitQueueHead>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmVblankCrtc, vblank_timer) == 312);
const _: () = assert!(size_of::<DrmVblankCrtcTimer>() == 104);
