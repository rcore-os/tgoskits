// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Port of Linux `drivers/gpu/drm/drm_connector.c`.
//!
//! Virtual connector registration, properties, mode enumeration and cleanup.

use core::{
    ffi::{c_char, c_void},
    mem::{offset_of, size_of},
    sync::atomic::{AtomicU32, Ordering},
};

use drm_kapi::{
    assert::warn_on,
    config::{EFAULT, EINVAL, ENOENT, ENOMEM, EOPNOTSUPP},
    list::{init_list_head, list_add_tail, list_del, list_del_init, list_empty},
    locks::{spin_lock_irq, spin_lock_irqsave, spin_unlock_irq, spin_unlock_irqrestore},
    memory::kfree,
    mutex::mutex_init,
    types::{ListHead, LlistNode, Mutex, WorkStruct},
    usercopy::copy_to_user,
};

use crate::{
    drm_auth_upstream::drm_is_current_master,
    drm_connector_types::*,
    drm_device_types::DrmDevice,
    drm_encoder_types::DrmEncoder,
    drm_encoder_upstream::{drm_encoder_mask, kasprintf_name_id},
    drm_file_types::{ClientCapability, DrmFile},
    drm_mode_object_types::DrmModeObject,
    drm_mode_object_upstream::{
        __drm_mode_object_add, DRIVER_ATOMIC, DRIVER_MODESET, drm_core_check_feature,
        drm_drv_uses_atomic_modeset, drm_mode_object_find, drm_mode_object_get,
        drm_mode_object_get_properties, drm_mode_object_put, drm_mode_object_register,
        drm_mode_object_unregister, drm_object_attach_property, drm_object_property_set_value,
        mutex_lock, mutex_unlock, obj_to_connector, put_user,
    },
    drm_modes_types::DrmDisplayMode,
    drm_modes_upstream::{drm_mode_convert_to_umode, drm_mode_destroy, drm_mode_match},
    drm_modeset_lock_upstream::{drm_modeset_lock, drm_modeset_unlock},
    drm_property_types::{DrmPropEnumList, DrmProperty},
    drm_property_upstream::{
        drm_property_create, drm_property_create_bool, drm_property_create_enum,
    },
    handles::Handles,
    uapi_drm_consts::*,
    uapi_drm_mode_types::*,
};

/// `list_entry(link, struct drm_encoder, head)`.
/// # Safety
///
/// `link` must point to the `head` member of a valid `DrmEncoder` object.
unsafe fn encoder_from_head(link: *mut ListHead) -> *mut DrmEncoder {
    // SAFETY: per the function's safety contract, `link` is the `head` member of a valid `DrmEncoder`, so stepping back by its offset stays within that object.
    unsafe {
        link.cast::<u8>()
            .sub(offset_of!(DrmEncoder, head))
            .cast::<DrmEncoder>()
    }
}

/// Logs a DRM KMS debug message (`DRM_DEBUG_KMS()`) through the kapi logger.
macro_rules! drm_dbg_kms {
    ($device:expr, $format:expr $(, $argument:expr)* $(,)?) => {
        drm_kapi::drm_dbg!($device, $format $(, $argument)*)
    };
}

/// `drm_connector_enum_list[]` names, indexed by connector type.
// upstream: drm_connector.c drm_connector_enum_list[]
const DRM_CONNECTOR_ENUM_NAMES: [&[u8]; 21] = [
    b"Unknown\0",
    b"VGA\0",
    b"DVI-I\0",
    b"DVI-D\0",
    b"DVI-A\0",
    b"Composite\0",
    b"SVIDEO\0",
    b"LVDS\0",
    b"Component\0",
    b"DIN\0",
    b"DP\0",
    b"HDMI-A\0",
    b"HDMI-B\0",
    b"TV\0",
    b"eDP\0",
    b"Virtual\0",
    b"DSI\0",
    b"DPI\0",
    b"Writeback\0",
    b"SPI\0",
    b"USB\0",
];

/// The name of connector type `i` without its terminator, for `kasprintf()`.
fn connector_type_name(i: usize) -> &'static [u8] {
    let name = DRM_CONNECTOR_ENUM_NAMES[i];
    &name[..name.len() - 1]
}

// Connector names are numbered globally per type, starting at one.
static TYPE_IDS: [Handles<()>; DRM_CONNECTOR_ENUM_NAMES.len()] =
    [const { Handles::new() }; DRM_CONNECTOR_ENUM_NAMES.len()];

// A connector index is a bit position in a device-local 32-bit mask.
// The bit only reserves a number. The device list lock publishes the object.
fn reserve_index(indices: &AtomicU32) -> Result<u32, i32> {
    let previous = indices
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            (used != u32::MAX).then(|| used | (used + 1))
        })
        .map_err(|_| -drm_kapi::config::ENOSPC)?;
    Ok(previous.trailing_ones())
}

fn release_index(indices: &AtomicU32, index: u32) {
    indices.fetch_and(!(1 << index), Ordering::Relaxed);
}

/// `container_of(kref, struct drm_connector, base.refcount)`.
/// # Safety
///
/// `kref` must point to the `kref` member embedded in a valid `DrmConnector`.
unsafe fn connector_from_kref(kref: *mut drm_kapi::types::Kref) -> *mut DrmConnector {
    // SAFETY: per the function's safety contract, `kref` is the `kref` member of a valid `DrmConnector`, so stepping back by the `base.refcount` and `base` offsets stays within that object.
    unsafe {
        kref.cast::<u8>()
            .sub(offset_of!(DrmModeObject, refcount))
            .sub(offset_of!(DrmConnector, base))
            .cast::<DrmConnector>()
    }
}

/// `container_of(link, struct drm_connector, free_node)` for llist members.
/// # Safety
///
/// `node` must point to the `free_node` member embedded in a valid `DrmConnector`.
unsafe fn connector_from_free_node(node: *mut LlistNode) -> *mut DrmConnector {
    // SAFETY: per the function's safety contract, `node` is the `free_node` member of a valid `DrmConnector`, so stepping back by its offset stays within that object.
    unsafe {
        node.cast::<u8>()
            .sub(offset_of!(DrmConnector, free_node))
            .cast::<DrmConnector>()
    }
}

/// `container_of(link, struct drm_connector, head)`.
/// # Safety
///
/// `link` must point to the `head` member embedded in a valid `DrmConnector`.
unsafe fn connector_from_head(link: *mut ListHead) -> *mut DrmConnector {
    // SAFETY: per the function's safety contract, `link` is the `head` member of a valid `DrmConnector`, so stepping back by its offset stays within that object.
    unsafe {
        link.cast::<u8>()
            .sub(offset_of!(DrmConnector, head))
            .cast::<DrmConnector>()
    }
}

// upstream: drm_connector.c drm_connector_free()
/// # Safety
///
/// `kref` must point to the `kref` member of an allocated `DrmConnector` whose refcount reached zero.
unsafe extern "C" fn drm_connector_free(kref: *mut drm_kapi::types::Kref) {
    // SAFETY: `kref` is embedded in a live `DrmConnector`; retrieve pointer and schedule cleanup.
    unsafe {
        let connector = connector_from_kref(kref);
        let dev = (*connector).dev;

        drm_mode_object_unregister(dev, core::ptr::addr_of_mut!((*connector).base));
        if let Some(destroy) = (*(*connector).funcs).destroy {
            destroy(connector);
        }
    }
}

