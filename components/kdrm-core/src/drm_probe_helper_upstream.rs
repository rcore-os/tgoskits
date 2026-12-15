// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Port of Linux `drivers/gpu/drm/drm_probe_helper.c`.

use core::mem::offset_of;

use drm_kapi::config::EDEADLK;

use crate::{
    drm_connector_types::{
        CONNECTOR_STATUS_CONNECTED, CONNECTOR_STATUS_DISCONNECTED, CONNECTOR_STATUS_UNKNOWN,
        DRM_FORCE_ON, DRM_FORCE_ON_DIGITAL, DRM_FORCE_UNSPECIFIED, DrmConnector,
    },
    drm_crtc_types::DrmCrtc,
    drm_encoder_types::DrmEncoder,
    drm_modes_types::{
        DrmDisplayMode, DrmModeStatus, MODE_ERROR, MODE_NO_DBLESCAN, MODE_NO_INTERLACE,
        MODE_NO_STEREO, MODE_OK, MODE_STALE,
    },
    drm_modeset_helper_vtables_types::{
        DrmConnectorHelperFuncs, DrmCrtcHelperFuncs, DrmEncoderHelperFuncs,
    },
    drm_modeset_lock_types::DrmModesetAcquireCtx,
    uapi_drm_consts::{
        DRM_MODE_CONNECTOR_DISPLAYPORT, DRM_MODE_FLAG_3D_MASK, DRM_MODE_FLAG_DBLSCAN,
        DRM_MODE_FLAG_INTERLACE, DRM_MODE_FLAG_NHSYNC, DRM_MODE_FLAG_NVSYNC, DRM_MODE_FLAG_PHSYNC,
        DRM_MODE_FLAG_PVSYNC, DRM_MODE_TYPE_DRIVER, DRM_MODE_TYPE_USERDEF,
    },
};

/// # Safety
/// The node belongs to a live display mode in the locked connector list.
#[inline]
unsafe fn mode_at(node: *mut drm_kapi::types::ListHead) -> *mut DrmDisplayMode {
    // SAFETY: `node` points to the `head` list node of an enclosing `DrmDisplayMode`
    // within an active allocation per caller preconditions. Offset arithmetic matches
    // the layout of `DrmDisplayMode`.
    unsafe {
        node.cast::<u8>()
            .sub(offset_of!(DrmDisplayMode, head))
            .cast()
    }
}

// upstream: drm_probe_helper.c drm_mode_validate_flag()
/// # Safety
///
/// `mode` must be a valid, readable pointer to an initialized `DrmDisplayMode`.
unsafe fn drm_mode_validate_flag(mode: *const DrmDisplayMode, flags: u32) -> DrmModeStatus {
    // SAFETY: `mode` is a valid, readable pointer to an initialized `DrmDisplayMode`
    // per caller preconditions; reading `flags` does not alias mutably.
    unsafe {
        if (*mode).flags & DRM_MODE_FLAG_INTERLACE != 0 && flags & DRM_MODE_FLAG_INTERLACE == 0 {
            return MODE_NO_INTERLACE;
        }
        if (*mode).flags & DRM_MODE_FLAG_DBLSCAN != 0 && flags & DRM_MODE_FLAG_DBLSCAN == 0 {
            return MODE_NO_DBLESCAN;
        }
        if (*mode).flags & DRM_MODE_FLAG_3D_MASK != 0 && flags & DRM_MODE_FLAG_3D_MASK == 0 {
            return MODE_NO_STEREO;
        }
    }
    MODE_OK
}

