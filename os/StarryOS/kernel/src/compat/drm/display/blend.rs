// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Port of Linux `drivers/gpu/drm/drm_blend.c`.
//!
//! Source-faithful transcription of Linux 7.2.3. Property creation and
//! atomic state lookup are declared as C ABI references and resolved by the
//! other modules in this shared crate.

use core::ffi::c_char;

use linux_drm_uapi::uapi_drm_consts::*;

use crate::compat::drm::{
    display::{
        atomic::drm_atomic_get_plane_state,
        atomic_types::DrmAtomicCommit,
        crtc_types::{DrmCrtc, DrmCrtcState},
        mode_object::drm_object_attach_property,
        mode_object_types::DrmModeObject,
        plane_types::{DrmPlane, DrmPlaneState},
        property::{
            drm_property_add_enum, drm_property_create, drm_property_create_bitmask,
            drm_property_create_range, drm_property_destroy,
        },
        property_types::DrmPropEnumList,
    },
    runtime::{
        assert::warn_on,
        config::{EINVAL, ENOMEM, is_err, ptr_err},
    },
    session::device_types::DrmDevice,
};

// Name of a `char *name` field for log output.
fn cstr_name<'a>(name: *const c_char) -> &'a str {
    if name.is_null() {
        return "";
    }
    // SAFETY: `name` was checked non-null above and points to a null-terminated C string in valid memory.
    unsafe { core::ffi::CStr::from_ptr(name) }
        .to_str()
        .unwrap_or("")
}

// upstream: drm_crtc/drm_plane zpos_changed bit-field (bit 4 of the first byte)
#[inline]
fn crtc_state_zpos_changed_set(s: *mut DrmCrtcState, v: bool) {
    // SAFETY: `s` is a valid pointer to an initialized `DrmCrtcState` with valid bitfield array.
    unsafe {
        let b = &mut (*s)._bitfields_10[0];
        if v { *b |= 1 << 4 } else { *b &= !(1 << 4) }
    }
}

// upstream: drm_blend.c drm_atomic_commit_zpos_cmp()
// The C comparator returns `sa->zpos - sb->zpos` as int; zpos fits in the
// positive range for all valid planes, so the wrapping difference matches.
fn drm_atomic_commit_zpos_cmp(
    sa: *const DrmPlaneState,
    sb: *const DrmPlaneState,
) -> core::cmp::Ordering {
    // SAFETY: `sa` and `sb` are valid, aligned pointers to `DrmPlaneState` structures.
    let (sa, sb) = unsafe { (&*sa, &*sb) };
    if sa.zpos != sb.zpos {
        let d = (sa.zpos as i32).wrapping_sub(sb.zpos as i32);
        return d.cmp(&0);
    }
    // SAFETY: `sa->plane` and `sb->plane` point to valid `DrmPlane` structures with initialized `base.id`.
    let (ia, ib) = unsafe { ((*sa.plane).base.id, (*sb.plane).base.id) };
    (ia as i32).wrapping_sub(ib as i32).cmp(&0)
}

// upstream: drm_blend.c drm_atomic_helper_crtc_normalize_zpos()
/// # Safety
/// `crtc` must be a valid pointer to an initialized `DrmCrtc` with valid `dev`.
/// `crtc_state` must be a valid pointer to `DrmCrtcState` associated with a valid `state` commit.
unsafe fn drm_atomic_helper_crtc_normalize_zpos(
    crtc: *mut DrmCrtc,
    crtc_state: *mut DrmCrtcState,
) -> i32 {
    // SAFETY: `crtc_state` is a valid pointer to an initialized DrmCrtcState.
    let state = unsafe { (*crtc_state).state };
    // SAFETY: `crtc` is a valid pointer to an initialized DrmCrtc with initialized `dev`.
    let dev = unsafe { (*crtc).dev };
    // SAFETY: `dev` is valid with initialized `mode_config`.
    let total_planes = unsafe { (*dev).mode_config.num_total_plane };
    let mut ret = 0;

    log::debug!(
        // SAFETY: `crtc` is valid; reading `base.id` and `name` for diagnostic log.
        "[CRTC:{}:{}] calculating normalized zpos values",
        unsafe { (*crtc).base.id },
        cstr_name(unsafe { (*crtc).name })
    );

    // kmalloc_objs(*states, total_planes)
    let states = crate::compat::drm::runtime::memory::kmalloc(
        core::mem::size_of::<*mut DrmPlaneState>() * total_planes.max(0) as usize,
        crate::compat::drm::runtime::config::GFP_KERNEL,
    ) as *mut *mut DrmPlaneState;
    if states.is_null() {
        return -ENOMEM;
    }

    let mut n: usize = 0;
    // SAFETY: `crtc_state` is valid; reading initialized `plane_mask`.
    let plane_mask = unsafe { (*crtc_state).plane_mask };
    // drm_for_each_plane_mask(plane, dev, mask)
    // SAFETY: `dev->mode_config.plane_list` is an initialized circular list head.
    let head = unsafe { core::ptr::addr_of_mut!((*dev).mode_config.plane_list) };
    // SAFETY: `head` points to initialized ListHead; reading `next`.
    let mut link = unsafe { (*head).next };
    'planes: while link != head {
        // SAFETY: `link` points to `DrmPlane.head` embedded in a live DrmPlane.
        let plane = unsafe {
            link.cast::<u8>().sub(core::mem::offset_of!(DrmPlane, head)) as *mut DrmPlane
        };
        // SAFETY: `link` is a valid ListHead node in `plane_list`.
        link = unsafe { (*link).next };
        // SAFETY: `plane` is a valid DrmPlane with initialized `index`.
        if plane_mask & (1u32 << unsafe { (*plane).index }) == 0 {
            continue;
        }
        // SAFETY: `state` is a valid atomic commit and `plane` is a live plane on the device.
        let plane_state = unsafe { drm_atomic_get_plane_state(state, plane) };
        if is_err(plane_state) {
            ret = ptr_err(plane_state);
            break 'planes;
        }
        // SAFETY: `states` has capacity for `total_planes` entries and `n < total_planes`.
        unsafe { *states.add(n) = plane_state };
        n += 1;
        log::debug!(
            // SAFETY: `plane` and `plane_state` are valid pointers for diagnostic logging.
            "[PLANE:{}:{}] processing zpos value {}",
            unsafe { (*plane).base.id },
            cstr_name(unsafe { (*plane).name }),
            unsafe { (*plane_state).zpos }
        );
    }

    if ret == 0 {
        // sort(states, n, sizeof(*states), drm_atomic_commit_zpos_cmp, NULL)
        // SAFETY: `states` points to `n` contiguous initialized `*mut DrmPlaneState` pointers.
        let slice = unsafe { core::slice::from_raw_parts_mut(states, n) };
        slice.sort_by(|a, b| drm_atomic_commit_zpos_cmp(*a, *b));

        for i in 0..n {
            // SAFETY: `i < n` and `states` was populated with `n` elements.
            let st = unsafe { *states.add(i) };
            // SAFETY: `st` points to a valid DrmPlaneState with valid `plane` pointer.
            let plane = unsafe { (*st).plane };
            // SAFETY: `st` points to a mutable DrmPlaneState.
            unsafe { (*st).normalized_zpos = i as u32 };
            log::debug!(
                // SAFETY: `plane` is valid for diagnostic logging.
                "[PLANE:{}:{}] normalized zpos value {}",
                unsafe { (*plane).base.id },
                cstr_name(unsafe { (*plane).name }),
                i
            );
        }
        crtc_state_zpos_changed_set(crtc_state, true);
    }

    // SAFETY: `states` was allocated via `kmalloc` above and is freed on all exit paths.
    unsafe { crate::compat::drm::runtime::memory::kfree(states) };
    ret
}

