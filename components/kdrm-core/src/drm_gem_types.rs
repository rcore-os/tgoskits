// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_gem.h`

use core::{
    ffi::c_void,
    mem::{align_of, size_of},
};

use drm_kapi::types::{File, Kref, ListHead, Mutex, SgTable};

use crate::{
    dma_resv_types::DmaResv, drm_device_types::DrmDevice, drm_file_types::DrmFile,
    drm_print_types::DrmPrinter, drm_vma_manager_types::DrmVmaOffsetNode,
    iosys_map_types::IosysMap,
};

#[repr(C)]
/// Driver callbacks for GEM buffer objects.
pub struct DrmGemObjectFuncs {
    /// Release driver-specific resources when the object is freed.
    pub free: Option<unsafe extern "C" fn(*mut DrmGemObject)>,
    /// Called when a GEM handle is opened in a new file; returns zero or a
    /// negative errno.
    pub open: Option<unsafe extern "C" fn(*mut DrmGemObject, *mut DrmFile) -> i32>,
    /// Called when a GEM handle is closed in a file.
    pub close: Option<unsafe extern "C" fn(*mut DrmGemObject, *mut DrmFile)>,
    /// Print object-specific information with the supplied indentation to a printer.
    pub print_info: Option<unsafe extern "C" fn(*mut DrmPrinter, u32, *mut DrmGemObject)>,
    /// Export the object as a dma-buf using the supplied flags, or return an error pointer.
    pub export: Option<unsafe extern "C" fn(*mut DrmGemObject, i32) -> *mut c_void>,
    /// Pin the object's backing pages in memory; returns zero or a negative errno.
    pub pin: Option<unsafe extern "C" fn(*mut DrmGemObject) -> i32>,
    /// Unpin pages previously pinned by `pin`.
    pub unpin: Option<unsafe extern "C" fn(*mut DrmGemObject)>,
    /// Return a scatter-gather table describing the object's pages, or null on failure.
    pub get_sg_table: Option<unsafe extern "C" fn(*mut DrmGemObject) -> *mut SgTable>,
    /// Map the object for kernel access and fill `IosysMap`; returns zero or a
    /// negative errno.
    pub vmap: Option<unsafe extern "C" fn(*mut DrmGemObject, *mut IosysMap) -> i32>,
    /// Release a kernel mapping created by `vmap`.
    pub vunmap: Option<unsafe extern "C" fn(*mut DrmGemObject, *mut IosysMap)>,
    /// Map the object's pages into a virtual memory area; returns zero or a
    /// negative errno.
    pub mmap: Option<unsafe extern "C" fn(*mut DrmGemObject, *mut c_void) -> i32>,
    /// Evict the object from device-accessible memory; returns zero or a negative errno.
    pub evict: Option<unsafe extern "C" fn(*mut DrmGemObject) -> i32>,
    /// Query object residency and usage as a `DrmGemObjectStatus` bitmask.
    pub status: Option<unsafe extern "C" fn(*mut DrmGemObject) -> DrmGemObjectStatus>,
    /// Return the resident memory size of the object in bytes.
    pub rss: Option<unsafe extern "C" fn(*mut DrmGemObject) -> usize>,
    /// Opaque pointer to the `vm_operations_struct` used when mapping the object.
    pub vm_ops: *mut c_void,
}

#[repr(C)]
/// A least-recently-used list of GEM objects with a cached object count.
pub struct DrmGemLru {
    /// Number of objects currently linked in `list`.
    pub count: i64,
    /// List head linking GEM objects held on this LRU.
    pub list: ListHead,
}

#[repr(C, align(8))]
/// GPU virtual-address linkage state attached to a GEM object.
pub struct DrmGemObjectGpuva {
    /// List of GPU virtual-address mappings associated with the object.
    pub list: ListHead,
    /// Mutex protecting concurrent updates to `list`.
    pub lock: Mutex,
}

#[repr(C, align(8))]
/// Base DRM GEM buffer object representing memory shareable with userspace.
pub struct DrmGemObject {
    /// Kernel reference count controlling object lifetime.
    pub refcount: Kref,
    /// Number of userspace or kernel handles referencing this object.
    pub handle_count: u32,
    /// DRM device that owns this object.
    pub dev: *mut DrmDevice,
    /// Backing shmem file for shmem-backed objects, or null for private objects.
    pub filp: *mut File,
    /// Fake mmap offset node used to map this object into userspace.
    pub vma_node: DrmVmaOffsetNode,
    /// Object size in bytes.
    pub size: usize,
    /// Unique debug name identifier allocated from `object_name_idr`.
    pub name: i32,
    /// Exported dma-buf representing this object, or null when not exported.
    pub dma_buf: *mut c_void,
    /// Import attachment when this object was imported from a dma-buf, or null.
    pub import_attach: *mut c_void,
    /// Active reservation object, or null to use the embedded `_resv`.
    pub resv: *mut DmaResv,
    /// Embedded reservation object used when no external reservation is supplied.
    pub _resv: DmaResv,
    /// GPU virtual-address mappings attached to this object.
    pub gpuva: DrmGemObjectGpuva,
    /// Driver callback table for this object.
    pub funcs: *mut DrmGemObjectFuncs,
    /// Intrusive list node used while the object is on an LRU list.
    pub lru_node: ListHead,
    /// LRU list currently containing this object, or null.
    pub lru: *mut DrmGemLru,
}