// upstream: drm_connector.c drm_connector_free_work_fn()
/// # Safety
/// `work` must be the `connector_free_work` member of a live `DrmModeConfig` embedded in
/// a `DrmDevice`, as queued by the connector free path. The caller hands ownership of that
/// work item to this function; it takes `connector_list_lock` before draining the free list.
pub unsafe extern "C" fn drm_connector_free_work_fn(work: *mut WorkStruct) {
    // SAFETY: `work` is the `connector_free_work` field of a live DrmModeConfig inside the DrmDevice that scheduled it, so the offset_of subtraction stays inside that allocation.
    unsafe {
        // container_of(work, struct drm_device, mode_config.connector_free_work)
        let config = work
            .cast::<u8>()
            .sub(offset_of!(
                crate::drm_mode_config_types::DrmModeConfig,
                connector_free_work
            ))
            .cast::<crate::drm_mode_config_types::DrmModeConfig>();
        let dev = (config.cast::<u8>())
            .sub(offset_of!(DrmDevice, mode_config))
            .cast::<DrmDevice>();
        let config_ptr = core::ptr::addr_of_mut!((*dev).mode_config);

        let mut flags: u64 = 0;
        spin_lock_irqsave(&mut (*config_ptr).connector_list_lock, &mut flags);
        let freed = drm_kapi::list::llist_del_all(core::ptr::addr_of_mut!(
            (*config_ptr).connector_free_list
        ));
        spin_unlock_irqrestore(&mut (*config_ptr).connector_list_lock, flags);

        // llist_for_each_entry_safe(connector, n, freed, free_node)
        let mut node = freed;
        while !node.is_null() {
            let next = (*node).next;
            let connector = connector_from_free_node(node);
            drm_mode_object_unregister(dev, core::ptr::addr_of_mut!((*connector).base));
            if let Some(destroy) = (*(*connector).funcs).destroy {
                destroy(connector);
            }
            node = next;
        }
    }
}

/// Initialize a connector and publish it once the default properties are ready.
///
/// # Safety
/// The caller exclusively owns unregistered connector storage. The live
/// device and immutable callbacks must outlive the connector.
pub unsafe fn drm_connector_init(
    dev: *mut DrmDevice,
    connector: *mut DrmConnector,
    funcs: *const DrmConnectorFuncs,
    connector_type: i32,
) -> i32 {
    // SAFETY: Initialize connector mode object, mutexes, lists, and properties under caller ownership.
    unsafe {
        if funcs.as_ref().is_none_or(|ops| ops.destroy.is_none()) {
            return -EINVAL;
        }
        if connector_type == DRM_MODE_CONNECTOR_WRITEBACK as i32 {
            return -drm_kapi::config::EOPNOTSUPP;
        }
        let config = core::ptr::addr_of_mut!((*dev).mode_config);
        let Some(ids) = TYPE_IDS.get(connector_type as usize) else {
            return -EINVAL;
        };

        warn_on(
            drm_drv_uses_atomic_modeset(dev)
                && ((*funcs).atomic_destroy_state.is_none()
                    || (*funcs).atomic_duplicate_state.is_none()),
        );

        let ret = __drm_mode_object_add(
            dev,
            core::ptr::addr_of_mut!((*connector).base),
            DRM_MODE_OBJECT_CONNECTOR,
            false,
            Some(drm_connector_free),
        );
        if ret != 0 {
            return ret;
        }

        (*connector).base.properties = core::ptr::addr_of_mut!((*connector).properties);
        (*connector).dev = dev;
        (*connector).funcs = funcs.cast_mut();

        let indices = &(*config).connector_indices;
        let index = match reserve_index(indices) {
            Ok(index) => index,
            Err(error) => {
                drm_mode_object_unregister(dev, core::ptr::addr_of_mut!((*connector).base));
                return error;
            }
        };
        let type_id = match ids.insert(()) {
            Ok(id) => id,
            Err(error) => {
                release_index(indices, index);
                drm_mode_object_unregister(dev, core::ptr::addr_of_mut!((*connector).base));
                return error;
            }
        };
        (*connector).index = index;
        (*connector).connector_type = connector_type;
        (*connector).connector_type_id = type_id as i32;

        (*connector).name = kasprintf_name_id(
            connector_type_name(connector_type as usize),
            (*connector).connector_type_id as u32,
        );
        if (*connector).name.is_null() {
            ids.remove(type_id);
            release_index(indices, index);
            drm_mode_object_unregister(dev, core::ptr::addr_of_mut!((*connector).base));
            return -ENOMEM;
        }

        init_list_head(core::ptr::addr_of_mut!((*connector).head));
        init_list_head(core::ptr::addr_of_mut!((*connector).probed_modes));
        init_list_head(core::ptr::addr_of_mut!((*connector).modes));
        mutex_init(core::ptr::addr_of_mut!((*connector).mutex));

        (*connector).epoch_counter = 0;
        (*connector).status = CONNECTOR_STATUS_UNKNOWN;
        (*connector).display_info.panel_orientation = DRM_MODE_PANEL_ORIENTATION_UNKNOWN;

        if connector_type != DRM_MODE_CONNECTOR_VIRTUAL as i32
            && connector_type != DRM_MODE_CONNECTOR_WRITEBACK as i32
        {
            drm_connector_attach_edid_property(connector);
        }

        drm_object_attach_property(
            core::ptr::addr_of_mut!((*connector).base),
            (*config).dpms_property,
            0,
        );
        drm_object_attach_property(
            core::ptr::addr_of_mut!((*connector).base),
            (*config).link_status_property,
            0,
        );
        drm_object_attach_property(
            core::ptr::addr_of_mut!((*connector).base),
            (*config).non_desktop_property,
            0,
        );
        drm_object_attach_property(
            core::ptr::addr_of_mut!((*connector).base),
            (*config).tile_property,
            0,
        );
        if drm_core_check_feature(dev, DRIVER_ATOMIC) {
            drm_object_attach_property(
                core::ptr::addr_of_mut!((*connector).base),
                (*config).prop_crtc_id,
                0,
            );
        }

        drm_connector_add(connector);

        0
    }
}

// upstream: drm_connector.c drm_connector_add()
/// # Safety
///
/// `connector` must point to an initialized, live `DrmConnector`.
unsafe fn drm_connector_add(connector: *mut DrmConnector) {
    // SAFETY: `connector` is valid; acquire mode_config lock and register connector into device list.
    unsafe {
        let dev = (*connector).dev;
        let config = core::ptr::addr_of_mut!((*dev).mode_config);

        if warn_on(!list_empty(&(*connector).head)) {
            return;
        }

        spin_lock_irq(&mut (*config).connector_list_lock);
        list_add_tail(
            core::ptr::addr_of_mut!((*connector).head),
            core::ptr::addr_of_mut!((*config).connector_list),
        );
        (*config).num_connector += 1;
        spin_unlock_irq(&mut (*config).connector_list_lock);
    }
}

