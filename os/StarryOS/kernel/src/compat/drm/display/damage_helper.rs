// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Port of Linux `drivers/gpu/drm/drm_damage_helper.c`.
//!
//! Plane damage-clip handling: the FB_DIRTY ioctl helper, the damage
//! iterator used by drivers, and the merged-damage rectangle. Functions are
//! named and ordered as in the C file.

// The Linux ports state the invariant of each C-ABI call once in the module
// header, as the GT ports do; per-block SAFETY prose is not repeated.

use core::{
    ffi::c_void,
    mem::{offset_of, size_of, zeroed},
};

use linux_drm_uapi::{
    uapi_drm_consts::DRM_MODE_FB_DIRTY_ANNOTATE_COPY, uapi_drm_mode_types::DrmModeRect,
    uapi_drm_types::DrmClipRect,
};

use crate::compat::drm::{
    buffer::framebuffer_types::DrmFramebuffer,
    display::{
        atomic::{
            drm_atomic_commit_clear, drm_atomic_crtc_needs_modeset, drm_atomic_get_new_crtc_state,
            drm_atomic_get_plane_state,
        },
        atomic_types::DrmAtomicCommit,
        modeset_lock::{
            drm_modeset_acquire_fini, drm_modeset_acquire_init, drm_modeset_backoff,
            drm_modeset_drop_locks, drm_modeset_lock, drm_modeset_unlock,
        },
        modeset_lock_types::DrmModesetAcquireCtx,
        plane_types::{DrmPlane, DrmPlaneState},
        property::{drm_property_blob_put, drm_property_create_blob, drm_property_replace_blob},
        property_types::DrmPropertyBlob,
        rect::drm_rect_intersect,
        rect_types::DrmRect,
    },
    runtime::{
        config::{EDEADLK, ENOMEM, GFP_KERNEL, is_err, ptr_err},
        types::ListHead,
    },
    session::{device_types::DrmDevice, file_types::DrmFile},
};

/// `DRM_MODESET_ACQUIRE_INTERRUPTIBLE` (include/drm/drm_modeset_lock.h).
const DRM_MODESET_ACQUIRE_INTERRUPTIBLE: u32 = 1 << 0;

// upstream: drm_damage_helper.c convert_clip_rect_to_rect()
/// # Safety
/// `src` must point to an array of at least `num_clips * src_inc` readable `DrmClipRect` elements.
/// `dest` must point to a writable buffer of at least `num_clips` `DrmModeRect` elements.
/// `src` and `dest` must not overlap.
unsafe fn convert_clip_rect_to_rect(
    src: *const DrmClipRect,
    dest: *mut DrmModeRect,
    mut num_clips: u32,
    src_inc: u32,
) {
    // SAFETY: Caller guarantees `src` has at least `num_clips * src_inc` initialized elements
    // and `dest` has at least `num_clips` writable elements without overlapping.
    unsafe {
        let mut src = src;
        let mut dest = dest;
        while num_clips > 0 {
            (*dest).x1 = (*src).x1 as i32;
            (*dest).y1 = (*src).y1 as i32;
            (*dest).x2 = (*src).x2 as i32;
            (*dest).y2 = (*src).y2 as i32;
            src = src.add(src_inc as usize);
            dest = dest.add(1);
            num_clips -= 1;
        }
    }
}

/// Drops the damage clips of planes whose CRTC is doing a full modeset.
// upstream: drm_damage_helper.c drm_atomic_helper_check_plane_damage()
/// # Safety
/// `state` must point to a live `DrmAtomicCommit`. `plane_state` must be non-null,
/// properly aligned, and point to a live, writable `DrmPlaneState`.
pub unsafe fn drm_atomic_helper_check_plane_damage(
    state: *mut DrmAtomicCommit,
    plane_state: *mut DrmPlaneState,
) {
    // SAFETY: `plane_state` is a live, aligned pointer to `DrmPlaneState`.
    // If `crtc` is non-null, `drm_atomic_get_new_crtc_state` accesses the new state within `state`.
    // When a full modeset is required, `drm_property_blob_put` drops the reference to the old damage blob
    // and clears `fb_damage_clips` safely without concurrent mutations.
    unsafe {
        if !(*plane_state).crtc.is_null() {
            let crtc_state = drm_atomic_get_new_crtc_state(state, (*plane_state).crtc);
            if crate::compat::drm::runtime::assert::warn_on(crtc_state.is_null()) {
                return;
            }

            if drm_atomic_crtc_needs_modeset(crtc_state) {
                drm_property_blob_put((*plane_state).fb_damage_clips);
                (*plane_state).fb_damage_clips = core::ptr::null_mut();
            }
        }
    }
}

/// Iterates the planes of `dev` in `mode_config.plane_list` order.
// upstream: include/drm/drm_plane.h drm_for_each_plane()
/// # Safety
/// `dev` must be non-null, aligned, and point to a live `DrmDevice` whose `mode_config.plane_list`
/// is an initialized circular linked list containing planes embedded at `offset_of!(DrmPlane, head)`.
unsafe fn drm_for_each_plane(dev: *mut DrmDevice, mut f: impl FnMut(*mut DrmPlane) -> bool) {
    // SAFETY: `dev` is valid and live. `mode_config.plane_list` is traversed as a circular list.
    // Each entry is offset by `offset_of!(DrmPlane, head)` to recover the enclosing `DrmPlane`.
    unsafe {
        let head: *mut ListHead = core::ptr::addr_of_mut!((*dev).mode_config.plane_list);
        let mut cur = (*head).next;
        while cur != head {
            let plane = (cur as *mut u8).sub(offset_of!(DrmPlane, head)) as *mut DrmPlane;
            if !f(plane) {
                break;
            }
            cur = (*cur).next;
        }
    }
}

