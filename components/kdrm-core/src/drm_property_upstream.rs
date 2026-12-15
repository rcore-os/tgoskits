// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Display property descriptors, value validation and immutable blobs.

use alloc::boxed::Box;
use core::{
    ffi::{c_char, c_void},
    mem::{offset_of, size_of},
};

use drm_kapi::{
    assert::warn_on,
    config::{EINVAL, ENOENT, ENOMEM, EPERM, GFP_KERNEL},
    list::{list_add_tail, list_del},
    memory::{kvfree, kzalloc},
    types::Kref,
};

use crate::{
    drm_device_types::DrmDevice,
    drm_file_types::DrmFile,
    drm_file_upstream::OpenFile,
    drm_mode_object_types::DrmModeObject,
    drm_mode_object_upstream::{
        __drm_mode_object_add, __drm_mode_object_find, drm_mode_object_add, drm_mode_object_find,
        drm_mode_object_get, drm_mode_object_put, drm_mode_object_unregister,
        drm_object_property_set_value, mutex_lock, mutex_unlock,
    },
    drm_property_types::{DrmPropEnumList, DrmProperty, DrmPropertyBlob},
    uapi_drm_consts::{
        DRM_MODE_OBJECT_BLOB, DRM_MODE_OBJECT_PROPERTY, DRM_MODE_PROP_ATOMIC,
        DRM_MODE_PROP_BITMASK, DRM_MODE_PROP_BLOB, DRM_MODE_PROP_ENUM, DRM_MODE_PROP_EXTENDED_TYPE,
        DRM_MODE_PROP_IMMUTABLE, DRM_MODE_PROP_LEGACY_TYPE, DRM_MODE_PROP_OBJECT,
        DRM_MODE_PROP_RANGE, DRM_MODE_PROP_SIGNED_RANGE,
    },
};

/// `DRM_PROP_NAME_LEN` (include/drm/drm_property.h).
pub const DRM_PROP_NAME_LEN: usize = 32;

// upstream: include/drm/drm_property.h drm_property_type_is()
/// # Safety
///
/// `property` must be non-null, properly aligned, and point to an initialized `DrmProperty`
/// whose `flags` field is valid for reading without concurrent unsynchronized writes.
pub(crate) unsafe fn drm_property_type_is(property: *mut DrmProperty, r#type: u32) -> bool {
    // SAFETY: `property` is non-null and points to an initialized `DrmProperty` per the function's safety contract.
    let flags = unsafe { (*property).flags };
    // instanceof for props.. handles extended type vs original types:
    if flags & DRM_MODE_PROP_EXTENDED_TYPE != 0 {
        return (flags & DRM_MODE_PROP_EXTENDED_TYPE) == r#type;
    }
    flags & r#type != 0
}

// upstream: include/drm/drm_property.h obj_to_property()
/// # Safety
///
/// `obj` must be a non-null pointer to the embedded `base` field of an allocated `DrmProperty`
/// struct so that subtracting `offset_of!(DrmProperty, base)` yields a valid pointer within the same allocation.
pub(crate) unsafe fn obj_to_property(obj: *mut DrmModeObject) -> *mut DrmProperty {
    // SAFETY: per the function's safety contract, `obj` points to the `base` member of a live `DrmProperty`, so stepping back by its offset stays within that object.
    unsafe {
        obj.cast::<u8>()
            .sub(offset_of!(DrmProperty, base))
            .cast::<DrmProperty>()
    }
}

// upstream: include/drm/drm_property.h obj_to_blob()
/// # Safety
///
/// `obj` must be a non-null pointer to the embedded `base` field of an allocated `DrmPropertyBlob`
/// struct so that subtracting `offset_of!(DrmPropertyBlob, base)` yields a valid pointer within the same allocation.
pub(crate) unsafe fn obj_to_blob(obj: *mut DrmModeObject) -> *mut DrmPropertyBlob {
    // SAFETY: per the function's safety contract, `obj` points to the `base` member of a live `DrmPropertyBlob`, so stepping back by its offset stays within that object.
    unsafe {
        obj.cast::<u8>()
            .sub(offset_of!(DrmPropertyBlob, base))
            .cast::<DrmPropertyBlob>()
    }
}

// upstream: include/drm/drm_property.h drm_property_find()
/// # Safety
///
/// - `dev` must be non-null and point to an initialized, live `DrmDevice` whose mode-config registry is accessible.
/// - If `file_priv` is non-null, it must point to an initialized, live `DrmFile` structure.
/// - Caller must preserve appropriate synchronization (e.g. mode-config lock or registry lifetime) for the lookup.
pub(crate) unsafe fn drm_property_find(
    dev: *mut DrmDevice,
    file_priv: *mut DrmFile,
    id: u32,
) -> *mut DrmProperty {
    // SAFETY: `dev` is live and `file_priv` is null or an open `DrmFile` per the function's safety contract.
    let mo = unsafe { drm_mode_object_find(dev, file_priv, id, DRM_MODE_OBJECT_PROPERTY) };
    if mo.is_null() {
        core::ptr::null_mut()
    } else {
        // SAFETY: `mo` is non-null here and comes from the property-typed lookup above, so it is the `base` member of a live `DrmProperty`.
        unsafe { obj_to_property(mo) }
    }
}

/// Logs a DRM atomic debug message (`drm_dbg_atomic()`), via the kapi logger.
macro_rules! drm_dbg_atomic {
    ($device:expr, $format:expr $(, $argument:expr)* $(,)?) => {
        drm_kapi::drm_dbg!($device, $format $(, $argument)*)
    };
}

/// `strlen()` on a NUL-terminated C string.
///
/// # Safety
///
/// `s` must be non-null, properly aligned, and point to a contiguous sequence of readable
/// bytes terminated by a NUL byte (`0`) that is not concurrently mutated during this call.
unsafe fn c_strlen(s: *const c_char) -> usize {
    let mut len = 0usize;
    // SAFETY: `s` is a NUL-terminated string per the function's safety contract; the loop stops at the NUL, so `s.add(len)` stays within the string.
    while unsafe { *s.add(len) != 0 } {
        len += 1;
    }
    len
}