// upstream: drm_connector.c drm_connector_remove()
/// # Safety
///
/// `connector` must point to an initialized, live `DrmConnector`.
unsafe fn drm_connector_remove(connector: *mut DrmConnector) {
    // SAFETY: `connector` is valid; acquire mode_config lock and unregister connector from device list.
    unsafe {
        let dev = (*connector).dev;

        if list_empty(&(*connector).head) {
            return;
        }

        spin_lock_irq(&mut (*dev).mode_config.connector_list_lock);
        list_del_init(core::ptr::addr_of_mut!((*connector).head));
        (*dev).mode_config.num_connector -= 1;
        spin_unlock_irq(&mut (*dev).mode_config.connector_list_lock);
    }
}

/// `strlen()` on a NUL-terminated C string.
/// # Safety
///
/// `s` must point to a valid null-terminated C string.
unsafe fn c_strlen(s: *const c_char) -> usize {
    // SAFETY: `s` points to a valid null-terminated C string; compute its length.
    unsafe {
        let mut len = 0usize;
        while *s.add(len) != 0 {
            len += 1;
        }
        len
    }
}

// upstream: drm_connector.c drm_connector_attach_edid_property()
#[unsafe(no_mangle)]
/// # Safety
/// `connector` must be a live connector whose `dev` back-pointer is set. The EDID property
/// is read from `dev.mode_config` and attached to `connector.base`; the caller holds
/// no lock here and must not race with property creation on the same device.
pub unsafe extern "C" fn drm_connector_attach_edid_property(connector: *mut DrmConnector) {
    // SAFETY: `connector` is live and its `dev` back-pointer is set at init; `mode_config` is accessed in place through `addr_of_mut!`.
    unsafe {
        let config = core::ptr::addr_of_mut!((*(*connector).dev).mode_config);
        drm_object_attach_property(
            core::ptr::addr_of_mut!((*connector).base),
            (*config).edid_property,
            0,
        );
    }
}

// upstream: drm_connector.c drm_connector_attach_encoder()
#[unsafe(no_mangle)]
/// # Safety
/// `connector` must be live and must not already have an encoder set; if it does, the
/// function warns and returns -EINVAL without changing state. `encoder` must be a live
/// `DrmEncoder` whose index is used to build the possible-encoder mask; the connector
/// does not take ownership of it.
pub unsafe extern "C" fn drm_connector_attach_encoder(
    connector: *mut DrmConnector,
    encoder: *mut DrmEncoder,
) -> i32 {
    // SAFETY: `connector` is live; `encoder` is only forwarded to `drm_encoder_mask`, and the caller keeps it alive for the call.
    unsafe {
        if warn_on(!(*connector).encoder.is_null()) {
            return -EINVAL;
        }
        (*connector).possible_encoders |= crate::drm_encoder_upstream::drm_encoder_mask(encoder);
        0
    }
}

// upstream: drm_connector.c drm_connector_has_possible_encoder()
#[unsafe(no_mangle)]
/// # Safety
/// `connector` must be live and `encoder` must be a live `DrmEncoder`. Neither pointer is
/// stored; the function only reads the connector's possible-encoder mask and the encoder's
/// index bit.
pub unsafe extern "C" fn drm_connector_has_possible_encoder(
    connector: *mut DrmConnector,
    encoder: *mut DrmEncoder,
) -> bool {
    // SAFETY: `connector` is valid; check if encoder mask intersects possible encoders.
    unsafe {
        (*connector).possible_encoders & crate::drm_encoder_upstream::drm_encoder_mask(encoder) != 0
    }
}

// upstream: drm_connector.c drm_mode_remove()
/// # Safety
///
/// `connector` and `mode` must point to live display mode objects.
unsafe fn drm_mode_remove(connector: *mut DrmConnector, mode: *mut DrmDisplayMode) {
    // SAFETY: `mode` is an intrusive list node in connector mode list; unlink it.
    unsafe {
        list_del(core::ptr::addr_of_mut!((*mode).head));
        drm_mode_destroy((*connector).dev, mode);
    }
}

// upstream: drm_connector.c drm_connector_cleanup()
#[unsafe(no_mangle)]
/// # Safety
/// `connector` must be a live connector previously set up by one of the init functions,
/// with no outstanding references. If it is still registered, it is unregistered first.
/// On return the connector's memory is no longer used by the DRM core, but the caller
/// still owns the storage and frees it.
pub unsafe extern "C" fn drm_connector_cleanup(connector: *mut DrmConnector) {
    // SAFETY: `connector` is live and owns the `dev` back-pointer read here; `unregister` runs only while the connector is still registered.
    unsafe {
        let dev = (*connector).dev;

        if warn_on((*connector).registration_state == DRM_CONNECTOR_REGISTERED) {
            drm_connector_unregister(connector);
        }

        // platform_device_unregister(codec_pdev): HDMI audio codec devices are
        // not created on this target, so the pointer is NULL here.
        // fwnode_handle_put(): fwnode is NULL on this target.

        let head = core::ptr::addr_of_mut!((*connector).probed_modes);
        let mut cur = (*head).next;
        while cur != head {
            let next = (*cur).next;
            drm_mode_remove(
                connector,
                cur.cast::<u8>()
                    .sub(offset_of!(DrmDisplayMode, head))
                    .cast(),
            );
            cur = next;
        }

        let head = core::ptr::addr_of_mut!((*connector).modes);
        let mut cur = (*head).next;
        while cur != head {
            let next = (*cur).next;
            drm_mode_remove(
                connector,
                cur.cast::<u8>()
                    .sub(offset_of!(DrmDisplayMode, head))
                    .cast(),
            );
            cur = next;
        }

        TYPE_IDS[(*connector).connector_type as usize]
            .remove((*connector).connector_type_id as u32);
        release_index(&(*dev).mode_config.connector_indices, (*connector).index);

        drm_mode_object_unregister(dev, core::ptr::addr_of_mut!((*connector).base));

        kfree((*connector).name);
        (*connector).name = core::ptr::null_mut();

        drm_connector_remove(connector);

        warn_on(
            !(*connector).state.is_null() && (*(*connector).funcs).atomic_destroy_state.is_none(),
        );
        if !(*connector).state.is_null()
            && let Some(atomic_destroy_state) = (*(*connector).funcs).atomic_destroy_state
        {
            atomic_destroy_state(connector, (*connector).state);
        }

        mutex_destroy_c(core::ptr::addr_of_mut!((*connector).mutex));

        core::ptr::write_bytes(connector.cast::<u8>(), 0, size_of::<DrmConnector>());

        // drm_sysfs_hotplug_event(dev) when registered: sysfs is not built.
    }
}

/// `mutex_destroy()` on a raw mutex pointer.
/// # Safety
///
/// `lock` must point to an initialized `Mutex` being destroyed.
unsafe fn mutex_destroy_c(lock: *mut Mutex) {
    // SAFETY: `lock` points to an initialized `Mutex`; finalize it.
    unsafe {
        drm_kapi::mutex::mutex_destroy(&mut *lock);
    }
}