/// Handles the DIRTYFB ioctl and internal defio flushes: attaches the given
/// clip rectangles as FB_DAMAGE_CLIPS to every plane showing `fb`.
// upstream: drm_damage_helper.c drm_atomic_helper_dirtyfb()
/// # Safety
/// `fb` must be non-null, properly aligned, and point to a live `DrmFramebuffer`.
/// `file_priv`, if non-null, must point to a live `DrmFile` associated with the calling process.
/// `clips`, if non-null, must point to an array of at least `num_clips` valid `DrmClipRect` elements.
pub unsafe fn drm_atomic_helper_dirtyfb(
    fb: *mut DrmFramebuffer,
    file_priv: *mut DrmFile,
    flags: u32,
    _color: u32,
    clips: *mut DrmClipRect,
    mut num_clips: u32,
) -> i32 {
    // SAFETY: `fb` is a live, aligned `DrmFramebuffer`. Modeset acquire context is allocated
    // on the stack and initialized. Atomic commit state is allocated for `(*fb).dev`.
    // If clips are provided, memory is allocated via `kzalloc`, converted, and packaged into a blob.
    // Plane locks are acquired under modeset acquire context and backoff on deadlock is handled.
    // Cleanup properly frees the blob, allocated rects, and commit state, and drops acquire locks.
    unsafe {
        let mut ctx: DrmModesetAcquireCtx = zeroed();
        let ctx_ptr: *mut DrmModesetAcquireCtx = &mut ctx;
        let mut damage: *mut DrmPropertyBlob = core::ptr::null_mut();
        let mut rects: *mut DrmModeRect = core::ptr::null_mut();
        let mut ret: i32 = 0;

        // When called from ioctl, we are interruptible, but not when called
        // internally (ie. defio worker).
        drm_modeset_acquire_init(
            ctx_ptr,
            if !file_priv.is_null() {
                DRM_MODESET_ACQUIRE_INTERRUPTIBLE
            } else {
                0
            },
        );

        let Some(owner) = crate::compat::drm::display::commit::Commit::new((*fb).dev) else {
            ret = -ENOMEM;
            // goto out_drop_locks
            drm_modeset_drop_locks(ctx_ptr);
            drm_modeset_acquire_fini(ctx_ptr);
            return ret;
        };
        let state = owner.as_ptr();

        (*state).acquire_ctx = ctx_ptr;

        // Preparation before the retry loop; a failure here is `goto out`.
        let mut prep_ok = true;
        if !clips.is_null() {
            let mut inc: u32 = 1;
            if (flags & DRM_MODE_FB_DIRTY_ANNOTATE_COPY) != 0 {
                inc = 2;
                num_clips /= 2;
            }

            // kzalloc_objs(*rects, num_clips) == kcalloc(num_clips, sizeof(*rects), GFP_KERNEL)
            rects = match (num_clips as usize).checked_mul(size_of::<DrmModeRect>()) {
                Some(bytes) => crate::compat::drm::runtime::memory::kzalloc(bytes, GFP_KERNEL)
                    as *mut DrmModeRect,
                None => core::ptr::null_mut(),
            };
            if rects.is_null() {
                ret = -ENOMEM;
                prep_ok = false;
            } else {
                convert_clip_rect_to_rect(clips, rects, num_clips, inc);
                damage = drm_property_create_blob(
                    (*fb).dev,
                    num_clips as usize * size_of::<DrmModeRect>(),
                    rects as *const c_void,
                );
                if is_err(damage) {
                    ret = ptr_err(damage);
                    damage = core::ptr::null_mut();
                    prep_ok = false;
                }
            }
        }

        if prep_ok {
            // retry:
            loop {
                let mut loop_ret: i32 = 0;
                let mut lock_failed = false;
                drm_for_each_plane((*fb).dev, |plane| {
                    loop_ret = drm_modeset_lock(
                        core::ptr::addr_of_mut!((*plane).mutex),
                        (*state).acquire_ctx,
                    );
                    if loop_ret != 0 {
                        lock_failed = true;
                        return false; // goto out
                    }

                    if (*(*plane).state).fb != fb {
                        drm_modeset_unlock(core::ptr::addr_of_mut!((*plane).mutex));
                        return true; // continue
                    }

                    let plane_state = drm_atomic_get_plane_state(state, plane);
                    if is_err(plane_state) {
                        loop_ret = ptr_err(plane_state);
                        lock_failed = true;
                        return false; // goto out
                    }

                    drm_property_replace_blob(
                        core::ptr::addr_of_mut!((*plane_state).fb_damage_clips),
                        damage,
                    );
                    true
                });

                ret = if lock_failed {
                    loop_ret
                } else {
                    owner.submit(false)
                };

                // out:
                if ret == -EDEADLK {
                    drm_atomic_commit_clear(state);
                    ret = drm_modeset_backoff(ctx_ptr);
                    if ret == 0 {
                        continue;
                    }
                }
                break;
            }
        }

        // out:
        drm_property_blob_put(damage);
        crate::compat::drm::runtime::memory::kfree(rects);
        drop(owner);

        // out_drop_locks:
        drm_modeset_drop_locks(ctx_ptr);
        drm_modeset_acquire_fini(ctx_ptr);
        ret
    }
}
