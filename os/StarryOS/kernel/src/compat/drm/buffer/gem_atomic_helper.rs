// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors.
//! Atomic plane helpers for GEM-backed framebuffers.
//!
//! Gather explicit and implicit fences before scanout.

use core::ptr::null_mut;

use crate::compat::drm::{
    buffer::{framebuffer_types::DrmFramebuffer, gem_framebuffer_helper::drm_gem_fb_get_obj},
    display::plane_types::{DrmPlane, DrmPlaneState},
    runtime::{
        config::{EINVAL, ENOMEM},
        types::DmaFence,
    },
    sync::{
        dma_fence::{dma_fence_get, dma_fence_put},
        dma_fence_chain::{dma_fence_chain_alloc, dma_fence_chain_init},
    },
};

/// Reservation usage that covers every fence on the object (used when the
/// plane already carries an explicit fence and only kernel work must finish).
pub const DMA_RESV_USAGE_KERNEL: i32 = 0;
/// Reservation usage that covers only writers (implicit sync default).
pub const DMA_RESV_USAGE_WRITE: i32 = 1;

/// Number of planes in the framebuffer's format, or 0 when no format is set.
///
/// # Safety
/// `fb` must point at a valid framebuffer.
unsafe fn format_plane_count(fb: *mut DrmFramebuffer) -> usize {
    // SAFETY: `fb` is valid per the caller contract.
    let format = unsafe { (*fb).format };
    if format.is_null() {
        return 0;
    }
    // SAFETY: a non-null format pointer refers to a live format description.
    unsafe { (*format).plane_count() }
}

/// Folds the implicit fences of every plane's GEM object into `acc`.
///
/// The function takes ownership of `acc` (which may be null) and returns the
/// combined fence owned by the caller. A chain node is created whenever two
/// fences need to be combined. On failure, every reference is dropped and the
/// error is returned.
///
/// # Safety
/// `fb` must be a valid framebuffer whose planes reference live reservation
/// objects, and `acc` must be null or an owned fence reference.
unsafe fn merge_implicit_fences(
    fb: *mut DrmFramebuffer,
    usage: i32,
    mut acc: *mut DmaFence,
) -> Result<*mut DmaFence, i32> {
    // SAFETY: `fb` is valid per the caller contract; every plane object is checked before use, and each fence reference is either kept or released exactly once.
    unsafe {
        for plane in 0..format_plane_count(fb) {
            let obj = drm_gem_fb_get_obj(fb, plane as u32);
            if obj.is_null() {
                dma_fence_put_if_set(acc);
                return Err(-EINVAL);
            }

            let incoming = match (*obj)
                .resv
                .as_ref()
                .ok_or(-EINVAL)
                .and_then(|reservation| reservation.singleton(usage as u32))
            {
                Ok(fence) => fence,
                Err(error) => {
                    dma_fence_put_if_set(acc);
                    return Err(error);
                }
            };
            if incoming.is_null() {
                continue;
            }
            if acc.is_null() {
                acc = incoming;
                continue;
            }

            let chain = dma_fence_chain_alloc();
            if chain.is_null() {
                dma_fence_put(incoming);
                dma_fence_put(acc);
                return Err(-ENOMEM);
            }
            // The chain takes over both references, so `acc` is not dropped here.
            dma_fence_chain_init(chain, acc, incoming, 1);
            acc = &mut (*chain).base;
        }
    }
    Ok(acc)
}

/// Drops a fence reference when one is held.
///
/// # Safety
/// A non-null `fence` must be an owned reference.
unsafe fn dma_fence_put_if_set(fence: *mut DmaFence) {
    if !fence.is_null() {
        // SAFETY: the caller guarantees `fence` is an owned reference.
        unsafe { dma_fence_put(fence) };
    }
}

/// Prepares a plane's framebuffer for scan-out by collecting its implicit
/// fences into the plane state.
///
/// If the state has no framebuffer this is a no-op. If it has an explicit fence
/// the kernel-usage fences are added to it; otherwise the writer fences are
/// collected. On success the combined fence replaces the state's previous one.
///
/// # Safety
/// `state` must be a valid plane state. Its framebuffer, when set, must be a
/// valid GEM-backed framebuffer.

pub unsafe extern "C" fn drm_gem_plane_helper_prepare_fb(
    _plane: *mut DrmPlane,
    state: *mut DrmPlaneState,
) -> i32 {
    // SAFETY: `state` is valid per the caller contract; the framebuffer is checked for null before it is used.
    unsafe {
        let fb = (*state).fb;
        let explicit = (*state).fence;
        let held = if explicit.is_null() {
            null_mut()
        } else {
            dma_fence_get(explicit)
        };

        if fb.is_null() {
            dma_fence_put_if_set(held);
            return 0;
        }

        let usage = if held.is_null() {
            DMA_RESV_USAGE_WRITE
        } else {
            DMA_RESV_USAGE_KERNEL
        };

        match merge_implicit_fences(fb, usage, held) {
            Err(err) => err,
            Ok(combined) => {
                dma_fence_put_if_set((*state).fence);
                (*state).fence = combined;
                0
            }
        }
    }
}
