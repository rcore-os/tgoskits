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
/// One minor character-device node exposing a DRM device to userspace.
pub struct DrmMinor {
    /// Minor index within the node type's minor range.
    pub index: i32,
    /// Node type (`DRM_MINOR_PRIMARY`, `DRM_MINOR_RENDER` or `DRM_MINOR_ACCEL`).
    pub r#type: i32,
    /// Kernel device object backing this minor node, or null.
    pub kdev: *mut c_void,
    /// DRM device exposed by this minor node.
    pub dev: *mut DrmDevice,
    /// Debugfs symlink pointing at `debugfs_root`, or null.
    pub debugfs_symlink: *mut c_void,
    /// Debugfs root directory for this minor, or null.
    pub debugfs_root: *mut c_void,
}

#[repr(C)]
/// A DRM event pending completion or delivery to a userspace file.
pub struct DrmPendingEvent {
    /// Optional completion signaled when the event is sent.
    pub completion: *mut Completion,
    /// Optional release callback invoked after `completion` is signaled.
    pub completion_release: Option<unsafe extern "C" fn(*mut Completion)>,
    /// Userspace event payload copied into the file's event stream.
    pub event: *mut DrmEvent,
    /// Fence that must signal before the event becomes readable, or null.
    pub fence: *mut DmaFence,
    /// DRM file that owns and receives this event, or null after cancellation.
    pub file_priv: *mut DrmFile,
    /// List node linking a ready event into `DrmFile::event_list`.
    pub link: ListHead,
    /// List node linking a reserved event into `DrmFile::pending_event_list`.
    pub pending_link: ListHead,
}

#[repr(C, align(8))]
// Per-open flags may be observed or changed by concurrent ioctls on shared fds.
// Each scalar is atomic; none publishes unrelated object storage. Master pointers
// retain their separate device/master lookup lock protocol.
/// Per-open DRM file state shared by ioctl, GEM, event and client operations.
pub struct DrmFile {
    /// Whether this file completed DRM authentication.
    pub authenticated: AtomicBool,
    /// Whether stereo mode flags are permitted for this client.
    pub stereo_allowed: AtomicBool,
    /// Whether the universal-planes client capability is enabled.
    pub universal_planes: AtomicBool,
    /// Whether the atomic KMS client capability is enabled.
    pub atomic: AtomicBool,
    /// Whether aspect-ratio mode flags are permitted for this client.
    pub aspect_ratio_allowed: AtomicBool,
    /// Whether writeback connector support is enabled for this client.
    pub writeback_connectors: AtomicBool,
    /// Whether plane color pipeline support is enabled for this client.
    pub plane_color_pipeline: AtomicBool,
    /// Whether this file has ever held DRM master status.
    pub was_master: AtomicBool,
    /// Whether this file currently holds DRM master status.
    pub is_master: AtomicBool,
    /// Whether virtualized cursor plane support is enabled for this client.
    pub supports_virtualized_cursor_plane: AtomicBool,
    /// Master object authentication for this file, or null.
    pub master: *mut DrmMaster,
    /// Spinlock guarding `master` pointer updates and lookups.
    pub master_lookup_lock: Spinlock,
    /// Opaque process identity of the file opener.
    pub pid: *mut c_void,
    /// Globally unique identifier assigned to this DRM client.
    pub client_id: u64,
    /// Authentication magic number associated with this file.
    pub magic: u32,
    /// List node linking this file into a device file or client list.
    pub lhead: ListHead,
    /// Minor through which this file was opened.
    pub minor: *mut DrmMinor,
    /// IDR mapping file-local GEM handles to GEM objects.
    pub object_idr: Idr,
    /// Spinlock protecting `object_idr`.
    pub table_lock: Spinlock,
    /// XArray mapping file-local syncobj handles to sync objects.
    pub syncobj_xa: XArray,
    /// Underlying VFS file backing this DRM file, or null for internal files.
    pub filp: *mut File,
    /// Opaque driver-owned per-file state.
    pub driver_priv: *mut c_void,
    /// List of framebuffers created by this file.
    pub fbs: ListHead,
    /// Mutex protecting `fbs`.
    pub fbs_lock: Mutex,
    /// List of property blobs created by this file.
    pub blobs: ListHead,
    /// Wait queue woken when queued events or event space become available.
    pub event_wait: WaitQueueHead,
    /// List of reserved events that have not yet been sent or cancelled.
    pub pending_event_list: ListHead,
    /// List of ready events waiting to be read by userspace.
    pub event_list: ListHead,
    /// Remaining event queue capacity in bytes.
    pub event_space: i32,
    /// Mutex serializing event reads with event-list teardown.
    pub event_read_lock: Mutex,
    /// Per-file GEM handle and DMA-BUF tracking for PRIME.
    pub prime: DrmPrimeFilePrivate,
    /// NUL-terminated debugfs client name, or null.
    pub client_name: *mut c_char,
    /// Mutex protecting updates to `client_name`.
    pub client_name_lock: Mutex,
    /// Debugfs directory entry for this client, or null.
    pub debugfs_client: *mut c_void,
}