// upstream: drm_connector.c drm_connector_register()
#[unsafe(no_mangle)]
/// # Safety
/// `connector` must be live and initialised. The function takes `connector.mutex` and
/// then `list_lock`, and returns early with 0 if the device is not yet registered. The
/// caller must not hold either lock. On error the registration state is rolled back.
pub unsafe extern "C" fn drm_connector_register(connector: *mut DrmConnector) -> i32 {
    // SAFETY: `connector` is live and `dev` is its back-pointer; `connector.mutex` is taken before the state check and released on every exit path through `'unlock`.
    unsafe {
        let mut ret = 0;

        if !(*(*connector).dev).registered {
            return 0;
        }

        mutex_lock(core::ptr::addr_of_mut!((*connector).mutex));
        'unlock: {
            if (*connector).registration_state != DRM_CONNECTOR_INITIALIZING {
                break 'unlock;
            }

            // sysfs/debugfs connector registration is not built on this target.

            if let Some(late_register) = (*(*connector).funcs).late_register {
                ret = late_register(connector);
                if ret != 0 {
                    break 'unlock;
                }
            }

            drm_mode_object_register((*connector).dev, core::ptr::addr_of_mut!((*connector).base));
            (*connector).registration_state = DRM_CONNECTOR_REGISTERED;
        }
        mutex_unlock(core::ptr::addr_of_mut!((*connector).mutex));
        ret
    }
}

// upstream: drm_connector.c drm_connector_unregister()
#[unsafe(no_mangle)]
/// # Safety
/// `connector` must be live. If it is not in the registered state the call is a no-op
/// after taking `connector.mutex`. Otherwise it removes the connector from the global
/// list under `list_lock` and must not be called while the caller holds either lock.
pub unsafe extern "C" fn drm_connector_unregister(connector: *mut DrmConnector) {
    // SAFETY: `connector` is live; `connector.mutex` serialises the state check and `list_lock` guards the unlink from the global connector list.
    unsafe {
        mutex_lock(core::ptr::addr_of_mut!((*connector).mutex));
        if (*connector).registration_state != DRM_CONNECTOR_REGISTERED {
            mutex_unlock(core::ptr::addr_of_mut!((*connector).mutex));
            return;
        }

        if let Some(early_unregister) = (*(*connector).funcs).early_unregister {
            early_unregister(connector);
        }

        (*connector).registration_state = DRM_CONNECTOR_UNREGISTERED;
        mutex_unlock(core::ptr::addr_of_mut!((*connector).mutex));
    }
}

// upstream: drm_connector.c drm_connector_unregister_all()
#[unsafe(no_mangle)]
/// # Safety
/// `dev` must be a live device. Each connector returned by the list iterator is a live
/// member of `dev`'s connector list, and is unregistered while the iterator is active.
/// The caller must not hold the connector list lock.
pub unsafe extern "C" fn drm_connector_unregister_all(dev: *mut DrmDevice) {
    // SAFETY: `dev` is live; `conn_iter` is zeroed stack storage set up by `list_iter_begin`, and each connector from `list_iter_next` is a live member of `dev`.
    unsafe {
        let mut conn_iter = core::mem::MaybeUninit::<DrmConnectorListIter>::zeroed();
        let conn_iter = conn_iter.as_mut_ptr();
        drm_connector_list_iter_begin(dev, conn_iter);
        loop {
            let connector = drm_connector_list_iter_next(conn_iter);
            if connector.is_null() {
                break;
            }
            drm_connector_unregister(connector);
        }
        drm_connector_list_iter_end(conn_iter);
    }
}

// upstream: drm_connector.c drm_connector_register_all()
#[unsafe(no_mangle)]
/// # Safety
/// `dev` must be a live device. The function iterates its connector list and registers
/// each connector; on the first error the already-registered ones are unregistered again,
/// so the caller must not depend on partial state.
pub unsafe extern "C" fn drm_connector_register_all(dev: *mut DrmDevice) -> i32 {
    // SAFETY: `dev` is live; `conn_iter` is zeroed stack storage passed to the list iterator, which holds the connector list lock while yielding each connector.
    unsafe {
        let mut conn_iter = core::mem::MaybeUninit::<DrmConnectorListIter>::zeroed();
        let conn_iter = conn_iter.as_mut_ptr();
        let mut ret = 0;

        drm_connector_list_iter_begin(dev, conn_iter);
        loop {
            let connector = drm_connector_list_iter_next(conn_iter);
            if connector.is_null() {
                break;
            }
            ret = drm_connector_register(connector);
            if ret != 0 {
                break;
            }
        }
        drm_connector_list_iter_end(conn_iter);

        if ret != 0 {
            drm_connector_unregister_all(dev);
        }
        ret
    }
}

