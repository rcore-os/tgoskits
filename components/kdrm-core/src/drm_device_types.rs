// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_device.h`

use core::{
    ffi::{c_char, c_void},
    mem::{align_of, size_of},
    sync::atomic::AtomicBool,
};

use drm_kapi::{
    idr::Idr,
    types::{AtomicT, Kref, ListHead, Mutex, Spinlock},
};

use crate::{
    drm_auth_types::DrmMaster, drm_drv_types::DrmDriver, drm_fb_helper_types::DrmFbHelper,
    drm_file_types::DrmMinor, drm_mode_config_types::DrmModeConfig,
    drm_vblank_types::DrmVblankCrtc, drm_vma_manager_types::DrmVmaOffsetManager,
};

#[repr(C)]
/// Process identity captured when a DRM device is marked wedged.
pub struct DrmWedgeTaskInfo {
    /// Process ID associated with the wedge event.
    pub pid: i32,
    /// NUL-terminated 16-byte process command name.
    pub comm: [c_char; 16],
}

#[repr(C, align(8))]
/// Bookkeeping for resources automatically released during device teardown.
pub struct DrmDeviceManaged {
    /// List head of managed resources owned by the DRM device.
    pub resources: ListHead,
    /// Optional allocation freed after all managed resources have been released.
    pub final_kfree: *mut c_void,
    /// Spinlock protecting concurrent additions to `resources`.
    pub lock: Spinlock,
}

#[repr(C, align(8))]
/// Core DRM device instance shared by graphics and display subsystems.
pub struct DrmDevice {
    /// DRM interface version negotiated for this device.
    pub if_version: i32,
    /// Reference count controlling the lifetime of this device.
    pub r#ref: Kref,
    /// Parent kernel device backing this DRM device, or null.
    pub dev: *mut c_void,
    /// DMA-capable device used for buffer allocation, or null.
    pub dma_dev: *mut c_void,
    /// Managed-resource list and teardown bookkeeping.
    pub managed: DrmDeviceManaged,
    /// Static driver definition controlling this device.
    pub driver: *mut DrmDriver,
    /// Opaque driver-owned per-device state.
    pub dev_private: *mut c_void,
    /// Primary character-device minor, or null if not registered.
    pub primary: *mut DrmMinor,
    /// Render-node minor, or null if not supported.
    pub render: *mut DrmMinor,
    /// Accelerator-node minor, or null if not supported.
    pub accel: *mut DrmMinor,
    /// Whether the device has completed registration and is visible to userspace.
    pub registered: bool,
    /// Current DRM master, or null when no file is master.
    pub master: *mut DrmMaster,
    /// Mount used for huge-page GEM backing files, or null when unavailable.
    pub huge_mnt: *mut c_void,
    /// Active copy of the driver's `DRM_DRIVER_*` feature flags.
    pub driver_features: u32,
    /// Set atomically when the device has been unplugged from the system.
    pub unplugged: AtomicBool,
    /// Anonymous inode used to create kernel-owned DRM file objects.
    pub anon_inode: *mut c_void,
    /// NUL-terminated unique device name used for diagnostics.
    pub unique: *mut c_char,
    /// Mutex serializing changes to the current DRM master.
    pub master_mutex: Mutex,
    /// Number of open user-space DRM files.
    pub open_count: AtomicT,
    /// Mutex protecting `filelist`.
    pub filelist_mutex: Mutex,
    /// List of user-space DRM files open on this device.
    pub filelist: ListHead,
    /// List of internal DRM files created for in-kernel clients.
    pub filelist_internal: ListHead,
    /// Mutex protecting `clientlist`.
    pub clientlist_mutex: Mutex,
    /// List of in-kernel DRM clients attached to this device.
    pub clientlist: ListHead,
    /// List of clients participating in SysRq-driven operations.
    pub client_sysrq_list: ListHead,
    /// Whether vblank interrupts may be disabled immediately after the last user leaves.
    pub vblank_disable_immediate: bool,
    /// Array of per-CRTC vblank state, with `num_crtcs` entries.
    pub vblank: *mut DrmVblankCrtc,
    /// Spinlock serializing vblank timestamp and sequence updates.
    pub vblank_time_lock: Spinlock,
    /// Spinlock protecting vblank enable/disable state and reference counts.
    pub vbl_lock: Spinlock,
    /// Default maximum hardware vblank count used for wraparound handling.
    pub max_vblank_count: u32,
    /// List of pending vblank events awaiting delivery to userspace.
    pub vblank_event_list: ListHead,
    /// Spinlock protecting DRM event lists and vblank event delivery.
    pub event_lock: Spinlock,
    /// Number of CRTCs represented in `vblank`.
    pub num_crtcs: u32,
    /// Mode configuration, object registry and modeset property state.
    pub mode_config: DrmModeConfig,
    /// Mutex protecting `object_name_idr`.
    pub object_name_lock: Mutex,
    /// IDR mapping GEM debug names to live objects.
    pub object_name_idr: Idr,
    /// Manager for fake mmap offsets assigned to buffer objects.
    pub vma_offset_manager: *mut DrmVmaOffsetManager,
    /// Optional VRAM memory manager, or null when the driver does not expose VRAM.
    pub vram_mm: *mut c_void,
    /// Current power-switch state for the graphics device.
    pub switch_power_state: SwitchPowerState,
    /// Optional fbdev emulation helper, or null when disabled.
    pub fb_helper: *mut DrmFbHelper,
    /// Root debugfs directory for this device, or null.
    pub debugfs_root: *mut c_void,
    /// Mutex serializing GEM LRU list updates across the device.
    pub gem_lru_mutex: Mutex,
}

