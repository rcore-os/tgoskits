// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Most types follow the reference Linux layout. DrmFile is internal;
// its syncobj storage is owned by Rust and has no external layout contract.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_file.h`

use core::{ffi::c_void, mem::size_of, sync::atomic::AtomicBool};

use drm_kapi::{
    completion::Completion,
    types::{DmaFence, File, ListHead, Mutex, Spinlock, WaitQueueHead},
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
#[derive(Default)]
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
    pub client_id: u64,
    pub magic: u32,
    pub lhead: ListHead,
    pub minor: *mut DrmMinor,
    pub(crate) gem_handles: crate::handles::Handles<crate::drm_gem_upstream::GemHandle>,
    pub(crate) syncobj_handles: Option<crate::drm_syncobj_upstream::SyncobjHandles>,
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
    pub client_name: ClientName,
}

/// A file owns its bounded, printable client label. Zero bytes represent
/// the empty suffix, including the initial all-zero file state.
pub struct ClientName(spin::Mutex<[u8; Self::CAPACITY]>);

impl Default for ClientName {
    fn default() -> Self {
        Self(spin::Mutex::new([0; Self::CAPACITY]))
    }
}

impl ClientName {
    /// Linux counts the printable bytes, excluding any terminator.
    pub const CAPACITY: usize = crate::uapi_drm_consts::DRM_CLIENT_NAME_MAX_LEN as usize;

    /// Publish a complete name only after validating the entire input.
    pub fn replace(&self, name: &[u8]) -> bool {
        if name.len() > Self::CAPACITY || !name.iter().all(u8::is_ascii_graphic) {
            return false;
        }
        let mut next = [0; Self::CAPACITY];
        next[..name.len()].copy_from_slice(name);
        *self.0.lock() = next;
        true
    }

    pub(crate) fn snapshot(&self) -> [u8; Self::CAPACITY] {
        *self.0.lock()
    }
}

#[repr(C)]
pub struct DrmMemoryStats {
    pub shared: u64,
    pub private: u64,
    pub resident: u64,
    pub purgeable: u64,
    pub active: u64,
}

const _: () = assert!(size_of::<DrmMinor>() == 40);
const _: () = assert!(core::mem::offset_of!(DrmMinor, index) == 0);
const _: () = assert!(core::mem::offset_of!(DrmMinor, r#type) == 4);
const _: () = assert!(core::mem::offset_of!(DrmMinor, kdev) == 8);
const _: () = assert!(core::mem::offset_of!(DrmMinor, dev) == 16);
const _: () = assert!(core::mem::offset_of!(DrmMinor, debugfs_symlink) == 24);
const _: () = assert!(core::mem::offset_of!(DrmMinor, debugfs_root) == 32);
const _: () = assert!(size_of::<DrmPendingEvent>() == 72);
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, completion) == 0);
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, completion_release) == 8);
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, event) == 16);
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, fence) == 24);
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, file_priv) == 32);
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, link) == 40);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmPendingEvent, pending_link) == 56);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(size_of::<DrmMemoryStats>() == 40);
const _: () = assert!(core::mem::offset_of!(DrmMemoryStats, shared) == 0);
const _: () = assert!(core::mem::offset_of!(DrmMemoryStats, private) == 8);
const _: () = assert!(core::mem::offset_of!(DrmMemoryStats, resident) == 16);
const _: () = assert!(core::mem::offset_of!(DrmMemoryStats, purgeable) == 24);
const _: () = assert!(core::mem::offset_of!(DrmMemoryStats, active) == 32);