/// `strscpy_pad()`: copies at most `dst.len() - 1` bytes and zero-fills the rest.
///
/// # Safety
///
/// - `dst` must be non-null and point to a writable memory buffer of at least `size` bytes.
/// - `src` must be non-null and point to a valid NUL-terminated C string in readable memory.
/// - The memory ranges of `dst` and `src` must not overlap.
unsafe fn strscpy_pad(dst: *mut c_char, src: *const c_char, size: usize) {
    let mut i = 0usize;
    while i + 1 < size {
        // SAFETY: every byte before index `i` was non-NUL, so `src[i]` lies within the NUL-terminated string `src` per the function's safety contract.
        let c = unsafe { *src.add(i) };
        // SAFETY: the loop condition gives `i < size`, and `dst` is writable for `size` bytes per the function's safety contract.
        unsafe { *dst.add(i) = c };
        if c == 0 {
            break;
        }
        i += 1;
    }
    while i < size {
        // SAFETY: the loop condition gives `i < size`, and `dst` is writable for `size` bytes per the function's safety contract.
        unsafe { *dst.add(i) = 0 };
        i += 1;
    }
}

/// `container_of(kref, struct drm_property_blob, base.refcount)`.
///
/// # Safety
///
/// `kref` must be a non-null pointer to the `base.refcount` field of an allocated `DrmPropertyBlob`
/// struct so that subtracting the offset of `base.refcount` yields a valid pointer within the same allocation.
unsafe fn blob_from_kref(kref: *mut Kref) -> *mut DrmPropertyBlob {
    // SAFETY: per the function's safety contract, `kref` is the `base.refcount` member of a live `DrmPropertyBlob`, so stepping back by these offsets stays within that object.
    unsafe {
        kref.cast::<u8>()
            .sub(offset_of!(DrmModeObject, refcount))
            .sub(offset_of!(DrmPropertyBlob, base))
            .cast::<DrmPropertyBlob>()
    }
}

// upstream: drm_property.c drm_property_flags_valid()
fn drm_property_flags_valid(flags: u32) -> bool {
    let legacy_type = flags & DRM_MODE_PROP_LEGACY_TYPE;
    let ext_type = flags & DRM_MODE_PROP_EXTENDED_TYPE;

    // Reject undefined/deprecated flags
    if flags
        & !(DRM_MODE_PROP_LEGACY_TYPE
            | DRM_MODE_PROP_EXTENDED_TYPE
            | DRM_MODE_PROP_IMMUTABLE
            | DRM_MODE_PROP_ATOMIC)
        != 0
    {
        return false;
    }

    // We want either a legacy type or an extended type, but not both
    if legacy_type == 0 && ext_type == 0 || legacy_type != 0 && ext_type != 0 {
        return false;
    }

    // Only one legacy type at a time please
    if legacy_type != 0 && !legacy_type.is_power_of_two() {
        return false;
    }

    true
}

// upstream: drm_property.c drm_property_create()
#[unsafe(no_mangle)]
/// # Safety
///
/// - `dev` must be non-null and point to a live, initialized `DrmDevice`.
/// - `name` must be non-null and point to a readable NUL-terminated C string representing the property name.
/// - `num_values` must be non-negative.
/// - Caller must hold `dev->mode_config.mutex` (or call during early device initialization before concurrent registration).
pub unsafe extern "C" fn drm_property_create(
    dev: *mut DrmDevice,
    flags: u32,
    name: *const c_char,
    num_values: i32,
) -> *mut DrmProperty {
    let Ok(count) = usize::try_from(num_values) else {
        return core::ptr::null_mut();
    };
    // SAFETY: The caller supplies a terminated name and exclusive access to
    // the device configuration. The box has a stable address before linking.
    unsafe {
        if warn_on(!drm_property_flags_valid(flags)) || warn_on(c_strlen(name) >= DRM_PROP_NAME_LEN)
        {
            return core::ptr::null_mut();
        }
        let Ok(mut property) = Box::try_new(DrmProperty {
            dev,
            flags,
            ..DrmProperty::default()
        }) else {
            return core::ptr::null_mut();
        };
        if property.values.try_reserve_exact(count).is_err() {
            return core::ptr::null_mut();
        }
        property.values.resize(count, 0);
        strscpy_pad(property.name.as_mut_ptr(), name, DRM_PROP_NAME_LEN);
        let property = Box::into_raw(property);
        if drm_mode_object_add(dev, &raw mut (*property).base, DRM_MODE_OBJECT_PROPERTY) != 0 {
            drop(Box::from_raw(property));
            return core::ptr::null_mut();
        }
        list_add_tail(
            &raw mut (*property).head,
            &raw mut (*dev).mode_config.property_list,
        );
        property
    }
}

// upstream: drm_property.c drm_property_create_enum()
#[unsafe(no_mangle)]
/// # Safety
///
/// - `dev` must be non-null and point to an initialized, live `DrmDevice`.
/// - `name` must be non-null and point to a readable NUL-terminated C string.
/// - If `num_values > 0`, `props` must point to a readable array of at least `num_values` initialized `DrmPropEnumList` elements, each containing a valid NUL-terminated `name` C string.
/// - `num_values` must be non-negative.
/// - Caller must hold `dev->mode_config.mutex` (or call during early device registration).
pub unsafe extern "C" fn drm_property_create_enum(
    dev: *mut DrmDevice,
    mut flags: u32,
    name: *const c_char,
    props: *const DrmPropEnumList,
    num_values: i32,
) -> *mut DrmProperty {
    // SAFETY: `dev` and `name` are forwarded to `drm_property_create`; `props.add(i)` accesses elements `0..num_values` within the caller-guaranteed array bounds of `props`, and any failure unregisters and destroys the partially constructed property via `drm_property_destroy`.
    unsafe {
        flags |= DRM_MODE_PROP_ENUM;

        let property = drm_property_create(dev, flags, name, num_values);
        if property.is_null() {
            return core::ptr::null_mut();
        }

        for i in 0..num_values as usize {
            let ret = drm_property_add_enum(
                property,
                (*props.add(i)).r#type as u64,
                (*props.add(i)).name,
            );
            if ret != 0 {
                drm_property_destroy(dev, property);
                return core::ptr::null_mut();
            }
        }

        property
    }
}