/// Bitmask describing GEM object residency and usage status.
pub type DrmGemObjectStatus = u32;
/// Object pages are currently resident in memory.
pub const DRM_GEM_OBJECT_RESIDENT: DrmGemObjectStatus = 1;
/// Object may be purged under memory pressure.
pub const DRM_GEM_OBJECT_PURGEABLE: DrmGemObjectStatus = 2;
/// Object is active on the GPU and should not be evicted.
pub const DRM_GEM_OBJECT_ACTIVE: DrmGemObjectStatus = 4;

const _: () = assert!(size_of::<DrmGemObjectFuncs>() == 120);
const _: () = assert!(core::mem::offset_of!(DrmGemObjectFuncs, free) == 0);
const _: () = assert!(core::mem::offset_of!(DrmGemObjectFuncs, open) == 8);
const _: () = assert!(core::mem::offset_of!(DrmGemObjectFuncs, close) == 16);
const _: () = assert!(core::mem::offset_of!(DrmGemObjectFuncs, print_info) == 24);
const _: () = assert!(core::mem::offset_of!(DrmGemObjectFuncs, export) == 32);
const _: () = assert!(core::mem::offset_of!(DrmGemObjectFuncs, pin) == 40);
const _: () = assert!(core::mem::offset_of!(DrmGemObjectFuncs, unpin) == 48);
const _: () = assert!(core::mem::offset_of!(DrmGemObjectFuncs, get_sg_table) == 56);
const _: () = assert!(core::mem::offset_of!(DrmGemObjectFuncs, vmap) == 64);
const _: () = assert!(core::mem::offset_of!(DrmGemObjectFuncs, vunmap) == 72);
const _: () = assert!(core::mem::offset_of!(DrmGemObjectFuncs, mmap) == 80);
const _: () = assert!(core::mem::offset_of!(DrmGemObjectFuncs, evict) == 88);
const _: () = assert!(core::mem::offset_of!(DrmGemObjectFuncs, status) == 96);
const _: () = assert!(core::mem::offset_of!(DrmGemObjectFuncs, rss) == 104);
const _: () = assert!(core::mem::offset_of!(DrmGemObjectFuncs, vm_ops) == 112);
const _: () = assert!(size_of::<DrmGemLru>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmGemLru, count) == 0);
const _: () = assert!(core::mem::offset_of!(DrmGemLru, list) == 8);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(size_of::<DrmGemObjectGpuva>() == 40);
const _: () = assert!(align_of::<DrmGemObjectGpuva>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmGemObjectGpuva, list) == 0);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmGemObjectGpuva, lock) == 16);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(size_of::<DrmGemObject>() == 368);
const _: () = assert!(align_of::<DrmGemObject>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmGemObject, refcount) == 0);
const _: () = assert!(size_of::<Kref>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmGemObject, handle_count) == 4);
const _: () = assert!(core::mem::offset_of!(DrmGemObject, dev) == 8);
const _: () = assert!(core::mem::offset_of!(DrmGemObject, filp) == 16);
const _: () = assert!(core::mem::offset_of!(DrmGemObject, vma_node) == 24);
const _: () = assert!(size_of::<DrmVmaOffsetNode>() == 192);
const _: () = assert!(core::mem::offset_of!(DrmGemObject, size) == 216);
const _: () = assert!(core::mem::offset_of!(DrmGemObject, name) == 224);
const _: () = assert!(core::mem::offset_of!(DrmGemObject, dma_buf) == 232);
const _: () = assert!(core::mem::offset_of!(DrmGemObject, import_attach) == 240);
const _: () = assert!(core::mem::offset_of!(DrmGemObject, resv) == 248);
const _: () = assert!(core::mem::offset_of!(DrmGemObject, _resv) == 256);
const _: () = assert!(size_of::<DmaResv>() == 40);
const _: () = assert!(core::mem::offset_of!(DrmGemObject, gpuva) == 296);
const _: () = assert!(core::mem::offset_of!(DrmGemObject, funcs) == 336);
const _: () = assert!(core::mem::offset_of!(DrmGemObject, lru_node) == 344);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmGemObject, lru) == 360);
