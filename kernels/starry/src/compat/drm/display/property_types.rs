// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Property descriptors and internal storage for immutable property data.
//! A file retains its own blob references separately from the device list.

use alloc::vec::Vec;
use core::{
    ffi::{c_char, c_void},
    mem::size_of,
};

use crate::compat::drm::{
    display::mode_object_types::DrmModeObject, runtime::types::ListHead,
    session::device_types::DrmDevice,
};

/// Display metadata is built before the device becomes visible. Enum
/// names correspond to a prefix of the value table in insertion order.
pub struct DrmProperty {
    pub head: ListHead,
    pub base: DrmModeObject,
    pub flags: u32,
    pub name: [c_char; 32],
    pub(crate) values: Vec<u64>,
    pub dev: *mut DrmDevice,
    pub(crate) enum_names: Vec<[c_char; 32]>,
}

impl Default for DrmProperty {
    fn default() -> Self {
        Self {
            head: ListHead::default(),
            // SAFETY: The unregistered base contains only integer fields,
            // null pointers, an inactive reference count and no callback.
            base: unsafe { core::mem::zeroed() },
            flags: 0,
            name: [0; 32],
            values: Vec::new(),
            dev: core::ptr::null_mut(),
            enum_names: Vec::new(),
        }
    }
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

const _: () = assert!(size_of::<DrmPropEnumList>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmPropEnumList, r#type) == 0);
const _: () = assert!(core::mem::offset_of!(DrmPropEnumList, name) == 8);