// upstream: drm_property.c drm_property_create_bitmask()
#[unsafe(no_mangle)]
/// # Safety
///
/// - `dev` must be non-null and point to an initialized, live `DrmDevice`.
/// - `name` must be non-null and point to a readable NUL-terminated C string.
/// - If `num_props > 0`, `props` must point to a readable array of at least `num_props` initialized `DrmPropEnumList` elements, each containing a valid NUL-terminated `name` C string.
/// - `num_props` must be non-negative.
/// - Caller must hold `dev->mode_config.mutex` (or call during early device registration).
pub unsafe extern "C" fn drm_property_create_bitmask(
    dev: *mut DrmDevice,
    mut flags: u32,
    name: *const c_char,
    props: *const DrmPropEnumList,
    num_props: i32,
    supported_bits: u64,
) -> *mut DrmProperty {
    // SAFETY: `dev` and `name` are forwarded to `drm_property_create` with `num_values` derived from `supported_bits.count_ones()`; `props.add(i)` reads elements within caller-guaranteed bounds `0..num_props`, and failures are rolled back via `drm_property_destroy`.
    unsafe {
        let num_values = supported_bits.count_ones() as i32;

        flags |= DRM_MODE_PROP_BITMASK;

        let property = drm_property_create(dev, flags, name, num_values);
        if property.is_null() {
            return core::ptr::null_mut();
        }

        for i in 0..num_props as usize {
            if supported_bits & (1u64 << (*props.add(i)).r#type) == 0 {
                continue;
            }

            let ret = drm_property_add_enum(
                property,
                (*props.add(i)).r#type as u64,
                (*props.add(i)).name,
            );
            if ret != 0 {
                drm_property_destroy(dev, property);
                return core::ptr::null_mut();
            }
        }

        property
    }
}

// upstream: drm_property.c property_create_range()
/// # Safety
///
/// - `dev` must point to an initialized, live `DrmDevice`.
/// - `name` must point to a valid NUL-terminated C string.
/// - Caller must hold `dev->mode_config.mutex` if required.
unsafe fn property_create_range(
    dev: *mut DrmDevice,
    flags: u32,
    name: *const c_char,
    min: u64,
    max: u64,
) -> *mut DrmProperty {
    // SAFETY: `drm_property_create(dev, flags, name, 2)` allocates a 2-element values array; if successful, offsets 0 and 1 are within bounds for storing `min` and `max`.
    unsafe {
        let property = drm_property_create(dev, flags, name, 2);
        if property.is_null() {
            return core::ptr::null_mut();
        }

        (*property).values.copy_from_slice(&[min, max]);

        property
    }
}

// upstream: drm_property.c drm_property_create_range()
#[unsafe(no_mangle)]
/// # Safety
///
/// - `dev` must point to an initialized, live `DrmDevice`.
/// - `name` must point to a valid NUL-terminated C string.
/// - Caller must hold `dev->mode_config.mutex` (or call during early device registration).
pub unsafe extern "C" fn drm_property_create_range(
    dev: *mut DrmDevice,
    flags: u32,
    name: *const c_char,
    min: u64,
    max: u64,
) -> *mut DrmProperty {
    // SAFETY: `dev` and `name` satisfy preconditions of `property_create_range` per function contract with `DRM_MODE_PROP_RANGE` flag set.
    unsafe { property_create_range(dev, DRM_MODE_PROP_RANGE | flags, name, min, max) }
}

// upstream: drm_property.c drm_property_create_signed_range()
#[unsafe(no_mangle)]
/// # Safety
///
/// - `dev` must point to an initialized, live `DrmDevice`.
/// - `name` must point to a valid NUL-terminated C string.
/// - Caller must hold `dev->mode_config.mutex` (or call during early device registration).
pub unsafe extern "C" fn drm_property_create_signed_range(
    dev: *mut DrmDevice,
    flags: u32,
    name: *const c_char,
    min: i64,
    max: i64,
) -> *mut DrmProperty {
    // SAFETY: `dev` and `name` satisfy preconditions of `property_create_range` per function contract; `min` and `max` bit-casts to `u64` are stored for `DRM_MODE_PROP_SIGNED_RANGE`.
    unsafe {
        property_create_range(
            dev,
            DRM_MODE_PROP_SIGNED_RANGE | flags,
            name,
            min as u64,
            max as u64,
        )
    }
}