// upstream: drm_probe_helper.c drm_connector_mode_valid()
/// # Safety
///
/// - `connector` must be a valid, live pointer to `DrmConnector`.
/// - `mode` must be a valid, live pointer to `DrmDisplayMode`.
/// - `status` must be a valid, writable pointer to `DrmModeStatus`.
/// - If `ctx` is non-null, it must point to a valid `DrmModesetAcquireCtx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_connector_mode_valid(
    connector: *mut DrmConnector,
    mode: *mut DrmDisplayMode,
    ctx: *mut DrmModesetAcquireCtx,
    status: *mut DrmModeStatus,
) -> i32 {
    // SAFETY: `connector` and `status` are valid and live per caller preconditions.
    // If `helper_private` is non-null, it points to a valid `DrmConnectorHelperFuncs`
    // table that remains live for the duration of the connector. Driver callbacks
    // are invoked with valid pointers as required by their contracts.
    unsafe {
        let funcs: *mut DrmConnectorHelperFuncs = (*connector).helper_private;
        if funcs.is_null() {
            *status = MODE_OK;
        } else if let Some(mode_valid_ctx) = (*funcs).mode_valid_ctx {
            return mode_valid_ctx(connector, mode, ctx, status);
        } else if let Some(mode_valid) = (*funcs).mode_valid {
            *status = mode_valid(connector, mode);
        } else {
            *status = MODE_OK;
        }
    }
    0
}

/// # Safety
///
/// `encoder` and `crtc` must be valid, live pointers to initialized `DrmEncoder`
/// and `DrmCrtc` structs respectively.
unsafe fn drm_encoder_crtc_ok(encoder: *mut DrmEncoder, crtc: *mut DrmCrtc) -> bool {
    // SAFETY: `encoder` and `crtc` are valid, live pointers per caller preconditions.
    // Reading `possible_crtcs` is sound, and `drm_crtc_mask` safely accesses `crtc->index`.
    unsafe { ((*encoder).possible_crtcs & crate::drm_crtc_upstream::drm_crtc_mask(crtc)) != 0 }
}

/// # Safety
///
/// - `mode` must be a valid, live pointer to `DrmDisplayMode`.
/// - `connector` must be a valid, live pointer to `DrmConnector` attached to a valid `dev`.
/// - `status` must be a valid, writable pointer to `DrmModeStatus`.
/// - `ctx` must be a valid pointer to `DrmModesetAcquireCtx` or null.
/// - Modeset locks protecting `encoder_list` and `crtc_list` must be held by the caller.
unsafe fn drm_mode_validate_pipeline(
    mode: *mut DrmDisplayMode,
    connector: *mut DrmConnector,
    ctx: *mut DrmModesetAcquireCtx,
    status: *mut DrmModeStatus,
) -> i32 {
    // SAFETY: `connector`, `mode`, and `status` are valid per caller preconditions.
    // `(*connector).dev` points to a live `DrmDevice` whose `mode_config` lists are
    // protected by the caller's modeset synchronization. List entries in `encoder_list`
    // and `crtc_list` are embedded in valid `DrmEncoder` and `DrmCrtc` structs; offset
    // subtraction via `offset_of!` correctly recovers container pointers within their allocations.
    unsafe {
        let dev = (*connector).dev;
        let ret = drm_connector_mode_valid(connector, mode, ctx, status);
        if ret != 0 || *status != MODE_OK {
            return ret;
        }
        let enc_head = core::ptr::addr_of_mut!((*dev).mode_config.encoder_list);
        let mut enc_link = (*enc_head).next;
        while !core::ptr::eq(enc_link, enc_head) {
            let encoder = enc_link
                .cast::<u8>()
                .sub(offset_of!(DrmEncoder, head))
                .cast::<DrmEncoder>();
            enc_link = (*enc_link).next;
            if ((*connector).possible_encoders & (1u32 << (*encoder).index)) == 0 {
                continue;
            }
            *status = drm_encoder_mode_valid(encoder, mode);
            if *status != MODE_OK {
                continue;
            }

            if !drm_kapi::list::list_empty(&(*encoder).bridge_chain) {
                *status = MODE_ERROR;
                continue;
            }

            let crtc_head = core::ptr::addr_of_mut!((*dev).mode_config.crtc_list);
            let mut crtc_link = (*crtc_head).next;
            while !core::ptr::eq(crtc_link, crtc_head) {
                let crtc = crtc_link
                    .cast::<u8>()
                    .sub(offset_of!(DrmCrtc, head))
                    .cast::<DrmCrtc>();
                crtc_link = (*crtc_link).next;
                if !drm_encoder_crtc_ok(encoder, crtc) {
                    continue;
                }
                *status = drm_crtc_mode_valid(crtc, mode);
                if *status == MODE_OK {
                    return 0;
                }
            }
        }
        ret
    }
}

