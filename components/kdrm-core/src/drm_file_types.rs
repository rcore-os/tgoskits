// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_file.h`

use core::{
    ffi::{c_char, c_void},
    mem::{align_of, size_of},
    sync::atomic::AtomicBool,
};

use drm_kapi::{
    completion::Completion,
    idr::Idr,
    types::{DmaFence, File, ListHead, Mutex, Spinlock, WaitQueueHead, XArray},
};

use crate::{
    drm_auth_types::DrmMaster, drm_device_types::DrmDevice, drm_prime_types::DrmPrimeFilePrivate,
    uapi_drm_types::DrmEvent,
};

#[repr(C)]
pub struct DrmMinor {
    pub index: i32,
    pub r#type: i32,
    pub kdev: *mut c_void,
    pub dev: *mut DrmDevice,
    pub debugfs_symlink: *mut c_void,
    pub debugfs_root: *mut c_void,
}

#[repr(C)]
pub struct DrmPendingEvent {
    pub completion: *mut Completion,
    pub completion_release: Option<unsafe extern "C" fn(*mut Completion)>,
    pub event: *mut DrmEvent,
    pub fence: *mut DmaFence,
    pub file_priv: *mut DrmFile,
    pub link: ListHead,
    pub pending_link: ListHead,
}

#[repr(C, align(8))]
// Per-open flags may be observed or changed by concurrent ioctls on shared fds.
// Each scalar is atomic; none publishes unrelated object storage. Master pointers
// retain their separate device/master lookup lock protocol.
pub struct DrmFile {
    pub authenticated: AtomicBool,
    pub stereo_allowed: AtomicBool,
    pub universal_planes: AtomicBool,
    pub atomic: AtomicBool,
    pub aspect_ratio_allowed: AtomicBool,
    pub writeback_connectors: AtomicBool,
    pub plane_color_pipeline: AtomicBool,
    pub was_master: AtomicBool,
    pub is_master: AtomicBool,
    pub supports_virtualized_cursor_plane: AtomicBool,
    pub master: *mut DrmMaster,
    pub master_lookup_lock: Spinlock,
    pub pid: *mut c_void,
    pub client_id: u64,
    pub magic: u32,
    pub lhead: ListHead,
    pub minor: *mut DrmMinor,
    pub object_idr: Idr,
    pub table_lock: Spinlock,
    pub syncobj_xa: XArray,
    pub filp: *mut File,
    pub driver_priv: *mut c_void,
    pub fbs: ListHead,
    pub fbs_lock: Mutex,
    pub blobs: ListHead,
    pub event_wait: WaitQueueHead,
    pub pending_event_list: ListHead,
    pub event_list: ListHead,
    pub event_space: i32,
    pub event_read_lock: Mutex,
    pub prime: DrmPrimeFilePrivate,
    pub client_name: *mut c_char,
    pub client_name_lock: Mutex,
    pub debugfs_client: *mut c_void,
}

#[repr(C)]
pub struct DrmMemoryStats {
    pub shared: u64,
    pub private: u64,
    pub resident: u64,
    pub purgeable: u64,
    pub active: u64,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<DrmMinor>() == 40);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmMinor, index) == 0);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmMinor, r#type) == 4);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmMinor, kdev) == 8);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmMinor, dev) == 16);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmMinor, debugfs_symlink) == 24);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmMinor, debugfs_root) == 32);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<DrmPendingEvent>() == 72);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, completion) == 0);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, completion_release) == 8);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, event) == 16);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, fence) == 24);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, file_priv) == 32);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, link) == 40);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<ListHead>() == 16);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, pending_link) == 56);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<ListHead>() == 16);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<DrmFile>() == 368);
const _: () = assert!(align_of::<DrmFile>() == 8);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, authenticated) == 0);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, stereo_allowed) == 1);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, universal_planes) == 2);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, atomic) == 3);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, aspect_ratio_allowed) == 4);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, writeback_connectors) == 5);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, plane_color_pipeline) == 6);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, was_master) == 7);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, is_master) == 8);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, supports_virtualized_cursor_plane) == 9);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, master) == 16);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, master_lookup_lock) == 24);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Spinlock>() == 4);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, pid) == 32);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, client_id) == 40);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, magic) == 48);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, lhead) == 56);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<ListHead>() == 16);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, minor) == 72);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, object_idr) == 80);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Idr>() == 24);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, table_lock) == 104);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Spinlock>() == 4);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, syncobj_xa) == 112);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<XArray>() == 16);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, filp) == 128);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, driver_priv) == 136);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, fbs) == 144);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<ListHead>() == 16);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, fbs_lock) == 160);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Mutex>() == 24);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, blobs) == 184);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<ListHead>() == 16);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, event_wait) == 200);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<WaitQueueHead>() == 24);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, pending_event_list) == 224);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<ListHead>() == 16);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, event_list) == 240);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<ListHead>() == 16);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, event_space) == 256);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, event_read_lock) == 264);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Mutex>() == 24);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, prime) == 288);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<DrmPrimeFilePrivate>() == 40);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, client_name) == 328);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, client_name_lock) == 336);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Mutex>() == 24);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmFile, debugfs_client) == 360);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<DrmMemoryStats>() == 40);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmMemoryStats, shared) == 0);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmMemoryStats, private) == 8);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmMemoryStats, resident) == 16);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmMemoryStats, purgeable) == 24);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::offset_of!(DrmMemoryStats, active) == 32);
