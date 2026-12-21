// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Vblank state and timing for a display controller.

use core::{
    mem::{ManuallyDrop, size_of},
    sync::atomic::AtomicBool,
};

use ax_task::sync::{WaitQueue, irq::IrqWaitCell};

use linux_drm_uapi::uapi_drm_types::{DrmEvent, DrmEventCrtcSequence, DrmEventVblank};

use crate::compat::drm::{
    display::{modes_types::DrmDisplayMode, vblank_timer::Timer},
    runtime::types::{AtomicT, AtomicT64, Seqlock},
    session::{device_types::DrmDevice, file_types::DrmPendingEvent},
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
pub struct DrmVblankCrtc {
    pub dev: *mut DrmDevice,
    pub(crate) wait_armed: AtomicBool,
    /// Task-context waiters for this CRTC.
    pub(crate) waiters: WaitQueue,
    /// IRQ producers publish only to this fixed-owner cell.
    pub(crate) irq_event: IrqWaitCell,
    pub(crate) irq_worker_stop: AtomicBool,
    pub(crate) irq_worker_active: AtomicBool,
    pub(crate) irq_worker_done: WaitQueue,
    pub(crate) disable_timer: Timer,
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
    pub(crate) vblank_timer: Timer,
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