// upstream: drm_probe_helper.c drm_crtc_mode_valid()
/// # Safety
///
/// - If non-null, `crtc` must point to a valid, live `DrmCrtc`.
/// - `mode` must point to a valid, readable `DrmDisplayMode`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_crtc_mode_valid(
    crtc: *mut DrmCrtc,
    mode: *const DrmDisplayMode,
) -> DrmModeStatus {
    if crtc.is_null() {
        return MODE_OK;
    }
    // SAFETY: `crtc` is verified non-null and points to a live `DrmCrtc` per caller
    // preconditions. If `helper_private` is non-null, it points to a valid
    // `DrmCrtcHelperFuncs` vtable. `mode` is cast to mut per C callback signature.
    unsafe {
        let funcs: *mut DrmCrtcHelperFuncs = (*crtc).helper_private;
        if funcs.is_null() {
            return MODE_OK;
        }
        match (*funcs).mode_valid {
            Some(mode_valid) => mode_valid(crtc, mode.cast_mut()),
            None => MODE_OK,
        }
    }
}

// upstream: drm_probe_helper.c drm_encoder_mode_valid()
/// # Safety
///
/// - If non-null, `encoder` must point to a valid, live `DrmEncoder`.
/// - `mode` must point to a valid, readable `DrmDisplayMode`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_encoder_mode_valid(
    encoder: *mut DrmEncoder,
    mode: *const DrmDisplayMode,
) -> DrmModeStatus {
    if encoder.is_null() {
        return MODE_OK;
    }
    // SAFETY: `encoder` is verified non-null and points to a live `DrmEncoder` per
    // caller preconditions. If `helper_private` is non-null, it points to a valid
    // `DrmEncoderHelperFuncs` vtable. `mode` is cast to mut per C callback signature.
    unsafe {
        let funcs: *mut DrmEncoderHelperFuncs = (*encoder).helper_private;
        if funcs.is_null() {
            return MODE_OK;
        }
        match (*funcs).mode_valid {
            Some(mode_valid) => mode_valid(encoder, mode.cast_mut()),
            None => MODE_OK,
        }
    }
}

// upstream: drm_crtc_helper.c drm_connector_get_single_encoder()
/// # Safety
///
/// - If non-null, `connector` must point to a valid, live `DrmConnector`.
/// - `(*connector).dev` must point to a valid `DrmDevice` whose `encoder_list` is stable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_connector_get_single_encoder(
    connector: *mut DrmConnector,
) -> *mut DrmEncoder {
    // SAFETY: `connector` is verified non-null by the first check, so reading its `dev` field is valid.
    if connector.is_null() || unsafe { (*connector).dev.is_null() } {
        return core::ptr::null_mut();
    }
    // SAFETY: `connector` and `(*connector).dev` are non-null and valid. Traversal of
    // `dev->mode_config.encoder_list` accesses nodes embedded in live `DrmEncoder` allocations
    // where offset subtraction via `offset_of!(DrmEncoder, head)` yields valid container pointers.
    unsafe {
        let dev = (*connector).dev;
        let head = core::ptr::addr_of_mut!((*dev).mode_config.encoder_list);
        let mut node = (*head).next;
        while !core::ptr::eq(node, head) {
            let encoder = node
                .cast::<u8>()
                .sub(offset_of!(DrmEncoder, head))
                .cast::<DrmEncoder>();
            if ((*connector).possible_encoders & (1u32 << (*encoder).index)) != 0 {
                return encoder;
            }
            node = (*node).next;
        }
    }
    core::ptr::null_mut()
}