#[repr(C)]
/// Driver-reported GEM memory usage for a file, in bytes.
pub struct DrmMemoryStats {
    /// Bytes in GEM objects shared with another handle or dma-buf.
    pub shared: u64,
    /// Bytes in GEM objects privately owned by this file.
    pub private: u64,
    /// Bytes in GEM objects currently resident in memory.
    pub resident: u64,
    /// Bytes in GEM objects that may be purged under memory pressure.
    pub purgeable: u64,
    /// Bytes in GEM objects reported as actively used when the driver supports it.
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
const _: () = assert!(size_of::<DrmFile>() == 368);
const _: () = assert!(align_of::<DrmFile>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmFile, authenticated) == 0);
const _: () = assert!(core::mem::offset_of!(DrmFile, stereo_allowed) == 1);
const _: () = assert!(core::mem::offset_of!(DrmFile, universal_planes) == 2);
const _: () = assert!(core::mem::offset_of!(DrmFile, atomic) == 3);
const _: () = assert!(core::mem::offset_of!(DrmFile, aspect_ratio_allowed) == 4);
const _: () = assert!(core::mem::offset_of!(DrmFile, writeback_connectors) == 5);
const _: () = assert!(core::mem::offset_of!(DrmFile, plane_color_pipeline) == 6);
const _: () = assert!(core::mem::offset_of!(DrmFile, was_master) == 7);
const _: () = assert!(core::mem::offset_of!(DrmFile, is_master) == 8);
const _: () = assert!(core::mem::offset_of!(DrmFile, supports_virtualized_cursor_plane) == 9);
const _: () = assert!(core::mem::offset_of!(DrmFile, master) == 16);
const _: () = assert!(core::mem::offset_of!(DrmFile, master_lookup_lock) == 24);
const _: () = assert!(size_of::<Spinlock>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmFile, pid) == 32);
const _: () = assert!(core::mem::offset_of!(DrmFile, client_id) == 40);
const _: () = assert!(core::mem::offset_of!(DrmFile, magic) == 48);
const _: () = assert!(core::mem::offset_of!(DrmFile, lhead) == 56);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmFile, minor) == 72);
const _: () = assert!(core::mem::offset_of!(DrmFile, object_idr) == 80);
const _: () = assert!(size_of::<Idr>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmFile, table_lock) == 104);
const _: () = assert!(size_of::<Spinlock>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmFile, syncobj_xa) == 112);
const _: () = assert!(size_of::<XArray>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmFile, filp) == 128);
const _: () = assert!(core::mem::offset_of!(DrmFile, driver_priv) == 136);
const _: () = assert!(core::mem::offset_of!(DrmFile, fbs) == 144);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmFile, fbs_lock) == 160);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmFile, blobs) == 184);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmFile, event_wait) == 200);
const _: () = assert!(size_of::<WaitQueueHead>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmFile, pending_event_list) == 224);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmFile, event_list) == 240);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmFile, event_space) == 256);
const _: () = assert!(core::mem::offset_of!(DrmFile, event_read_lock) == 264);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmFile, prime) == 288);
const _: () = assert!(size_of::<DrmPrimeFilePrivate>() == 40);
const _: () = assert!(core::mem::offset_of!(DrmFile, client_name) == 328);
const _: () = assert!(core::mem::offset_of!(DrmFile, client_name_lock) == 336);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmFile, debugfs_client) == 360);
const _: () = assert!(size_of::<DrmMemoryStats>() == 40);
const _: () = assert!(core::mem::offset_of!(DrmMemoryStats, shared) == 0);
const _: () = assert!(core::mem::offset_of!(DrmMemoryStats, private) == 8);
const _: () = assert!(core::mem::offset_of!(DrmMemoryStats, resident) == 16);
const _: () = assert!(core::mem::offset_of!(DrmMemoryStats, purgeable) == 24);
const _: () = assert!(core::mem::offset_of!(DrmMemoryStats, active) == 32);