// upstream: drm_blend.c drm_atomic_normalize_zpos()
/// # Safety
/// `state` must point to an initialized `DrmAtomicCommit` with valid `dev`.
/// `state->planes` must have at least `dev->mode_config.num_total_plane` entries, and
/// `state->crtcs` must have at least `dev->mode_config.num_crtc` entries.
/// Caller must hold the DRM modeset acquire locks for affected CRTCs and planes.
pub unsafe extern "C" fn drm_atomic_normalize_zpos(
    _dev: *mut DrmDevice,
    state: *mut DrmAtomicCommit,
) -> i32 {
    // SAFETY: The commit owns both slot arrays for the duration of validation.
    for entry in unsafe { &(*state).planes } {
        if entry.ptr.is_null() {
            continue;
        }
        let old_plane_state = entry.old_state;
        let new_plane_state = entry.new_state;
        // SAFETY: `new_plane_state` is a valid pointer to DrmPlaneState.
        let crtc = unsafe { (*new_plane_state).crtc };
        if crtc.is_null() {
            continue;
        }
        // SAFETY: `old_plane_state` and `new_plane_state` are valid pointers to DrmPlaneState.
        if unsafe { (*old_plane_state).zpos != (*new_plane_state).zpos } {
            // SAFETY: `state` and `crtc` are valid and `crtc->index` indexes into `state->crtcs`.
            let new_crtc_state = unsafe { drm_atomic_get_new_crtc_state_inline(state, crtc) };
            crtc_state_zpos_changed_set(new_crtc_state, true);
        }
    }

    // SAFETY: Normalization can add planes but cannot resize the CRTC array.
    for entry in unsafe { &(*state).crtcs } {
        if entry.ptr.is_null() {
            continue;
        }
        let crtc = entry.ptr;
        let old_crtc_state = entry.old_state;
        let new_crtc_state = entry.new_state;
        // SAFETY: `new_crtc_state` is a valid pointer to DrmCrtcState.
        let zpos_changed = unsafe { ((*new_crtc_state)._bitfields_10[0] >> 4) & 1 != 0 };
        // SAFETY: `old_crtc_state` and `new_crtc_state` are valid pointers to DrmCrtcState.
        if unsafe { (*old_crtc_state).plane_mask != (*new_crtc_state).plane_mask } || zpos_changed {
            // SAFETY: `crtc` and `new_crtc_state` are valid; normalizes zpos across its active planes.
            let ret = unsafe { drm_atomic_helper_crtc_normalize_zpos(crtc, new_crtc_state) };
            if ret != 0 {
                return ret;
            }
        }
    }

    0
}

// upstream: drm_atomic.h drm_atomic_get_new_crtc_state() (header inline,
// indexed by crtc->index)
/// # Safety
/// `state` must point to an active `DrmAtomicCommit` whose `crtcs` array contains at least
/// `crtc->index + 1` entries. `crtc` must be a valid pointer to `DrmCrtc`.
unsafe fn drm_atomic_get_new_crtc_state_inline(
    state: *mut DrmAtomicCommit,
    crtc: *mut DrmCrtc,
) -> *mut DrmCrtcState {
    // SAFETY: `crtc` is a valid pointer to DrmCrtc with valid `index`.
    let index = unsafe { (*crtc).index } as usize;
    // SAFETY: `state->crtcs` contains at least `index + 1` entries in atomic state commit.
    unsafe { (*(*state).crtcs.as_mut_ptr().add(index)).new_state }
}