/// # Safety
///
/// - `connector` must be a valid, live pointer to `DrmConnector`.
/// - If `ctx` is non-null, it must be an initialized `DrmModesetAcquireCtx`.
/// - Modeset locks required by the driver's detect callbacks must be held by the caller.
unsafe fn detect_connector_status(
    connector: *mut DrmConnector,
    ctx: *mut DrmModesetAcquireCtx,
    force: bool,
) -> i32 {
    // SAFETY: `connector` is valid and live per caller preconditions. If `helper_private`
    // or `funcs` is non-null, they point to initialized function tables whose lifetimes
    // outlive `connector`. Driver detect callbacks are invoked with caller-provided arguments.
    unsafe {
        let funcs: *mut DrmConnectorHelperFuncs = (*connector).helper_private;
        if !funcs.is_null()
            && let Some(detect_ctx) = (*funcs).detect_ctx
        {
            return detect_ctx(connector, ctx, force);
        }
        if !(*connector).funcs.is_null()
            && let Some(detect) = (*(*connector).funcs).detect
        {
            return detect(connector, force) as i32;
        }
    }
    CONNECTOR_STATUS_CONNECTED as i32
}

/// # Safety
///
/// `connector` must be a valid, live pointer to `DrmConnector` whose `dev` points to
/// a valid `DrmDevice`.
unsafe fn drm_helper_probe_detect_locked(connector: *mut DrmConnector, force: bool) -> i32 {
    // SAFETY: `connector` is valid and live per caller preconditions, so reading `dev` is sound.
    let dev = unsafe { (*connector).dev };
    // SAFETY: `DrmModesetAcquireCtx` is a C-compatible struct zero-initialized before acquisition.
    let mut ctx: DrmModesetAcquireCtx = unsafe { core::mem::zeroed() };
    // SAFETY: `ctx` points to the local stack-allocated acquire context; flags are 0.
    unsafe { crate::drm_modeset_lock_upstream::drm_modeset_acquire_init(&mut ctx, 0) };
    let ret = loop {
        // SAFETY: `dev` is valid, so `connection_mutex` is a live modeset lock.
        // `ctx` is the local acquire context initialized above.
        let ret = unsafe {
            crate::drm_modeset_lock_upstream::drm_modeset_lock(
                core::ptr::addr_of_mut!((*dev).mode_config.connection_mutex),
                &mut ctx,
            )
        };
        if ret == -EDEADLK {
            // SAFETY: `ctx` is an initialized acquire context backed by the stack that encountered deadlock.
            unsafe { crate::drm_modeset_lock_upstream::drm_modeset_backoff(&mut ctx) };
            continue;
        }
        if ret != 0 {
            break CONNECTOR_STATUS_UNKNOWN as i32;
        }
        // SAFETY: `connector` is valid, and `ctx` holds `connection_mutex` acquired above.
        let detect = unsafe { detect_connector_status(connector, &mut ctx, force) };
        if detect == -EDEADLK {
            // SAFETY: `ctx` encountered deadlock during status detection and must back off.
            unsafe { crate::drm_modeset_lock_upstream::drm_modeset_backoff(&mut ctx) };
            continue;
        }
        break if detect < 0 {
            CONNECTOR_STATUS_UNKNOWN as i32
        } else {
            detect
        };
    };
    // SAFETY: `connector` is valid per preconditions, allowing `status` and `epoch_counter`
    // access. `ctx` was initialized above and must drop held locks and finalize before exiting.
    unsafe {
        if ret as u32 != (*connector).status {
            (*connector).epoch_counter = (*connector).epoch_counter.wrapping_add(1);
        }
        crate::drm_modeset_lock_upstream::drm_modeset_drop_locks(&mut ctx);
        crate::drm_modeset_lock_upstream::drm_modeset_acquire_fini(&mut ctx);
    }
    ret
}

