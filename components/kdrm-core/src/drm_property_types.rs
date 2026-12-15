// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Property descriptors and internal storage for immutable property data.
//! A file retains its own blob references separately from the device list.

use core::{
    ffi::{c_char, c_void},
    mem::{align_of, size_of},
};

use drm_kapi::types::ListHead;

use crate::{drm_device_types::DrmDevice, drm_mode_object_types::DrmModeObject};

#[repr(C)]
pub struct DrmPropertyEnum {
    pub value: u64,
    pub head: ListHead,
    pub name: [c_char; 32],
}

#[repr(C, align(8))]
pub struct DrmProperty {
    pub head: ListHead,
    pub base: DrmModeObject,
    pub flags: u32,
    pub name: [c_char; 32],
    pub num_values: u32,
    pub values: *mut u64,
    pub dev: *mut DrmDevice,
    pub enum_list: ListHead,
}

/// The trailing payload begins at an eight-byte boundary so it can also
/// hold format modifiers and color lookup tables.
#[repr(C, align(8))]
pub struct DrmPropertyBlob {
    pub base: DrmModeObject,
    pub dev: *mut DrmDevice,
    pub head_global: ListHead,
    pub length: usize,
    pub data: *mut c_void,
}

#[repr(C)]
pub struct DrmPropEnumList {
    pub r#type: i32,
    pub name: *mut c_char,
}

const _: () = assert!(size_of::<DrmPropertyEnum>() == 56);
const _: () = assert!(core::mem::offset_of!(DrmPropertyEnum, value) == 0);
const _: () = assert!(core::mem::offset_of!(DrmPropertyEnum, head) == 8);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmPropertyEnum, name) == 24);
const _: () = assert!(size_of::<[c_char; 32]>() == 32);
const _: () = assert!(size_of::<DrmProperty>() == 120);
const _: () = assert!(align_of::<DrmProperty>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmProperty, head) == 0);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmProperty, base) == 16);
const _: () = assert!(size_of::<DrmModeObject>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmProperty, flags) == 48);
const _: () = assert!(core::mem::offset_of!(DrmProperty, name) == 52);
const _: () = assert!(size_of::<[c_char; 32]>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmProperty, num_values) == 84);
const _: () = assert!(core::mem::offset_of!(DrmProperty, values) == 88);
const _: () = assert!(core::mem::offset_of!(DrmProperty, dev) == 96);
const _: () = assert!(core::mem::offset_of!(DrmProperty, enum_list) == 104);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(size_of::<DrmPropEnumList>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmPropEnumList, r#type) == 0);
const _: () = assert!(core::mem::offset_of!(DrmPropEnumList, name) == 8);
