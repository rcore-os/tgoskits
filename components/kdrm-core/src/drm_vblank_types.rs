// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Vblank state and timing for a display controller.

use core::{
    mem::{ManuallyDrop, align_of, size_of},
    sync::atomic::AtomicBool,
};

use drm_kapi::types::{AtomicT, AtomicT64, Hrtimer, Seqlock, Spinlock, TimerList};

use crate::{
    drm_crtc_types::DrmCrtc,
    drm_device_types::DrmDevice,
    drm_file_types::DrmPendingEvent,
    drm_modes_types::DrmDisplayMode,
    uapi_drm_types::{DrmEvent, DrmEventCrtcSequence, DrmEventVblank},
};

#[repr(C)]
pub union DrmPendingVblankEventEvent {
    pub base: ManuallyDrop<DrmEvent>,
    pub vbl: ManuallyDrop<DrmEventVblank>,
    pub seq: ManuallyDrop<DrmEventCrtcSequence>,
}

#[repr(C)]
pub struct DrmPendingVblankEvent {
    pub base: DrmPendingEvent,
    pub pipe: u32,
    pub sequence: u64,
    pub event: DrmPendingVblankEventEvent,
}

#[repr(C)]
pub struct DrmVblankCrtcConfig {
    pub offdelay_ms: i32,
    pub disable_immediate: bool,
}

#[repr(C, align(8))]
pub struct DrmVblankCrtcTimer {
    pub timer: Hrtimer,
    pub interval_lock: Spinlock,
    pub interval: i64,
    pub crtc: *mut DrmCrtc,
}

#[repr(C, align(8))]
pub struct DrmVblankCrtc {
    pub dev: *mut DrmDevice,
    pub(crate) wait_armed: AtomicBool,
    pub disable_timer: TimerList,
    pub seqlock: Seqlock,
    pub count: AtomicT64,
    pub time: i64,
    pub refcount: AtomicT,
    pub last: u32,
    pub max_vblank_count: u32,
    pub inmodeset: u32,
    pub pipe: u32,
    pub framedur_ns: i32,
    pub linedur_ns: i32,
    pub hwmode: DrmDisplayMode,
    pub config: DrmVblankCrtcConfig,
    // Waiters observe this without taking the vblank lock.
    pub enabled: AtomicBool,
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