// upstream: drm_probe_helper.c drm_helper_probe_detect()
/// # Safety
///
/// - If non-null, `connector` must point to a valid, live `DrmConnector`.
/// - If `ctx` is non-null, it must be an initialized `DrmModesetAcquireCtx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_helper_probe_detect(
    connector: *mut DrmConnector,
    ctx: *mut DrmModesetAcquireCtx,
    force: bool,
) -> i32 {
    // SAFETY: `connector` is verified non-null by the first check, making reading `dev` valid.
    if connector.is_null() || unsafe { (*connector).dev.is_null() } {
        return CONNECTOR_STATUS_UNKNOWN as i32;
    }
    // SAFETY: `connector` and `(*connector).dev` are verified non-null. When `ctx` is non-null,
    // `connection_mutex` is locked with the caller-provided context and `detect_connector_status`
    // is called with valid pointers. `epoch_counter` is updated on the live connector.
    unsafe {
        let dev = (*connector).dev;
        if ctx.is_null() {
            return drm_helper_probe_detect_locked(connector, force);
        }
        let ret = crate::drm_modeset_lock_upstream::drm_modeset_lock(
            core::ptr::addr_of_mut!((*dev).mode_config.connection_mutex),
            ctx,
        );
        if ret != 0 {
            return ret;
        }
        let status = detect_connector_status(connector, ctx, force);
        if status >= 0 && status as u32 != (*connector).status {
            (*connector).epoch_counter = (*connector).epoch_counter.wrapping_add(1);
        }
        status
    }
}

/// # Safety
///
/// `connector` must point to a valid, live `DrmConnector` with initialized
/// `cmdline_mode`, `probed_modes` list, and valid `dev` pointer.
unsafe fn drm_helper_probe_add_cmdline_mode(connector: *mut DrmConnector) -> i32 {
    // SAFETY: `connector` and `(*connector).dev` are valid per caller preconditions.
    // `probed_modes` is an intrusive list of `DrmDisplayMode` nodes; `mode_at` safely recovers
    // enclosing structs. `drm_mode_create_from_cmdline_mode` and `drm_mode_probed_add` operate
    // on valid device, mode, and connector pointers.
    unsafe {
        let cmdline = core::ptr::addr_of_mut!((*connector).cmdline_mode);
        if !(*cmdline).specified {
            return 0;
        }
        let head = core::ptr::addr_of_mut!((*connector).probed_modes);
        let mut node = (*head).next;
        while !core::ptr::eq(node, head) {
            let mode = mode_at(node);
            node = (*node).next;
            if (*mode).hdisplay as i32 != (*cmdline).xres
                || (*mode).vdisplay as i32 != (*cmdline).yres
            {
                continue;
            }
            if (*cmdline).refresh_specified
                && crate::drm_modes_upstream::drm_mode_vrefresh(mode) != (*cmdline).refresh
            {
                continue;
            }
            (*mode).r#type |= DRM_MODE_TYPE_USERDEF as u8;
            return 0;
        }
        let mode =
            crate::drm_modes_upstream::drm_mode_create_from_cmdline_mode((*connector).dev, cmdline);
        if mode.is_null() {
            return 0;
        }
        crate::drm_modes_upstream::drm_mode_probed_add(connector, mode);
        1
    }
}

/// # Safety
///
/// `connector` must be a valid, live pointer to `DrmConnector`.
unsafe fn drm_helper_probe_get_modes(connector: *mut DrmConnector) -> i32 {
    // SAFETY: `connector` is valid per caller preconditions. If `helper_private` is non-null,
    // it points to a valid `DrmConnectorHelperFuncs` with an optional `get_modes` hook.
    let get_modes = unsafe { (*connector).helper_private.as_ref() }.and_then(|ops| ops.get_modes);
    // SAFETY: The caller retains the connector throughout the driver probe.
    get_modes.map_or(0, |get| unsafe { get(connector) }.max(0))
}

