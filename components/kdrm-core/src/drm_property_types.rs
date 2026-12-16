// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_property.h`

use core::{
    ffi::{c_char, c_void},
    mem::{align_of, size_of},
};

use drm_kapi::types::ListHead;

use crate::{drm_device_types::DrmDevice, drm_mode_object_types::DrmModeObject};

#[repr(C)]
/// One named enum entry belonging to a DRM property.
pub struct DrmPropertyEnum {
    /// 64-bit value reported when userspace selects this enum entry.
    pub value: u64,
    /// List node linking this entry into its property's `enum_list`.
    pub head: ListHead,
    /// NUL-terminated 32-byte user-visible enum name.
    pub name: [c_char; 32],
}

#[repr(C, align(8))]
/// A DRM object property exposing metadata and allowed values to userspace.
pub struct DrmProperty {
    /// List node linking this property into `mode_config.property_list`.
    pub head: ListHead,
    /// Base mode object carrying the userspace property ID and refcount.
    pub base: DrmModeObject,
    /// Bitmask of `DRM_MODE_PROP_*` property flags.
    pub flags: u32,
    /// NUL-terminated 32-byte property name.
    pub name: [c_char; 32],
    /// Number of entries in `values`.
    pub num_values: u32,
    /// Allowed values: object type, range bounds, or enum/bitmask values.
    pub values: *mut u64,
    /// DRM device that owns this property.
    pub dev: *mut DrmDevice,
    /// List of `DrmPropertyEnum` entries for enum and bitmask properties.
    pub enum_list: ListHead,
}

#[repr(C, align(8))]
/// A reference-counted immutable binary blob usable as a property value.
pub struct DrmPropertyBlob {
    /// Base mode object carrying the blob ID, properties and reference count.
    pub base: DrmModeObject,
    /// DRM device that owns this blob.
    pub dev: *mut DrmDevice,
    /// List node linking this blob into `mode_config.property_blob_list`.
    pub head_global: ListHead,
    /// List node linking a user-created blob into its file's `blobs` list.
    pub head_file: ListHead,
    /// Payload length in bytes.
    pub length: usize,
    /// Pointer to the immutable `length`-byte payload.
    pub data: *mut c_void,
}

#[repr(C)]
/// Name/value descriptor supplied when creating an enum DRM property.
pub struct DrmPropEnumList {
    /// Numeric value stored when this enum entry is selected.
    pub r#type: i32,
    /// Pointer to the NUL-terminated user-visible entry name.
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
const _: () = assert!(size_of::<DrmPropertyBlob>() == 88);
const _: () = assert!(align_of::<DrmPropertyBlob>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmPropertyBlob, base) == 0);
const _: () = assert!(size_of::<DrmModeObject>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmPropertyBlob, dev) == 32);
const _: () = assert!(core::mem::offset_of!(DrmPropertyBlob, head_global) == 40);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmPropertyBlob, head_file) == 56);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmPropertyBlob, length) == 72);
const _: () = assert!(core::mem::offset_of!(DrmPropertyBlob, data) == 80);
const _: () = assert!(size_of::<DrmPropEnumList>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmPropEnumList, r#type) == 0);
const _: () = assert!(core::mem::offset_of!(DrmPropEnumList, name) == 8);