/// Power-management state of the graphics device.
pub type SwitchPowerState = u32;
/// Device is fully powered on and accessible.
pub const DRM_SWITCH_POWER_ON: SwitchPowerState = 0;
/// Device is powered off.
pub const DRM_SWITCH_POWER_OFF: SwitchPowerState = 1;
/// Device is transitioning between power states.
pub const DRM_SWITCH_POWER_CHANGING: SwitchPowerState = 2;
/// Device is runtime-suspended using dynamic power management.
pub const DRM_SWITCH_POWER_DYNAMIC_OFF: SwitchPowerState = 3;

const _: () = assert!(size_of::<DrmWedgeTaskInfo>() == 20);
const _: () = assert!(core::mem::offset_of!(DrmWedgeTaskInfo, pid) == 0);
const _: () = assert!(core::mem::offset_of!(DrmWedgeTaskInfo, comm) == 4);
const _: () = assert!(size_of::<[c_char; 16]>() == 16);
const _: () = assert!(size_of::<DrmDeviceManaged>() == 32);
const _: () = assert!(align_of::<DrmDeviceManaged>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmDeviceManaged, resources) == 0);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmDeviceManaged, final_kfree) == 16);
const _: () = assert!(core::mem::offset_of!(DrmDeviceManaged, lock) == 24);
const _: () = assert!(size_of::<Spinlock>() == 4);
const _: () = assert!(size_of::<DrmDevice>() == 1560);
const _: () = assert!(align_of::<DrmDevice>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmDevice, if_version) == 0);
const _: () = assert!(core::mem::offset_of!(DrmDevice, r#ref) == 4);
const _: () = assert!(size_of::<Kref>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmDevice, dev) == 8);
const _: () = assert!(core::mem::offset_of!(DrmDevice, dma_dev) == 16);
const _: () = assert!(core::mem::offset_of!(DrmDevice, managed) == 24);
const _: () = assert!(core::mem::offset_of!(DrmDevice, driver) == 56);
const _: () = assert!(core::mem::offset_of!(DrmDevice, dev_private) == 64);
const _: () = assert!(core::mem::offset_of!(DrmDevice, primary) == 72);
const _: () = assert!(core::mem::offset_of!(DrmDevice, render) == 80);
const _: () = assert!(core::mem::offset_of!(DrmDevice, accel) == 88);
const _: () = assert!(core::mem::offset_of!(DrmDevice, registered) == 96);
const _: () = assert!(core::mem::offset_of!(DrmDevice, master) == 104);
const _: () = assert!(core::mem::offset_of!(DrmDevice, huge_mnt) == 112);
const _: () = assert!(core::mem::offset_of!(DrmDevice, driver_features) == 120);
const _: () = assert!(core::mem::offset_of!(DrmDevice, unplugged) == 124);
const _: () = assert!(core::mem::offset_of!(DrmDevice, anon_inode) == 128);
const _: () = assert!(core::mem::offset_of!(DrmDevice, unique) == 136);
const _: () = assert!(core::mem::offset_of!(DrmDevice, master_mutex) == 144);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmDevice, open_count) == 168);
const _: () = assert!(size_of::<AtomicT>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmDevice, filelist_mutex) == 176);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmDevice, filelist) == 200);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmDevice, filelist_internal) == 216);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmDevice, clientlist_mutex) == 232);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmDevice, clientlist) == 256);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmDevice, client_sysrq_list) == 272);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmDevice, vblank_disable_immediate) == 288);
const _: () = assert!(core::mem::offset_of!(DrmDevice, vblank) == 296);
const _: () = assert!(core::mem::offset_of!(DrmDevice, vblank_time_lock) == 304);
const _: () = assert!(size_of::<Spinlock>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmDevice, vbl_lock) == 308);
const _: () = assert!(size_of::<Spinlock>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmDevice, max_vblank_count) == 312);
const _: () = assert!(core::mem::offset_of!(DrmDevice, vblank_event_list) == 320);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmDevice, event_lock) == 336);
const _: () = assert!(size_of::<Spinlock>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmDevice, num_crtcs) == 340);
const _: () = assert!(core::mem::offset_of!(DrmDevice, mode_config) == 344);
const _: () = assert!(size_of::<DrmModeConfig>() == 1104);
const _: () = assert!(core::mem::offset_of!(DrmDevice, object_name_lock) == 1448);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmDevice, object_name_idr) == 1472);
const _: () = assert!(size_of::<Idr>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmDevice, vma_offset_manager) == 1496);
const _: () = assert!(core::mem::offset_of!(DrmDevice, vram_mm) == 1504);
const _: () = assert!(core::mem::offset_of!(DrmDevice, switch_power_state) == 1512);
const _: () = assert!(size_of::<SwitchPowerState>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmDevice, fb_helper) == 1520);
const _: () = assert!(core::mem::offset_of!(DrmDevice, debugfs_root) == 1528);
const _: () = assert!(core::mem::offset_of!(DrmDevice, gem_lru_mutex) == 1536);
const _: () = assert!(size_of::<Mutex>() == 24);