/// VESA DMT timings within the two fallback limits used by connector probing
/// (1024x768 or 640x480, at most 61 Hz). Native output modes take precedence.
///
/// # Safety
/// The caller holds the live connector's mode list lock.
unsafe fn add_fallback_modes(connector: *mut DrmConnector, max_width: u16, max_height: u16) -> i32 {
    use crate::drm_modes_upstream::{drm_mode_create, drm_mode_probed_add, drm_mode_set_name};

    const POSITIVE: u32 = DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC;
    const NEGATIVE: u32 = DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC;
    // Pixel clock in kHz, horizontal and vertical active/sync start/sync end/total, polarity.
    let timings = [
        (25175, [640, 656, 752, 800], [480, 490, 492, 525], NEGATIVE),
        (36000, [800, 824, 896, 1024], [600, 601, 603, 625], POSITIVE),
        (40000, [800, 840, 968, 1056], [600, 601, 605, 628], POSITIVE),
        (33750, [848, 864, 976, 1088], [480, 486, 494, 517], POSITIVE),
        (
            65000,
            [1024, 1048, 1184, 1344],
            [768, 771, 777, 806],
            NEGATIVE,
        ),
    ];
    let mut count = 0;
    for (clock, horizontal, vertical, flags) in timings {
        if horizontal[0] > max_width || vertical[0] > max_height {
            continue;
        }
        // SAFETY: The device is live and the new mode is exclusively owned
        // until it is linked into the connector's list below.
        let Some(mode) = (unsafe { drm_mode_create((*connector).dev).as_mut() }) else {
            continue;
        };
        mode.r#type = DRM_MODE_TYPE_DRIVER as u8;
        mode.status = MODE_OK;
        mode.clock = clock;
        [mode.hdisplay, mode.hsync_start, mode.hsync_end, mode.htotal] = horizontal;
        [mode.vdisplay, mode.vsync_start, mode.vsync_end, mode.vtotal] = vertical;
        mode.flags = flags;
        // SAFETY: The initialized mode transfers to the locked connector.
        unsafe {
            drm_mode_set_name(mode);
            drm_mode_probed_add(connector, mode);
        }
        count += 1;
    }
    count
}

/// # Safety
///
/// - `connector` must be a valid, live pointer to `DrmConnector` associated with a valid `dev`.
/// - If `ctx` is non-null, it must be an initialized `DrmModesetAcquireCtx`.
/// - `connector->modes` list must be protected against concurrent modification.
unsafe fn __drm_helper_update_and_validate(
    connector: *mut DrmConnector,
    max_x: u32,
    max_y: u32,
    ctx: *mut DrmModesetAcquireCtx,
) -> i32 {
    // SAFETY: `connector` and `(*connector).dev` are valid and live per caller preconditions.
    // Iterating `connector->modes` traverses intrusive nodes in valid `DrmDisplayMode` structs.
    // Driver and size validation helpers receive valid pointers to mode, device, and connector.
    unsafe {
        let dev = (*connector).dev;
        crate::drm_modes_upstream::drm_connector_list_update(connector);
        let mut allowed_flags = 0;
        if (*connector).interlace_allowed {
            allowed_flags |= DRM_MODE_FLAG_INTERLACE;
        }
        if (*connector).doublescan_allowed {
            allowed_flags |= DRM_MODE_FLAG_DBLSCAN;
        }
        if (*connector).stereo_allowed {
            allowed_flags |= DRM_MODE_FLAG_3D_MASK;
        }
        let head = core::ptr::addr_of_mut!((*connector).modes);
        let mut node = (*head).next;
        while !core::ptr::eq(node, head) {
            let mode = mode_at(node);
            node = (*node).next;
            if (*mode).status != MODE_OK {
                continue;
            }
            (*mode).status = crate::drm_modes_upstream::drm_mode_validate_driver(dev, mode);
            if (*mode).status != MODE_OK {
                continue;
            }
            (*mode).status =
                crate::drm_modes_upstream::drm_mode_validate_size(mode, max_x as i32, max_y as i32);
            if (*mode).status != MODE_OK {
                continue;
            }
            (*mode).status = drm_mode_validate_flag(mode, allowed_flags);
            if (*mode).status != MODE_OK {
                continue;
            }
            let ret = drm_mode_validate_pipeline(
                mode,
                connector,
                ctx,
                core::ptr::addr_of_mut!((*mode).status),
            );
            if ret != 0 {
                if ret == -EDEADLK {
                    return ret;
                }
                (*mode).status = MODE_ERROR;
            }
        }
    }
    0
}