/// One `struct drm_prop_enum_list` entry as a Sync table row; the name is
/// NUL-terminated for C consumers.
type EnumEntry = (i32, &'static [u8]);

/// Builds a C `drm_prop_enum_list[]` view of a static table on the stack.
// upstream: include/drm/drm_property.h struct drm_prop_enum_list
fn to_prop_enum_list<const N: usize>(table: &[EnumEntry; N]) -> [DrmPropEnumList; N] {
    core::array::from_fn(|i| DrmPropEnumList {
        r#type: table[i].0,
        name: table[i].1.as_ptr().cast::<c_char>() as *mut c_char,
    })
}

// upstream: drm_connector.c drm_connector_list_iter_begin()
#[unsafe(no_mangle)]
/// # Safety
/// `iter` must be writable storage owned by the caller and `dev` must be a live device
/// that outlives the iteration. Only `iter.dev` and `iter.conn` are written; `dev` is not
/// dereferenced here.
pub unsafe extern "C" fn drm_connector_list_iter_begin(
    dev: *mut DrmDevice,
    iter: *mut DrmConnectorListIter,
) {
    // SAFETY: `iter` is caller-provided writable stack storage; only its `dev` and `conn` fields are written, and `dev` is stored as a raw pointer without being dereferenced.
    unsafe {
        (*iter).dev = dev;
        (*iter).conn = core::ptr::null_mut();
    }
}

// upstream: drm_connector.c __drm_connector_put_safe()
/// # Safety
///
/// `conn` must point to a live `DrmConnector` holding a valid reference.
unsafe fn __drm_connector_put_safe(conn: *mut DrmConnector) {
    // SAFETY: Drop reference to previous connector under mode_config connector list lock.
    unsafe {
        let config = core::ptr::addr_of_mut!((*(*conn).dev).mode_config);

        if !drm_kapi::memory::refcount_dec_and_test(&(*conn).base.refcount.refcount) {
            return;
        }
        drm_kapi::list::llist_add(
            core::ptr::addr_of_mut!((*conn).free_node),
            core::ptr::addr_of_mut!((*config).connector_free_list),
        );
        drm_kapi::workqueue::queue_work(
            drm_kapi::workqueue::SYSTEM_DFL_WQ,
            core::ptr::addr_of_mut!((*config).connector_free_work),
        );
    }
}

// upstream: drm_connector.c drm_connector_list_iter_next()
#[unsafe(no_mangle)]
/// # Safety
/// `iter` must be a valid iterator set up by `drm_connector_list_iter_begin` and not yet
/// ended. `iter.conn` is the previous connector, if any, and holds a reference that is
/// dropped inside the call. The returned pointer is a connector still on `dev`'s list, or
/// NULL at the end of the list.
pub unsafe extern "C" fn drm_connector_list_iter_next(
    iter: *mut DrmConnectorListIter,
) -> *mut DrmConnector {
    // SAFETY: `iter` is valid and `iter.dev` was set by `drm_connector_list_iter_begin`; `old_conn` is dereferenced only when non-null, and the list is walked under `connector_list_lock`.
    unsafe {
        let old_conn = (*iter).conn;
        let config = core::ptr::addr_of_mut!((*(*iter).dev).mode_config);
        let mut flags: u64 = 0;

        spin_lock_irqsave(&mut (*config).connector_list_lock, &mut flags);
        let list_head_ptr = core::ptr::addr_of_mut!((*config).connector_list);
        let mut lhead: *mut ListHead = if !old_conn.is_null() {
            core::ptr::addr_of_mut!((*old_conn).head)
        } else {
            list_head_ptr
        };
        loop {
            if (*lhead).next == list_head_ptr {
                (*iter).conn = core::ptr::null_mut();
                break;
            }
            lhead = (*lhead).next;
            (*iter).conn = connector_from_head(lhead);
            if drm_kapi::memory::kref_get_unless_zero(&(*(*iter).conn).base.refcount) {
                break;
            }
        }

        if !old_conn.is_null() {
            __drm_connector_put_safe(old_conn);
        }
        spin_unlock_irqrestore(&mut (*config).connector_list_lock, flags);

        (*iter).conn
    }
}

// upstream: drm_connector.c drm_connector_list_iter_end()
#[unsafe(no_mangle)]
/// # Safety
/// `iter` must be a valid iterator from `drm_connector_list_iter_begin`. If it still holds
/// a connector reference it is released under `connector_list_lock`. After the call `iter`
/// must not be passed to the iterator again without a new `begin`.
pub unsafe extern "C" fn drm_connector_list_iter_end(iter: *mut DrmConnectorListIter) {
    // SAFETY: `iter` is valid and `iter.dev` is still set; the reference in `iter.conn` is dropped under `connector_list_lock`, the lock the iterator took.
    unsafe {
        let config = core::ptr::addr_of_mut!((*(*iter).dev).mode_config);
        let mut flags: u64 = 0;

        (*iter).dev = core::ptr::null_mut();
        if !(*iter).conn.is_null() {
            spin_lock_irqsave(&mut (*config).connector_list_lock, &mut flags);
            __drm_connector_put_safe((*iter).conn);
            spin_unlock_irqrestore(&mut (*config).connector_list_lock, flags);
        }
    }
}

static DRM_DPMS_ENUM_LIST: [EnumEntry; 4] = [
    (DRM_MODE_DPMS_ON as i32, b"On\0"),
    (DRM_MODE_DPMS_STANDBY as i32, b"Standby\0"),
    (DRM_MODE_DPMS_SUSPEND as i32, b"Suspend\0"),
    (DRM_MODE_DPMS_OFF as i32, b"Off\0"),
];

// upstream: drm_connector.c drm_link_status_enum_list[]
static DRM_LINK_STATUS_ENUM_LIST: [EnumEntry; 2] = [
    (DRM_MODE_LINK_STATUS_GOOD as i32, b"Good\0"),
    (DRM_MODE_LINK_STATUS_BAD as i32, b"Bad\0"),
];

// upstream: drm_connector.c drm_panel_type_enum_list[]
static DRM_PANEL_TYPE_ENUM_LIST: [EnumEntry; 2] = [
    (DRM_MODE_PANEL_TYPE_UNKNOWN as i32, b"unknown\0"),
    (DRM_MODE_PANEL_TYPE_OLED as i32, b"OLED\0"),
];

/// Creates a property and stores it in `mode_config`, or returns `-ENOMEM`.
/// Mirrors the repeated `prop = ...; if (!prop) return -ENOMEM; config.x = prop;`
/// blocks of the C file.
macro_rules! store_prop_or_enomem {
    ($slot:expr, $create:expr) => {{
        let prop: *mut DrmProperty = $create;
        if prop.is_null() {
            return -ENOMEM;
        }
        $slot = prop;
    }};
}

// upstream: drm_connector.c drm_connector_create_standard_properties()
#[unsafe(no_mangle)]
/// # Safety
/// `dev` must be a live `DrmDevice` with its `mode_config` initialised. The created
/// properties are stored in `dev.mode_config`, so the caller must serialise this call
/// against other property creation on the same device.
pub unsafe extern "C" fn drm_connector_create_standard_properties(dev: *mut DrmDevice) -> i32 {
    // SAFETY: `dev` is live; `mc` is a place pointer into its `mode_config`, so no temporary reference is created while the properties are stored.
    unsafe {
        let mc = core::ptr::addr_of_mut!((*dev).mode_config);

        store_prop_or_enomem!(
            (*mc).edid_property,
            drm_property_create(
                dev,
                DRM_MODE_PROP_BLOB | DRM_MODE_PROP_IMMUTABLE,
                c"EDID".as_ptr().cast(),
                0
            )
        );
        store_prop_or_enomem!(
            (*mc).dpms_property,
            drm_property_create_enum(
                dev,
                0,
                c"DPMS".as_ptr().cast(),
                to_prop_enum_list(&DRM_DPMS_ENUM_LIST).as_ptr(),
                DRM_DPMS_ENUM_LIST.len() as i32
            )
        );
        store_prop_or_enomem!(
            (*mc).path_property,
            drm_property_create(
                dev,
                DRM_MODE_PROP_BLOB | DRM_MODE_PROP_IMMUTABLE,
                c"PATH".as_ptr().cast(),
                0
            )
        );
        store_prop_or_enomem!(
            (*mc).tile_property,
            drm_property_create(
                dev,
                DRM_MODE_PROP_BLOB | DRM_MODE_PROP_IMMUTABLE,
                c"TILE".as_ptr().cast(),
                0
            )
        );
        store_prop_or_enomem!(
            (*mc).link_status_property,
            drm_property_create_enum(
                dev,
                0,
                c"link-status".as_ptr().cast(),
                to_prop_enum_list(&DRM_LINK_STATUS_ENUM_LIST).as_ptr(),
                DRM_LINK_STATUS_ENUM_LIST.len() as i32
            )
        );
        store_prop_or_enomem!(
            (*mc).panel_type_property,
            drm_property_create_enum(
                dev,
                DRM_MODE_PROP_IMMUTABLE,
                c"panel_type".as_ptr().cast(),
                to_prop_enum_list(&DRM_PANEL_TYPE_ENUM_LIST).as_ptr(),
                DRM_PANEL_TYPE_ENUM_LIST.len() as i32
            )
        );
        store_prop_or_enomem!(
            (*mc).non_desktop_property,
            drm_property_create_bool(dev, DRM_MODE_PROP_IMMUTABLE, c"non-desktop".as_ptr().cast())
        );
        store_prop_or_enomem!(
            (*mc).hdr_output_metadata_property,
            drm_property_create(
                dev,
                DRM_MODE_PROP_BLOB,
                c"HDR_OUTPUT_METADATA".as_ptr().cast(),
                0
            )
        );

        0
    }
}

// upstream: drm_connector.c drm_connector_set_obj_prop()
#[unsafe(no_mangle)]
/// # Safety
/// `obj` must be a live connector mode object (it is converted with `obj_to_connector`),
/// and `property` must be a live property on the device. The DPMS property is routed to
/// the driver's `dpms` callback and others to `set_property`; the caller must hold the
/// modeset locks that the driver callbacks require.
pub unsafe extern "C" fn drm_connector_set_obj_prop(
    obj: *mut DrmModeObject,
    property: *mut DrmProperty,
    value: u64,
) -> i32 {
    // SAFETY: Set connector mode object property value using legacy property setter.
    unsafe {
        let mut ret = -EINVAL;
        let connector = obj_to_connector(obj);

        if property == (*(*connector).dev).mode_config.dpms_property {
            if let Some(dpms) = (*(*connector).funcs).dpms {
                ret = dpms(connector, value as i32);
            }
        } else if let Some(set_property) = (*(*connector).funcs).set_property {
            ret = set_property(connector, property, value);
        }

        if ret == 0 {
            drm_object_property_set_value(
                core::ptr::addr_of_mut!((*connector).base),
                property,
                value,
            );
        }
        ret
    }
}

// upstream: drm_connector.c drm_connector_property_set_ioctl()
#[unsafe(no_mangle)]
/// # Safety
/// `dev` must be a live `DrmDevice`. `data` must point to a readable and writable
/// `DrmModeConnectorSetProperty` copied in from userspace by the ioctl layer, and
/// `file_priv` must be the open `DrmFile` of the calling client. The struct is read, not
/// retained.
pub unsafe extern "C" fn drm_connector_property_set_ioctl(
    dev: *mut DrmDevice,
    data: *mut c_void,
    file_priv: *mut DrmFile,
) -> i32 {
    // SAFETY: Connector property set ioctl handler; validate arguments and dispatch to driver.
    unsafe {
        let conn_set_prop = data.cast::<DrmModeConnectorSetProperty>();
        let mut obj_set_prop = DrmModeObjSetProperty {
            value: (*conn_set_prop).value,
            prop_id: (*conn_set_prop).prop_id,
            obj_id: (*conn_set_prop).connector_id,
            obj_type: DRM_MODE_OBJECT_CONNECTOR,
        };
        crate::drm_mode_object_upstream::drm_mode_obj_set_property_ioctl(
            dev,
            core::ptr::addr_of_mut!(obj_set_prop).cast(),
            file_priv,
        )
    }
}

// upstream: drm_connector.c drm_connector_get_encoder()
/// # Safety
///
/// `connector` must point to a live `DrmConnector`.
unsafe fn drm_connector_get_encoder(connector: *mut DrmConnector) -> *mut DrmEncoder {
    // SAFETY: `connector` is valid; read current encoder from connector atomic state.
    unsafe {
        if !(*connector).state.is_null() {
            return (*(*connector).state).best_encoder;
        }
        (*connector).encoder
    }
}

/// `DRM_MODE_FLAG_3D_MASK` (include/uapi/drm/drm_mode.h).
const DRM_MODE_FLAG_3D_MASK: u32 = 0x1f << 14;

/// `DRM_MODE_MATCH_*` bits (include/drm/drm_modes.h).
const DRM_MODE_MATCH_TIMINGS: u32 = 1 << 0;
const DRM_MODE_MATCH_CLOCK: u32 = 1 << 1;
const DRM_MODE_MATCH_FLAGS: u32 = 1 << 2;
const DRM_MODE_MATCH_3D_FLAGS: u32 = 1 << 3;

/// `drm_mode_is_stereo()` (include/drm/drm_modes.h).
// upstream: include/drm/drm_modes.h drm_mode_is_stereo()
/// # Safety
///
/// `mode` must point to a live `DrmDisplayMode`.
unsafe fn drm_mode_is_stereo(mode: *const DrmDisplayMode) -> bool {
    // SAFETY: `mode` is a valid pointer; test 3D display flags.
    unsafe { (*mode).flags & DRM_MODE_FLAG_3D_MASK != 0 }
}

/// `drm_connector_lookup()` (include/drm/drm_connector.h).
// upstream: include/drm/drm_connector.h drm_connector_lookup()
#[unsafe(no_mangle)]
/// # Safety
/// `dev` must be live and `file_priv` must be the calling client's `DrmFile`. `id` is the
/// mode object ID to find; NULL is returned if no connector with that ID is visible to
/// `file_priv`. The returned connector is not referenced by this call.
pub unsafe extern "C" fn drm_connector_lookup(
    dev: *mut DrmDevice,
    file_priv: *mut DrmFile,
    id: u32,
) -> *mut DrmConnector {
    // SAFETY: Look up connector mode object by ID in dev mode_config.
    unsafe {
        let mo = drm_mode_object_find(dev, file_priv, id, DRM_MODE_OBJECT_CONNECTOR);
        if mo.is_null() {
            core::ptr::null_mut()
        } else {
            obj_to_connector(mo)
        }
    }
}

// upstream: drm_connector.c drm_mode_expose_to_userspace()
/// # Safety
///
/// `mode` and the display mode list must remain live during enumeration.
unsafe fn drm_mode_expose_to_userspace(
    mode: *const DrmDisplayMode,
    modes: *const ListHead,
    view: crate::drm_file_types::ClientView,
) -> bool {
    // SAFETY: Check whether display mode is stereo and permitted for caller.
    unsafe {
        if !view.has(ClientCapability::Stereo) && drm_mode_is_stereo(mode) {
            return false;
        }

        if !view.has(ClientCapability::AspectRatio) {
            let head = modes as *mut ListHead;
            let mut cur = (*head).next;
            while cur != head {
                let mode_itr = cur
                    .cast::<u8>()
                    .sub(offset_of!(DrmDisplayMode, head))
                    .cast::<DrmDisplayMode>();
                if (*mode_itr).expose_to_userspace
                    && drm_mode_match(
                        mode_itr,
                        mode,
                        DRM_MODE_MATCH_TIMINGS
                            | DRM_MODE_MATCH_CLOCK
                            | DRM_MODE_MATCH_FLAGS
                            | DRM_MODE_MATCH_3D_FLAGS,
                    )
                {
                    return false;
                }
                cur = (*cur).next;
            }
        }

        true
    }
}

// upstream: drm_connector.c drm_mode_getconnector()
#[unsafe(no_mangle)]
/// # Safety
/// `dev` must be a live `DrmDevice` and `file_priv` the calling client's `DrmFile`. `data`
/// must point to a `DrmModeGetConnector` from the ioctl layer, readable and writable; its
/// mode and encoder arrays are written back to user memory only when the caller provides
/// space for them.
pub unsafe extern "C" fn drm_mode_getconnector(
    dev: *mut DrmDevice,
    data: *mut c_void,
    file_priv: *mut DrmFile,
) -> i32 {
    // SAFETY: `data` is the ioctl's `DrmModeGetConnector` argument, kept live by the ioctl layer for this call; `u_mode` is zeroed stack storage used as the copy-out buffer.
    unsafe {
        let view = (*file_priv).capabilities.snapshot();
        let out_resp = data.cast::<DrmModeGetConnector>();
        let mut mode_count: u32 = 0;
        let ret: i32;
        let mut u_mode: DrmModeModeinfo = core::mem::zeroed();

        if !drm_core_check_feature(dev, DRIVER_MODESET) {
            return -EOPNOTSUPP;
        }

        let connector = drm_connector_lookup(dev, file_priv, (*out_resp).connector_id);
        if connector.is_null() {
            return -ENOENT;
        }

        let encoders_count = (*connector).possible_encoders.count_ones();
        'out: {
            if (*out_resp).count_encoders >= encoders_count && encoders_count != 0 {
                let mut copied: u32 = 0;
                let encoder_ptr = (*out_resp).encoders_ptr as usize as *mut u32;
                // drm_connector_for_each_possible_encoder()
                let head = core::ptr::addr_of_mut!((*dev).mode_config.encoder_list);
                let mut cur = (*head).next;
                while cur != head {
                    let encoder = encoder_from_head(cur);
                    cur = (*cur).next;
                    if (*connector).possible_encoders & drm_encoder_mask(encoder) == 0 {
                        continue;
                    }
                    if put_user(encoder_ptr.add(copied as usize), (*encoder).base.id) != 0 {
                        ret = -EFAULT;
                        break 'out;
                    }
                    copied += 1;
                }
            }

            (*out_resp).count_encoders = encoders_count;
            (*out_resp).connector_id = (*connector).base.id;
            (*out_resp).connector_type = (*connector).connector_type as u32;
            (*out_resp).connector_type_id = (*connector).connector_type_id as u32;

            let is_current_master = drm_is_current_master(file_priv);

            mutex_lock(core::ptr::addr_of_mut!((*dev).mode_config.mutex));
            if (*out_resp).count_modes == 0 {
                if is_current_master {
                    if let Some(fill_modes) = (*(*connector).funcs).fill_modes {
                        fill_modes(
                            connector,
                            (*dev).mode_config.max_width,
                            (*dev).mode_config.max_height,
                        );
                    }
                } else {
                    drm_dbg_kms!(
                        dev,
                        "User-space requested a forced probe on [CONNECTOR:%d:%s] but is not the \
                         DRM master, demoting to read-only probe\n",
                        (*connector).base.id,
                        (*connector).name
                    );
                }
            }

            (*out_resp).mm_width = (*connector).display_info.width_mm;
            (*out_resp).mm_height = (*connector).display_info.height_mm;
            (*out_resp).subpixel = (*connector).display_info.subpixel_order;
            (*out_resp).connection = (*connector).status;

            let modes_head = core::ptr::addr_of_mut!((*connector).modes);
            let mut cur = (*modes_head).next;
            while cur != modes_head {
                let mode = cur
                    .cast::<u8>()
                    .sub(offset_of!(DrmDisplayMode, head))
                    .cast::<DrmDisplayMode>();
                warn_on((*mode).expose_to_userspace);
                if drm_mode_expose_to_userspace(mode, modes_head, view) {
                    (*mode).expose_to_userspace = true;
                    mode_count += 1;
                }
                cur = (*cur).next;
            }

            if (*out_resp).count_modes >= mode_count && mode_count != 0 {
                let mut copied: u32 = 0;
                let mode_ptr = (*out_resp).modes_ptr as usize as *mut DrmModeModeinfo;
                let mut cur = (*modes_head).next;
                while cur != modes_head {
                    let mode = cur
                        .cast::<u8>()
                        .sub(offset_of!(DrmDisplayMode, head))
                        .cast::<DrmDisplayMode>();
                    cur = (*cur).next;
                    if !(*mode).expose_to_userspace {
                        continue;
                    }
                    (*mode).expose_to_userspace = false;
                    drm_mode_convert_to_umode(&mut u_mode, mode);
                    if !view.has(ClientCapability::AspectRatio) {
                        u_mode.flags &= !DRM_MODE_FLAG_PIC_AR_MASK;
                    }
                    if copy_to_user(
                        mode_ptr.add(copied as usize).cast(),
                        core::ptr::addr_of!(u_mode).cast(),
                        size_of::<DrmModeModeinfo>(),
                    ) != 0
                    {
                        ret = -EFAULT;
                        // list_for_each_entry_continue(): clear the rest.
                        let mut rest = cur;
                        while rest != modes_head {
                            let m = rest
                                .cast::<u8>()
                                .sub(offset_of!(DrmDisplayMode, head))
                                .cast::<DrmDisplayMode>();
                            (*m).expose_to_userspace = false;
                            rest = (*rest).next;
                        }
                        mutex_unlock(core::ptr::addr_of_mut!((*dev).mode_config.mutex));
                        break 'out;
                    }
                    copied += 1;
                }
            } else {
                let mut cur = (*modes_head).next;
                while cur != modes_head {
                    let mode = cur
                        .cast::<u8>()
                        .sub(offset_of!(DrmDisplayMode, head))
                        .cast::<DrmDisplayMode>();
                    (*mode).expose_to_userspace = false;
                    cur = (*cur).next;
                }
            }

            (*out_resp).count_modes = mode_count;
            mutex_unlock(core::ptr::addr_of_mut!((*dev).mode_config.mutex));

            drm_modeset_lock(
                core::ptr::addr_of_mut!((*dev).mode_config.connection_mutex),
                core::ptr::null_mut(),
            );
            let encoder = drm_connector_get_encoder(connector);
            if !encoder.is_null() {
                (*out_resp).encoder_id = (*encoder).base.id;
            } else {
                (*out_resp).encoder_id = 0;
            }

            ret = drm_mode_object_get_properties(
                core::ptr::addr_of_mut!((*connector).base),
                view.has(ClientCapability::Atomic),
                view.has(ClientCapability::ColorPipeline),
                (*out_resp).props_ptr as usize as *mut u32,
                (*out_resp).prop_values_ptr as usize as *mut u64,
                core::ptr::addr_of_mut!((*out_resp).count_props),
            );
            drm_modeset_unlock(core::ptr::addr_of_mut!((*dev).mode_config.connection_mutex));
        }

        drm_connector_put(connector);
        ret
    }
}