// upstream: drm_property.c drm_property_create_object()
#[unsafe(no_mangle)]
/// # Safety
///
/// - `dev` must point to an initialized, live `DrmDevice`.
/// - `name` must point to a valid NUL-terminated C string.
/// - Caller must hold `dev->mode_config.mutex` (or call during early device registration).
pub unsafe extern "C" fn drm_property_create_object(
    dev: *mut DrmDevice,
    mut flags: u32,
    name: *const c_char,
    r#type: u32,
) -> *mut DrmProperty {
    // SAFETY: `drm_property_create(dev, flags, name, 1)` allocates a 1-element values array; if successful, index 0 is valid for storing `r#type as u64`.
    unsafe {
        flags |= DRM_MODE_PROP_OBJECT;

        if warn_on(flags & DRM_MODE_PROP_ATOMIC == 0) {
            return core::ptr::null_mut();
        }

        let property = drm_property_create(dev, flags, name, 1);
        if property.is_null() {
            return core::ptr::null_mut();
        }

        (*property).values.copy_from_slice(&[u64::from(r#type)]);

        property
    }
}

// upstream: drm_property.c drm_property_create_bool()
#[unsafe(no_mangle)]
/// # Safety
///
/// - `dev` must point to an initialized, live `DrmDevice`.
/// - `name` must point to a valid NUL-terminated C string.
/// - Caller must hold `dev->mode_config.mutex` (or call during early device registration).
pub unsafe extern "C" fn drm_property_create_bool(
    dev: *mut DrmDevice,
    flags: u32,
    name: *const c_char,
) -> *mut DrmProperty {
    // SAFETY: `dev` and `name` satisfy preconditions of `drm_property_create_range` per function contract for creating a boolean property with range [0, 1].
    unsafe { drm_property_create_range(dev, flags, name, 0, 1) }
}

// upstream: drm_property.c drm_property_add_enum()
#[unsafe(no_mangle)]
/// # Safety
///
/// - `property` must be non-null and point to an initialized, live `DrmProperty` of type ENUM or BITMASK.
/// - `name` must be non-null and point to a readable NUL-terminated C string.
/// - The property must still be under construction with no concurrent readers.
pub unsafe extern "C" fn drm_property_add_enum(
    property: *mut DrmProperty,
    value: u64,
    name: *const c_char,
) -> i32 {
    // SAFETY: The caller owns the descriptor during setup. The terminated
    // name is copied into fixed storage only after validating its length.
    unsafe {
        let bitmask = drm_property_type_is(property, DRM_MODE_PROP_BITMASK);
        if warn_on(c_strlen(name) >= DRM_PROP_NAME_LEN)
            || warn_on(!bitmask && !drm_property_type_is(property, DRM_MODE_PROP_ENUM))
            || warn_on(bitmask && value > 63)
        {
            return -EINVAL;
        }
        let property = &mut *property;
        let index = property.enum_names.len();
        if warn_on(index >= property.values.len() || property.values[..index].contains(&value)) {
            return -EINVAL;
        }
        if property.enum_names.try_reserve(1).is_err() {
            return -ENOMEM;
        }
        let mut label = [0; DRM_PROP_NAME_LEN];
        strscpy_pad(label.as_mut_ptr(), name, label.len());
        property.values[index] = value;
        property.enum_names.push(label);
        0
    }
}

/// # Safety
/// The caller exclusively owns a registered property created by
/// `drm_property_create`. All display users must have released it.
pub unsafe extern "C" fn drm_property_destroy(dev: *mut DrmDevice, property: *mut DrmProperty) {
    // SAFETY: Unlink both indexes before reclaiming the descriptor and its vectors.
    unsafe {
        drm_mode_object_unregister(dev, &raw mut (*property).base);
        list_del(&raw mut (*property).head);
        drop(Box::from_raw(property));
    }
}

/// Immutable metadata borrowed from an open display device.
pub struct PropertyInfo<'a> {
    pub flags: u32,
    pub name: [c_char; DRM_PROP_NAME_LEN],
    pub values: &'a [u64],
    pub enum_names: &'a [[c_char; DRM_PROP_NAME_LEN]],
}

impl OpenFile {
    /// Look up a registered property using this file's object visibility.
    pub fn property(&self, id: u32) -> Result<PropertyInfo<'_>, i32> {
        let file = self.as_ptr();
        // SAFETY: Published properties are immutable. The session pins the
        // device until after the view expires, including across user copies.
        let property =
            unsafe { drm_property_find((*(*file).minor).dev, file, id).as_ref() }.ok_or(-ENOENT)?;
        Ok(PropertyInfo {
            flags: property.flags,
            name: property.name,
            values: &property.values,
            enum_names: &property.enum_names,
        })
    }
}

// upstream: drm_property.c drm_property_free_blob()
/// # Safety
///
/// `kref` must point to the embedded `base.refcount` field of a heap-allocated `DrmPropertyBlob`
/// whose reference count has reached zero and is ready for deallocation.
unsafe extern "C" fn drm_property_free_blob(kref: *mut Kref) {
    // SAFETY: `blob_from_kref(kref)` recovers the containing `DrmPropertyBlob`; `head_global` is removed from `dev->mode_config.property_blob_list` under `blob_lock`; `blob->base` is unregistered from mode objects, and the blob allocation is freed via `kvfree`.
    unsafe {
        let blob = blob_from_kref(kref);

        mutex_lock(core::ptr::addr_of_mut!(
            (*(*blob).dev).mode_config.blob_lock
        ));
        list_del(core::ptr::addr_of_mut!((*blob).head_global));
        mutex_unlock(core::ptr::addr_of_mut!(
            (*(*blob).dev).mode_config.blob_lock
        ));

        drm_mode_object_unregister((*blob).dev, core::ptr::addr_of_mut!((*blob).base));
        kvfree(blob.cast::<c_void>());
    }
}

// upstream: drm_property.c drm_property_create_blob()
#[unsafe(no_mangle)]
/// # Safety
///
/// - `dev` must be non-null and point to an initialized, live `DrmDevice`.
/// - If `data` is non-null and `length > 0`, `data` must point to at least `length` readable bytes that remain valid and unmodified during the call.
/// - If successful, returns a newly allocated `DrmPropertyBlob` with an initial reference count of 1.
pub unsafe extern "C" fn drm_property_create_blob(
    dev: *mut DrmDevice,
    length: usize,
    data: *const c_void,
) -> *mut DrmPropertyBlob {
    // SAFETY: The supplied source, when present, is readable for length
    // bytes and cannot overlap the newly allocated destination.
    unsafe {
        build_blob(dev, length, |bytes| {
            if !data.is_null() {
                core::ptr::copy_nonoverlapping(data.cast::<u8>(), bytes.as_mut_ptr(), length);
            }
            Ok(())
        })
        .unwrap_or_else(err_ptr_c)
    }
}

/// Populate private storage before the registry can expose an ID.
///
/// # Safety
/// The device must remain live through initialization and registration.
pub(crate) unsafe fn build_blob(
    dev: *mut DrmDevice,
    length: usize,
    fill: impl FnOnce(&mut [u8]) -> Result<(), i32>,
) -> Result<*mut DrmPropertyBlob, i32> {
    // SAFETY: A checked single allocation contains the header and aligned
    // payload. Only this constructor can reach it until registration.
    unsafe {
        if length == 0 || length > (i32::MAX as usize) - size_of::<DrmPropertyBlob>() {
            return Err(-EINVAL);
        }

        let blob =
            kzalloc(size_of::<DrmPropertyBlob>() + length, GFP_KERNEL).cast::<DrmPropertyBlob>();
        if blob.is_null() {
            return Err(-ENOMEM);
        }

        (*blob).data = blob
            .cast::<u8>()
            .add(size_of::<DrmPropertyBlob>())
            .cast::<c_void>();
        (*blob).length = length;
        (*blob).dev = dev;

        let bytes = core::slice::from_raw_parts_mut((*blob).data.cast::<u8>(), length);
        if let Err(error) = fill(bytes) {
            kvfree(blob.cast());
            return Err(error);
        }

        let ret = __drm_mode_object_add(
            dev,
            core::ptr::addr_of_mut!((*blob).base),
            DRM_MODE_OBJECT_BLOB,
            true,
            Some(drm_property_free_blob),
        );
        if ret != 0 {
            kvfree(blob.cast::<c_void>());
            return Err(-EINVAL);
        }

        mutex_lock(core::ptr::addr_of_mut!((*dev).mode_config.blob_lock));
        list_add_tail(
            core::ptr::addr_of_mut!((*blob).head_global),
            core::ptr::addr_of_mut!((*dev).mode_config.property_blob_list),
        );
        mutex_unlock(core::ptr::addr_of_mut!((*dev).mode_config.blob_lock));

        Ok(blob)
    }
}

/// `err_ptr()` in pointer form, as used by the blob constructors.
fn err_ptr_c<T>(error: i32) -> *mut T {
    drm_kapi::config::err_ptr::<T>(error)
}

/// `ptr_err()`/`is_err()` in pointer form.
fn is_err_c<T>(ptr: *mut T) -> bool {
    drm_kapi::config::is_err(ptr)
}

fn ptr_err_c<T>(ptr: *mut T) -> i32 {
    drm_kapi::config::ptr_err(ptr)
}

// upstream: drm_property.c drm_property_blob_put()
#[unsafe(no_mangle)]
/// # Safety
///
/// - `blob` may be null (no-op).
/// - If non-null, `blob` must point to a live `DrmPropertyBlob` holding a valid reference count.
///   Decrements the reference count and invokes `drm_property_free_blob` if it drops to zero.
pub unsafe extern "C" fn drm_property_blob_put(blob: *mut DrmPropertyBlob) {
    // SAFETY: if `blob` is non-null, `addr_of_mut!((*blob).base)` gets a valid pointer to its embedded `DrmModeObject` whose refcount is decremented by `drm_mode_object_put`.
    unsafe {
        if blob.is_null() {
            return;
        }
        drm_mode_object_put(core::ptr::addr_of_mut!((*blob).base));
    }
}

// upstream: drm_property.c drm_property_blob_get()
#[unsafe(no_mangle)]
/// # Safety
///
/// - `blob` must be non-null, properly aligned, and point to a live `DrmPropertyBlob` with a non-zero reference count.
/// - Increments the reference count and returns `blob`. Caller is responsible for eventually dropping it with `drm_property_blob_put`.
pub unsafe extern "C" fn drm_property_blob_get(blob: *mut DrmPropertyBlob) -> *mut DrmPropertyBlob {
    // SAFETY: `blob` is non-null and valid per contract; `addr_of_mut!((*blob).base)` accesses its embedded `DrmModeObject` to increment the reference count via `drm_mode_object_get`.
    unsafe {
        drm_mode_object_get(core::ptr::addr_of_mut!((*blob).base));
        blob
    }
}

// upstream: drm_property.c drm_property_lookup_blob()
#[unsafe(no_mangle)]
/// # Safety
///
/// - `dev` must be non-null and point to an initialized, live `DrmDevice`.
/// - If a blob with `id` is found, its reference count is incremented and returned. The caller acquires ownership of this reference and must release it with `drm_property_blob_put`. Returns null if not found.
pub unsafe extern "C" fn drm_property_lookup_blob(
    dev: *mut DrmDevice,
    id: u32,
) -> *mut DrmPropertyBlob {
    // SAFETY: `dev` is a live `DrmDevice`; `__drm_mode_object_find` looks up the `DRM_MODE_OBJECT_BLOB` and acquires a reference; `obj_to_blob` safely converts the found `DrmModeObject` pointer to enclosing `DrmPropertyBlob`.
    unsafe {
        let obj = __drm_mode_object_find(dev, core::ptr::null_mut(), id, DRM_MODE_OBJECT_BLOB);
        let mut blob: *mut DrmPropertyBlob = core::ptr::null_mut();
        if !obj.is_null() {
            blob = obj_to_blob(obj);
        }
        blob
    }
}

// upstream: drm_property.c drm_property_replace_global_blob()
#[unsafe(no_mangle)]
/// # Safety
///
/// - `dev` must point to an initialized, live `DrmDevice`.
/// - `replace` must be non-null, properly aligned, and point to a pointer slot holding either null or a live `DrmPropertyBlob` reference. Caller must ensure exclusive access to `*replace`.
/// - If `length != 0` and `data` is non-null, `data` must point to at least `length` readable bytes that remain valid and unmodified during the call.
/// - If `obj_holds_id` is non-null, it must point to a live `DrmModeObject`, and `prop_holds_id` must point to a live `DrmProperty`.
pub unsafe extern "C" fn drm_property_replace_global_blob(
    dev: *mut DrmDevice,
    replace: *mut *mut DrmPropertyBlob,
    length: usize,
    data: *const c_void,
    obj_holds_id: *mut DrmModeObject,
    prop_holds_id: *mut DrmProperty,
) -> i32 {
    // SAFETY: `replace` is verified non-null; `*replace` (old blob) is read under caller exclusivity; newly created blob (if requested) is registered and its ID stored via `drm_object_property_set_value`; on success `old_blob` reference is dropped and `*replace` updated to `new_blob`.
    unsafe {
        let mut new_blob: *mut DrmPropertyBlob = core::ptr::null_mut();

        warn_on(replace.is_null());

        let old_blob = *replace;

        if length != 0 && !data.is_null() {
            new_blob = drm_property_create_blob(dev, length, data);
            if is_err_c(new_blob) {
                return ptr_err_c(new_blob);
            }
        }

        if !obj_holds_id.is_null() {
            let ret = drm_object_property_set_value(
                obj_holds_id,
                prop_holds_id,
                if new_blob.is_null() {
                    0
                } else {
                    (*new_blob).base.id as u64
                },
            );
            if ret != 0 {
                drm_property_blob_put(new_blob);
                return ret;
            }
        }

        drm_property_blob_put(old_blob);
        *replace = new_blob;

        0
    }
}

// upstream: drm_property.c drm_property_replace_blob()
#[unsafe(no_mangle)]
/// # Safety
///
/// - `blob` must be non-null, properly aligned, and point to a pointer slot holding either null or a live `DrmPropertyBlob` reference. Caller must ensure exclusive access to `*blob`.
/// - `new_blob` may be null or point to a live `DrmPropertyBlob`.
/// - Drops the reference held by `*blob` and, if `new_blob` is non-null, takes a new reference on `new_blob` and stores it into `*blob`.
pub unsafe extern "C" fn drm_property_replace_blob(
    blob: *mut *mut DrmPropertyBlob,
    new_blob: *mut DrmPropertyBlob,
) -> bool {
    // SAFETY: `blob` points to an exclusively accessible slot holding `old_blob`; if `old_blob != new_blob`, `old_blob` is dropped via `drm_property_blob_put`, `new_blob` has its reference count incremented via `drm_property_blob_get`, and `*blob` is updated.
    unsafe {
        let old_blob = *blob;

        if old_blob == new_blob {
            return false;
        }

        drm_property_blob_put(old_blob);
        if !new_blob.is_null() {
            drm_property_blob_get(new_blob);
        }

        *blob = new_blob;
        true
    }
}

// upstream: drm_property.c drm_property_replace_blob_from_id()
#[unsafe(no_mangle)]
/// # Safety
///
/// - `dev` must be non-null and point to an initialized, live `DrmDevice`.
/// - `blob` must be non-null, properly aligned, and point to a pointer slot holding either null or a live `DrmPropertyBlob` reference.
/// - `replaced` must be non-null, properly aligned, and point to a writable `bool`.
/// - Caller must ensure exclusive access to `*blob` and `*replaced` without concurrent access.
pub unsafe extern "C" fn drm_property_replace_blob_from_id(
    dev: *mut DrmDevice,
    blob: *mut *mut DrmPropertyBlob,
    blob_id: u64,
    max_size: isize,
    expected_size: isize,
    expected_elem_size: isize,
    replaced: *mut bool,
) -> i32 {
    // SAFETY: `dev` is a live `DrmDevice`; if `blob_id != 0`, `drm_property_lookup_blob` acquires a temporary blob reference that is verified against length constraints and released with `drm_property_blob_put`; `drm_property_replace_blob` safely replaces the reference in `*blob` and `*replaced` is updated under caller exclusivity.
    unsafe {
        let mut new_blob: *mut DrmPropertyBlob = core::ptr::null_mut();

        if blob_id != 0 {
            new_blob = drm_property_lookup_blob(dev, blob_id as u32);
            if new_blob.is_null() {
                drm_dbg_atomic!(dev, "cannot find blob ID %llu\n", blob_id);
                return -EINVAL;
            }

            if max_size > 0 && (*new_blob).length as isize > max_size {
                drm_dbg_atomic!(
                    dev,
                    "[BLOB:%d] length %zu greater than max %zu\n",
                    (*new_blob).base.id,
                    (*new_blob).length,
                    max_size
                );
                drm_property_blob_put(new_blob);
                return -EINVAL;
            }

            if expected_size > 0 && (*new_blob).length as isize != expected_size {
                drm_dbg_atomic!(
                    dev,
                    "[BLOB:%d] length %zu different from expected %zu\n",
                    (*new_blob).base.id,
                    (*new_blob).length,
                    expected_size
                );
                drm_property_blob_put(new_blob);
                return -EINVAL;
            }

            if expected_elem_size > 0 && (*new_blob).length as isize % expected_elem_size != 0 {
                drm_dbg_atomic!(
                    dev,
                    "[BLOB:%d] length %zu not divisible by element size %zu\n",
                    (*new_blob).base.id,
                    (*new_blob).length,
                    expected_elem_size
                );
                drm_property_blob_put(new_blob);
                return -EINVAL;
            }
        }

        *replaced |= drm_property_replace_blob(blob, new_blob);
        drm_property_blob_put(new_blob);

        0
    }
}

/// One registry reference, held either by a file or by a temporary lookup.
pub(crate) struct BlobRef(*mut DrmPropertyBlob);

impl Drop for BlobRef {
    fn drop(&mut self) {
        // SAFETY: Each constructor transfers one live reference into this guard.
        unsafe { drm_property_blob_put(self.0) }
    }
}

impl OpenFile {
    fn lookup_blob(&self, id: u32) -> Result<BlobRef, i32> {
        // SAFETY: The session pins the device. Lookup returns a retained blob.
        let blob = unsafe { drm_property_lookup_blob((*(*self.as_ptr()).minor).dev, id) };
        if blob.is_null() {
            Err(-ENOENT)
        } else {
            Ok(BlobRef(blob))
        }
    }

    /// Keep the payload pinned while the caller consumes its immutable bytes.
    pub fn read_blob<T>(&self, id: u32, read: impl FnOnce(&[u8]) -> T) -> Result<T, i32> {
        let blob = self.lookup_blob(id)?;
        // SAFETY: The lookup guard pins the initialized trailing allocation
        // until the callback returns. Its borrowed slice cannot escape.
        let bytes =
            unsafe { core::slice::from_raw_parts((*blob.0).data.cast::<u8>(), (*blob.0).length) };
        Ok(read(bytes))
    }

    /// Publish a fully populated property and retain its creator reference.
    pub fn create_blob(
        &self,
        length: usize,
        fill: impl FnOnce(&mut [u8]) -> Result<(), i32>,
    ) -> Result<u32, i32> {
        let file = self.as_ptr();
        // SAFETY: The session pins the device across input and registration.
        // The file list is accessed only under blob_lock. Drop the guard
        // outside this lock because final release reacquires it.
        unsafe {
            let dev = (*(*file).minor).dev;
            let blob = BlobRef(build_blob(dev, length, fill)?);
            let id = (*blob.0).base.id;
            let lock = &raw mut (*dev).mode_config.blob_lock;
            mutex_lock(lock);
            let owned = &mut (*file).blobs;
            let reserved = owned.try_reserve(1);
            if reserved.is_ok() {
                owned.push(blob);
            }
            mutex_unlock(lock);
            reserved.map_err(|_| -ENOMEM)?;
            Ok(id)
        }
    }

    /// Remove only the creating file's reference. Active display state can
    /// retain the same blob independently.
    pub fn destroy_blob(&self, id: u32) -> Result<(), i32> {
        let lookup = self.lookup_blob(id)?;
        let file = self.as_ptr();
        // SAFETY: The file stays live. Its ownership table is serialized
        // under blob_lock and both references are dropped after unlocking.
        let removed = unsafe {
            let lock = &raw mut (*(*(*file).minor).dev).mode_config.blob_lock;
            mutex_lock(lock);
            let owned = &mut (*file).blobs;
            let removed = owned
                .iter()
                .position(|item| item.0 == lookup.0)
                .map(|index| owned.swap_remove(index));
            mutex_unlock(lock);
            removed
        };
        removed.map(drop).ok_or(-EPERM)
    }
}

// upstream: drm_property.c drm_property_change_valid_get()
#[unsafe(no_mangle)]
/// # Safety
///
/// - `property` must be non-null and point to an initialized, live `DrmProperty`.
/// - `ref` must be non-null, properly aligned, and point to a writable pointer slot. Caller must ensure exclusive access to `*ref`.
/// - If returning `true` and `*ref` is non-null, caller receives an acquired reference to the mode object that must be released via `drm_property_change_valid_put`.
pub unsafe extern "C" fn drm_property_change_valid_get(
    property: *mut DrmProperty,
    value: u64,
    r#ref: *mut *mut DrmModeObject,
) -> bool {
    // SAFETY: `property` and `ref` are valid per contract; `*ref` is initialized to null; property type and values array are read without concurrent mutation; for blob and object types, mode object lookup acquires a reference stored in `*ref`.
    unsafe {
        if (*property).flags & DRM_MODE_PROP_IMMUTABLE != 0 {
            return false;
        }

        *r#ref = core::ptr::null_mut();

        let values = (*property).values.as_slice();
        if drm_property_type_is(property, DRM_MODE_PROP_RANGE) {
            return matches!(values, &[min, max] if (min..=max).contains(&value));
        } else if drm_property_type_is(property, DRM_MODE_PROP_SIGNED_RANGE) {
            return matches!(values, &[min, max] if (min as i64..=max as i64).contains(&(value as i64)));
        } else if drm_property_type_is(property, DRM_MODE_PROP_BITMASK) {
            let valid_mask = values.iter().fold(0u64, |mask, bit| mask | (1u64 << bit));
            return value & !valid_mask == 0;
        } else if drm_property_type_is(property, DRM_MODE_PROP_BLOB) {
            if value == 0 {
                return true;
            }
            let blob = drm_property_lookup_blob((*property).dev, value as u32);
            if !blob.is_null() {
                *r#ref = core::ptr::addr_of_mut!((*blob).base);
                return true;
            } else {
                return false;
            }
        } else if drm_property_type_is(property, DRM_MODE_PROP_OBJECT) {
            // a zero value for an object property translates to null:
            if value == 0 {
                return true;
            }

            let Some(&object_type) = values.first() else {
                return false;
            };
            *r#ref = __drm_mode_object_find(
                (*property).dev,
                core::ptr::null_mut(),
                value as u32,
                object_type as u32,
            );
            return !(*r#ref).is_null();
        }

        values.contains(&value)
    }
}

// upstream: drm_property.c drm_property_change_valid_put()
#[unsafe(no_mangle)]
/// # Safety
///
/// - `property` must be non-null and point to an initialized, live `DrmProperty`.
/// - `ref` may be null (no-op). If non-null, it must be a live mode object reference previously returned by `drm_property_change_valid_get` for this property.
pub unsafe extern "C" fn drm_property_change_valid_put(
    property: *mut DrmProperty,
    r#ref: *mut DrmModeObject,
) {
    // SAFETY: `ref` is checked non-null; `property` flags determine whether `ref` is an object (dropped via `drm_mode_object_put`) or a blob (converted via `obj_to_blob` and dropped via `drm_property_blob_put`).
    unsafe {
        if r#ref.is_null() {
            return;
        }

        if drm_property_type_is(property, DRM_MODE_PROP_OBJECT) {
            drm_mode_object_put(r#ref);
        } else if drm_property_type_is(property, DRM_MODE_PROP_BLOB) {
            drm_property_blob_put(obj_to_blob(r#ref));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        drm_mode_object_upstream::{DRIVER_MODESET, drm_mode_object_find},
        test_support::TestDrm,
        uapi_drm_consts::DRM_MODE_OBJECT_PROPERTY,
    };

    #[test]
    fn enum_property_rejects_duplicate_values() {
        let mut t = TestDrm::new(DRIVER_MODESET);
        t.init_registry();
        let dev = t.ptr();
        // SAFETY: `t` provides a valid stack-allocated `TestDrm` fixture whose pointer `dev` remains live for the test; calls exercise enum property creation, addition, lookup, and destruction.
        unsafe {
            let prop = drm_property_create(dev, DRM_MODE_PROP_ENUM, b"mode\0".as_ptr().cast(), 3);
            assert!(!prop.is_null());
            assert_eq!(
                drm_property_add_enum(prop, 7, b"seven\0".as_ptr().cast()),
                0
            );
            assert_eq!(drm_property_add_enum(prop, 9, b"nine\0".as_ptr().cast()), 0);
            // A duplicate value is rejected (the C WARN_ON path).
            assert_eq!(
                drm_property_add_enum(prop, 7, b"again\0".as_ptr().cast()),
                -EINVAL
            );
            // The property is registered as an object and listed on the device.
            let found = drm_mode_object_find(
                dev,
                core::ptr::null_mut(),
                (*prop).base.id,
                DRM_MODE_OBJECT_PROPERTY,
            );
            assert_eq!(obj_to_property(found), prop);
            drm_property_destroy(dev, prop);
        }
    }

    #[test]
    fn range_property_accepts_only_in_range_values() {
        let mut t = TestDrm::new(DRIVER_MODESET);
        t.init_registry();
        let dev = t.ptr();
        // SAFETY: `t` provides a valid stack-allocated `TestDrm` fixture whose pointer `dev` remains live; calls test range property creation, validation, reference drop, and destruction.
        unsafe {
            let prop = drm_property_create_range(dev, 0, b"range\0".as_ptr().cast(), 0, 100);
            assert!(!prop.is_null());
            let mut r: *mut DrmModeObject = core::ptr::null_mut();
            assert!(drm_property_change_valid_get(prop, 50, &mut r));
            drm_property_change_valid_put(prop, r);
            assert!(!drm_property_change_valid_get(prop, 101, &mut r));
            assert!(r.is_null());
            drm_property_destroy(dev, prop);
        }
    }

    #[test]
    fn bitmask_property_counts_its_bits() {
        let mut t = TestDrm::new(DRIVER_MODESET);
        t.init_registry();
        let dev = t.ptr();
        let list = [
            DrmPropEnumList {
                r#type: 0,
                name: b"a\0".as_ptr().cast::<c_char>() as *mut c_char,
            },
            DrmPropEnumList {
                r#type: 2,
                name: b"c\0".as_ptr().cast::<c_char>() as *mut c_char,
            },
        ];
        // SAFETY: `t` provides a valid stack-allocated `TestDrm` fixture; `list` elements contain valid static C string literals; tests bitmask property creation and cleanup.
        unsafe {
            let prop = drm_property_create_bitmask(
                dev,
                0,
                b"bits\0".as_ptr().cast(),
                list.as_ptr(),
                2,
                0b101,
            );
            assert!(!prop.is_null());
            assert_eq!((*prop).values.len(), 2);
            assert_ne!((*prop).flags & DRM_MODE_PROP_BITMASK, 0);
            drm_property_destroy(dev, prop);
        }
    }

    #[test]
    fn flags_must_have_exactly_one_type() {
        assert!(drm_property_flags_valid(DRM_MODE_PROP_RANGE));
        assert!(!drm_property_flags_valid(0));
        assert!(!drm_property_flags_valid(
            DRM_MODE_PROP_RANGE | DRM_MODE_PROP_ENUM
        ));
        assert!(!drm_property_flags_valid(DRM_MODE_PROP_RANGE | (1 << 3)));
    }

    #[test]
    fn blob_lives_until_its_last_reference_is_dropped() {
        let mut t = TestDrm::new(DRIVER_MODESET);
        t.init_registry();
        let dev = t.ptr();
        let payload = [1u8, 2, 3, 4];
        // SAFETY: `t` provides a valid stack-allocated `TestDrm` fixture; `payload` is a valid stack byte array; tests blob creation, inspection, refcounting, and destruction.
        unsafe {
            let blob = build_blob(dev, payload.len(), |bytes| {
                // A reader can enumerate the registry while input is being
                // copied. No ID may designate a partially initialized payload.
                assert!((*dev).mode_config.objects.published().next().is_none());
                bytes.copy_from_slice(&payload);
                Ok(())
            })
            .unwrap();
            assert_eq!((*blob).length, 4);
            assert_eq!(
                core::slice::from_raw_parts((*blob).data.cast::<u8>(), 4),
                &payload
            );
            let id = (*blob).base.id;

            // Lookup takes a reference; the creator's reference is the first.
            let again = drm_property_lookup_blob(dev, id);
            assert_eq!(again, blob);
            drm_property_blob_put(again);
            assert_eq!(drm_property_lookup_blob(dev, id), blob);
            drm_property_blob_put(blob);

            drm_property_blob_put(blob);
            // Last reference dropped: the id is gone.
            assert!(drm_property_lookup_blob(dev, id).is_null());
        }
    }

    #[test]
    fn blob_creation_rejects_empty_payload() {
        let mut t = TestDrm::new(DRIVER_MODESET);
        t.init_registry();
        let dev = t.ptr();
        // SAFETY: `t` provides a valid stack-allocated `TestDrm` fixture; tests rejection and error code on a 0-length payload with null data pointer.
        unsafe {
            let blob = drm_property_create_blob(dev, 0, core::ptr::null());
            assert!(is_err_c(blob));
            assert_eq!(ptr_err_c(blob), -EINVAL);
        }
    }
}