// upstream: drm_probe_helper.c drm_helper_probe_single_connector_modes()
/// # Safety
///
/// - If non-null, `connector` must point to a valid, live `DrmConnector` associated with a valid `DrmDevice`.
/// - Modeset locks protecting connector modes and configuration must be acquired or coordinated as expected.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_helper_probe_single_connector_modes(
    connector: *mut DrmConnector,
    max_x: u32,
    max_y: u32,
) -> i32 {
    // SAFETY: `connector` is verified non-null by the first check, so reading `dev` is sound.
    if connector.is_null() || unsafe { (*connector).dev.is_null() } {
        return 0;
    }
    // SAFETY: `connector` was verified non-null above, so reading its `dev` pointer is sound.
    let dev = unsafe { (*connector).dev };
    // SAFETY: `DrmModesetAcquireCtx` is a plain C-compatible struct zero-initialized before acquisition.
    let mut ctx: DrmModesetAcquireCtx = unsafe { core::mem::zeroed() };
    // SAFETY: `ctx` points to the local stack-allocated acquire context; flags are 0.
    unsafe { crate::drm_modeset_lock_upstream::drm_modeset_acquire_init(&mut ctx, 0) };

    let result = loop {
        // SAFETY: `dev` is valid, so `connection_mutex` is a live modeset lock. `ctx` is our initialized context.
        let lock_ret = unsafe {
            crate::drm_modeset_lock_upstream::drm_modeset_lock(
                core::ptr::addr_of_mut!((*dev).mode_config.connection_mutex),
                &mut ctx,
            )
        };
        if lock_ret == -EDEADLK {
            // SAFETY: `ctx` encountered deadlock while locking `connection_mutex` and must back off.
            unsafe { crate::drm_modeset_lock_upstream::drm_modeset_backoff(&mut ctx) };
            continue;
        }
        if lock_ret != 0 {
            break 0;
        }

        // SAFETY: `connector->modes` is an intrusive list; nodes are embedded in live `DrmDisplayMode` structs.
        unsafe {
            let head = core::ptr::addr_of_mut!((*connector).modes);
            let mut node = (*head).next;
            while !core::ptr::eq(node, head) {
                (*mode_at(node)).status = MODE_STALE;
                node = (*node).next;
            }
        }
        // SAFETY: `connector` is valid and live, so reading `force` is sound.
        let status = if unsafe { (*connector).force != DRM_FORCE_UNSPECIFIED } {
            // SAFETY: `connector` is valid and live, so reading `force` is sound.
            let forced = unsafe { (*connector).force };
            let new_status = if forced == DRM_FORCE_ON || forced == DRM_FORCE_ON_DIGITAL {
                CONNECTOR_STATUS_CONNECTED
            } else {
                CONNECTOR_STATUS_DISCONNECTED
            };
            // SAFETY: `connector` is valid and live; `funcs->force` if non-null is a valid callback.
            unsafe {
                (*connector).status = new_status;
                let funcs = (*connector).funcs;
                if !funcs.is_null()
                    && let Some(force) = (*funcs).force
                {
                    force(connector);
                }
            }
            new_status as i32
        } else {
            // SAFETY: `connector` is valid and live; `ctx` is our active modeset acquire context.
            unsafe { drm_helper_probe_detect(connector, &mut ctx, true) }
        };
        if status == -EDEADLK {
            // SAFETY: `ctx` encountered deadlock during probe detect and must back off.
            unsafe { crate::drm_modeset_lock_upstream::drm_modeset_backoff(&mut ctx) };
            continue;
        }
        let status = if status < 0 {
            CONNECTOR_STATUS_UNKNOWN as i32
        } else {
            status
        };
        // SAFETY: `connector` is valid and live, so writing `status` is sound.
        unsafe { (*connector).status = status as u32 };

        if status as u32 == CONNECTOR_STATUS_DISCONNECTED {
            // SAFETY: `connector` and `dev` are valid and live; pruning modes operates on `connector->modes`.
            unsafe {
                crate::drm_modes_upstream::drm_mode_prune_invalid(
                    dev,
                    core::ptr::addr_of_mut!((*connector).modes),
                    false,
                );
            }
            break 0;
        }

        // SAFETY: `connector` is valid and live per caller preconditions.
        let mut count = unsafe { drm_helper_probe_get_modes(connector) };
        if count == 0
            && (status as u32 == CONNECTOR_STATUS_CONNECTED
                || status as u32 == CONNECTOR_STATUS_UNKNOWN)
        {
            // SAFETY: `connector` is valid and live per caller preconditions.
            count = unsafe { add_fallback_modes(connector, 1024, 768) };
            // SAFETY: `connector` is valid and live, so reading `connector_type` is sound.
            if unsafe { (*connector).connector_type as u32 == DRM_MODE_CONNECTOR_DISPLAYPORT } {
                // SAFETY: `connector` is valid and live.
                unsafe { crate::drm_modes_upstream::drm_set_preferred_mode(connector, 640, 480) };
            }
        }
        // SAFETY: `connector` is valid and live.
        count += unsafe { drm_helper_probe_add_cmdline_mode(connector) };
        if count != 0 {
            // SAFETY: `connector` is valid and live; `ctx` is our active modeset acquire context.
            let ret =
                unsafe { __drm_helper_update_and_validate(connector, max_x, max_y, &mut ctx) };
            if ret == -EDEADLK {
                // SAFETY: `ctx` encountered deadlock during validation and must back off.
                unsafe { crate::drm_modeset_lock_upstream::drm_modeset_backoff(&mut ctx) };
                continue;
            }
        }
        // SAFETY: `dev` and `connector` are valid and live; `connector->modes` is a valid list.
        unsafe {
            crate::drm_modes_upstream::drm_mode_prune_invalid(
                dev,
                core::ptr::addr_of_mut!((*connector).modes),
                true,
            );
        }
        // SAFETY: `connector` is valid and live, so accessing `modes` is sound.
        if unsafe { drm_kapi::list::list_empty(&(*connector).modes) }
            // SAFETY: `connector` is valid and live, so reading `connector_type` is sound.
            && unsafe { (*connector).connector_type as u32 == DRM_MODE_CONNECTOR_DISPLAYPORT }
        {
            // SAFETY: `connector` is valid and live.
            count = unsafe { add_fallback_modes(connector, 640, 480) };
            // SAFETY: `connector` is valid and live; `ctx` is our active acquire context.
            let ret =
                unsafe { __drm_helper_update_and_validate(connector, max_x, max_y, &mut ctx) };
            if ret == -EDEADLK {
                // SAFETY: `ctx` encountered deadlock during validation and must back off.
                unsafe { crate::drm_modeset_lock_upstream::drm_modeset_backoff(&mut ctx) };
                continue;
            }
            // SAFETY: `dev` and `connector` are valid and live.
            unsafe {
                crate::drm_modes_upstream::drm_mode_prune_invalid(
                    dev,
                    core::ptr::addr_of_mut!((*connector).modes),
                    true,
                );
            }
        }
        break count;
    };

    // SAFETY: `ctx` was initialized above and must drop all held locks and finalize before exit.
    // `connector->modes` list is sorted and its modes updated with valid CRTC info.
    unsafe {
        crate::drm_modeset_lock_upstream::drm_modeset_drop_locks(&mut ctx);
        crate::drm_modeset_lock_upstream::drm_modeset_acquire_fini(&mut ctx);
        if drm_kapi::list::list_empty(&(*connector).modes) {
            return 0;
        }
        crate::drm_modes_upstream::drm_mode_sort(core::ptr::addr_of_mut!((*connector).modes));
        let head = core::ptr::addr_of_mut!((*connector).modes);
        let mut node = (*head).next;
        while !core::ptr::eq(node, head) {
            let mode = mode_at(node);
            crate::drm_modes_upstream::drm_mode_set_crtcinfo(
                mode,
                crate::drm_modes_upstream::CRTC_INTERLACE_HALVE_V as i32,
            );
            node = (*node).next;
        }
    }
    result
}