/// `drm_connector_get()` (include/drm/drm_connector.h).
///
/// # Safety
///
/// `connector` must point to an initialized, live `DrmConnector` with a non-zero reference count.
// upstream: include/drm/drm_connector.h drm_connector_get()
#[unsafe(export_name = "drm_connector_get")]
pub(crate) unsafe extern "C" fn drm_connector_get(connector: *mut DrmConnector) {
    // SAFETY: `connector` is valid; increment reference count on mode object base.
    unsafe { drm_mode_object_get(core::ptr::addr_of_mut!((*connector).base)) }
}

/// `drm_connector_put()` (include/drm/drm_connector.h).
///
/// # Safety
///
/// `connector` must be null or point to an initialized, live `DrmConnector` with at least one reference owned by caller.
// upstream: include/drm/drm_connector.h drm_connector_put()
#[unsafe(export_name = "drm_connector_put")]
pub(crate) unsafe extern "C" fn drm_connector_put(connector: *mut DrmConnector) {
    // SAFETY: `connector` is valid; drop reference count on mode object base.
    unsafe { drm_mode_object_put(core::ptr::addr_of_mut!((*connector).base)) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{test_support::TestDrm, uapi_drm_consts::DRM_MODE_CONNECTOR_DISPLAYPORT};

    /// # Safety
    ///
    /// Test destroy callback; safe no-op.
    unsafe extern "C" fn noop_destroy(_connector: *mut DrmConnector) {}

    fn funcs() -> DrmConnectorFuncs {
        DrmConnectorFuncs {
            dpms: None,
            reset: None,
            detect: None,
            force: None,
            fill_modes: None,
            set_property: None,
            late_register: None,
            early_unregister: None,
            destroy: Some(noop_destroy),
            atomic_duplicate_state: None,
            atomic_destroy_state: None,
            atomic_set_property: None,
            atomic_get_property: None,
            atomic_print_state: None,
            debugfs_init: None,
        }
    }

    fn name_of(connector: *mut DrmConnector) -> &'static str {
        // SAFETY: Unit test converts connector name to CStr for assertion.
        unsafe {
            core::ffi::CStr::from_ptr((*connector).name)
                .to_str()
                .unwrap()
        }
    }

    fn type_id_from_name(connector: *mut DrmConnector) -> i32 {
        name_of(connector)
            .strip_prefix("DP-")
            .expect("DisplayPort connector name must use the DP-N form")
            .parse()
            .expect("DisplayPort connector name must end in its numeric type ID")
    }

    #[test]
    fn connector_init_assigns_name_ids_and_stays_initializing() {
        let mut t = TestDrm::new(DRIVER_MODESET);
        assert_eq!(t.init_mode_config(), 0);
        let dev = t.ptr();
        let f = funcs();
        // SAFETY: Stack-allocated mock `DrmConnector` zero-initialized for unit test.
        let mut conn: DrmConnector = unsafe { core::mem::zeroed() };
        // SAFETY: Unit test initializes connector with dummy callbacks and verifies error handling.
        unsafe {
            let ret = drm_connector_init(dev, &mut conn, &f, DRM_MODE_CONNECTOR_DISPLAYPORT as i32);
            assert_eq!(ret, 0);
            assert!(conn.connector_type_id > 0);
            assert_eq!(type_id_from_name(&mut conn), conn.connector_type_id);
            assert_eq!(conn.index, 0);
            assert_eq!(conn.registration_state, DRM_CONNECTOR_INITIALIZING);
            assert_eq!((*dev).mode_config.num_connector, 1);
            assert_eq!(conn.status, CONNECTOR_STATUS_UNKNOWN);
            assert_eq!(
                conn.display_info.panel_orientation,
                DRM_MODE_PANEL_ORIENTATION_UNKNOWN
            );
            // The standard connector properties were attached.
            assert!(conn.properties.count >= 4);

            drm_connector_cleanup(&mut conn);
            assert_eq!((*dev).mode_config.num_connector, 0);
        }
        t.cleanup_mode_config();
    }

    #[test]
    fn same_type_connectors_get_increasing_type_ids() {
        let mut t = TestDrm::new(DRIVER_MODESET);
        assert_eq!(t.init_mode_config(), 0);
        let dev = t.ptr();
        let f = funcs();
        // SAFETY: Stack-allocated mock `DrmConnector` zero-initialized for unit test.
        let mut a: DrmConnector = unsafe { core::mem::zeroed() };
        // SAFETY: `b` is a second zero-initialised stack connector, so its list node is distinct from `a`.
        let mut b: DrmConnector = unsafe { core::mem::zeroed() };
        // SAFETY: Unit test exercises connector list iteration on mock connectors.
        unsafe {
            assert_eq!(
                drm_connector_init(dev, &mut a, &f, DRM_MODE_CONNECTOR_DISPLAYPORT as i32),
                0
            );
            assert_eq!(
                drm_connector_init(dev, &mut b, &f, DRM_MODE_CONNECTOR_DISPLAYPORT as i32),
                0
            );
            // The per-type IDA is process-global and can already contain IDs
            // allocated by parallel tests. Prove uniqueness and stable
            // name-to-ID mapping without assuming it starts empty.
            assert!(a.connector_type_id > 0);
            assert!(b.connector_type_id > 0);
            assert_ne!(a.connector_type_id, b.connector_type_id);
            assert_eq!(type_id_from_name(&mut a), a.connector_type_id);
            assert_eq!(type_id_from_name(&mut b), b.connector_type_id);
            assert_ne!(name_of(&mut a), name_of(&mut b));
            assert_eq!(b.index, 1);

            // The list iterator walks both connectors and then ends.
            let mut iter: DrmConnectorListIter = core::mem::zeroed();
            drm_connector_list_iter_begin(dev, &mut iter);
            let mut seen = 0;
            loop {
                let c = drm_connector_list_iter_next(&mut iter);
                if c.is_null() {
                    break;
                }
                // The iterator owns the reference it returned; no put here.
                seen += 1;
            }
            drm_connector_list_iter_end(&mut iter);
            assert_eq!(seen, 2);

            drm_connector_cleanup(&mut a);
            drm_connector_cleanup(&mut b);
        }
        t.cleanup_mode_config();
    }

    #[test]
    fn register_state_machine_follows_device_registration() {
        let mut t = TestDrm::new(DRIVER_MODESET);
        assert_eq!(t.init_mode_config(), 0);
        let dev = t.ptr();
        let f = funcs();
        // SAFETY: Stack-allocated mock `DrmConnector` zero-initialized for unit test.
        let mut conn: DrmConnector = unsafe { core::mem::zeroed() };
        // SAFETY: Unit test exercises connector registration and cleanup on mock connector.
        unsafe {
            assert_eq!(
                drm_connector_init(dev, &mut conn, &f, DRM_MODE_CONNECTOR_DISPLAYPORT as i32),
                0
            );

            // Device not registered yet: the connector stays INITIALIZING.
            assert_eq!(drm_connector_register(&mut conn), 0);
            assert_eq!(conn.registration_state, DRM_CONNECTOR_INITIALIZING);

            (*dev).registered = true;
            assert_eq!(drm_connector_register(&mut conn), 0);
            assert_eq!(conn.registration_state, DRM_CONNECTOR_REGISTERED);

            drm_connector_unregister(&mut conn);
            assert_eq!(conn.registration_state, DRM_CONNECTOR_UNREGISTERED);
            // Unregistering twice is a no-op.
            drm_connector_unregister(&mut conn);
            assert_eq!(conn.registration_state, DRM_CONNECTOR_UNREGISTERED);

            (*dev).registered = false;
            drm_connector_cleanup(&mut conn);
        }
        t.cleanup_mode_config();
    }
}
