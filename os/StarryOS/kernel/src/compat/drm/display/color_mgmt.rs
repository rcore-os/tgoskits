// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Serialized legacy gamma updates.

use alloc::vec::Vec;
use core::mem::size_of;

use crate::compat::drm::{
    display::{
        atomic::drm_atomic_get_crtc_state,
        mode_object::drm_mode_obj_find_prop_id,
        modeset_lock::{drm_modeset_lock, drm_modeset_unlock, with_modeset_lock_all},
        property::{build_blob, drm_property_blob_put, drm_property_replace_blob},
    },
    runtime::config::{EINVAL, ENODEV, ENOENT, ENOMEM},
};

/// `ENOSYS`.
const ENOSYS: i32 = 38;

use linux_drm_uapi::uapi_drm_mode_types::DrmColorLut;

use crate::compat::drm::{
    display::{crtc_types::DrmCrtc, modeset_lock_types::DrmModesetAcquireCtx},
    session::file::OpenFile,
};

// upstream: drm_color_mgmt.c drm_crtc_supports_legacy_gamma()
/// # Safety
/// `crtc` must be non-null and point to an initialized `DrmCrtc` associated with an initialized `DrmDevice`.
unsafe fn drm_crtc_supports_legacy_gamma(crtc: *mut DrmCrtc) -> bool {
    // SAFETY: `crtc`, `(*crtc).dev`, and `(*crtc).funcs` are guaranteed initialized and live per preconditions.
    // Reading mode_config properties and querying mode object properties via `drm_mode_obj_find_prop_id`
    // is safe and does not mutate shared state.
    unsafe {
        if (*crtc).gamma_size == 0 {
            return false;
        }
        if (*(*crtc).funcs).gamma_set.is_some() {
            return true;
        }
        let config = core::ptr::addr_of!((*(*crtc).dev).mode_config);
        let gamma_id = (*(*config).gamma_lut_property).base.id;
        let degamma_id = (*(*config).degamma_lut_property).base.id;

        !drm_mode_obj_find_prop_id(core::ptr::addr_of_mut!((*crtc).base), gamma_id).is_null()
            || !drm_mode_obj_find_prop_id(core::ptr::addr_of_mut!((*crtc).base), degamma_id)
                .is_null()
    }
}

// upstream: drm_color_mgmt.c drm_crtc_legacy_gamma_set()
/// # Safety
/// `crtc` must point to an initialized `DrmCrtc`. `red`, `green`, `blue` must each point to contiguous
/// readable buffers of at least `size` elements of `u16`. If `ctx` is non-null, it must be an active acquire context.
unsafe fn drm_crtc_legacy_gamma_set(
    crtc: *mut DrmCrtc,
    red: *mut u16,
    green: *mut u16,
    blue: *mut u16,
    size: u32,
    ctx: *mut DrmModesetAcquireCtx,
) -> i32 {
    // SAFETY: `crtc` is valid and live. If `gamma_set` hook is defined, delegating to it passes valid buffers.
    // Otherwise, `build_blob` allocates a new blob of `size * size_of::<DrmColorLut>()` bytes;
    // indexing `lut` up to `size` matches the allocated capacity and caller buffers `red`, `green`, `blue`.
    // Updating CRTC state and committing via `Commit::submit` follows the atomic state API; allocated
    // commit state and property blobs are cleaned up via the commit owner and `drm_property_blob_put`.
    unsafe {
        let dev = (*crtc).dev;
        let gamma_id = (*(*dev).mode_config.gamma_lut_property).base.id;
        let degamma_id = (*(*dev).mode_config.degamma_lut_property).base.id;
        let ret: i32;

        if let Some(gamma_set) = (*(*crtc).funcs).gamma_set {
            return gamma_set(crtc, red, green, blue, size, ctx);
        }

        let use_gamma_lut = if !drm_mode_obj_find_prop_id(
            core::ptr::addr_of_mut!((*crtc).base),
            gamma_id,
        )
        .is_null()
        {
            true
        } else if !drm_mode_obj_find_prop_id(core::ptr::addr_of_mut!((*crtc).base), degamma_id)
            .is_null()
        {
            false
        } else {
            return -ENODEV;
        };

        let Some(owner) = crate::compat::drm::display::commit::Commit::new(dev) else {
            return -ENOMEM;
        };
        let state = owner.as_ptr();

        let blob = match build_blob(dev, size_of::<DrmColorLut>() * size as usize, |bytes| {
            let lut = bytes.as_mut_ptr().cast::<DrmColorLut>();
            for i in 0..size as usize {
                (*lut.add(i)).red = *red.add(i);
                (*lut.add(i)).green = *green.add(i);
                (*lut.add(i)).blue = *blue.add(i);
            }
            Ok(())
        }) {
            Ok(blob) => blob,
            Err(error) => {
                drop(owner);
                return error;
            }
        };

        (*state).acquire_ctx = ctx;
        let crtc_state = drm_atomic_get_crtc_state(state, crtc);
        if crate::compat::drm::runtime::config::is_err(crtc_state) {
            ret = crate::compat::drm::runtime::config::ptr_err(crtc_state);
            drop(owner);
            drm_property_blob_put(blob);
            return ret;
        }

        // Set GAMMA_LUT and reset DEGAMMA_LUT and CTM.
        let mut replaced = drm_property_replace_blob(
            core::ptr::addr_of_mut!((*crtc_state).degamma_lut),
            if use_gamma_lut {
                core::ptr::null_mut()
            } else {
                blob
            },
        );
        replaced |= drm_property_replace_blob(
            core::ptr::addr_of_mut!((*crtc_state).ctm),
            core::ptr::null_mut(),
        );
        replaced |= drm_property_replace_blob(
            core::ptr::addr_of_mut!((*crtc_state).gamma_lut),
            if use_gamma_lut {
                blob
            } else {
                core::ptr::null_mut()
            },
        );
        if replaced {
            (*crtc_state)._bitfields_10[0] |= 1 << 5; // color_mgmt_changed
        }
        ret = owner.submit(false);

        // fail:
        drop(owner);
        drm_property_blob_put(blob);
        ret
    }
}

/// Legacy GAMMA_SET ioctl: copies the user's R/G/B ramps into the gamma store
/// and programs them.
impl OpenFile {
    fn gamma_crtc(&self, id: u32) -> Result<*mut DrmCrtc, i32> {
        let file = self.as_ptr();
        // SAFETY: The open file pins the device and its registered CRTCs.
        let crtc = unsafe {
            crate::compat::drm::display::crtc::drm_crtc_find((*(*file).minor).dev, file, id)
        };
        if crtc.is_null() {
            Err(-ENOENT)
        } else {
            Ok(crtc)
        }
    }

    /// Copy all channels under one CRTC lock. User output can fault after
    /// this snapshot without blocking other display operations.
    pub fn gamma(&self, id: u32, size: u32) -> Result<Vec<u16>, i32> {
        let crtc = self.gamma_crtc(id)?;
        // SAFETY: The session retains the CRTC. Its channel size and storage
        // are fixed during setup. Only the sample values change under lock.
        unsafe {
            let mut samples = gamma_buffer((*crtc).gamma_size, size)?;
            if !samples.is_empty() {
                let lock = &raw mut (*crtc).mutex;
                let error = drm_modeset_lock(lock, core::ptr::null_mut());
                if error != 0 {
                    return Err(error);
                }
                core::ptr::copy_nonoverlapping(
                    (*crtc).gamma_store,
                    samples.as_mut_ptr(),
                    samples.len(),
                );
                drm_modeset_unlock(lock);
            }
            Ok(samples)
        }
    }

    /// Check support before length and sample access, as in SETGAMMA.
    pub fn set_gamma(
        &self,
        id: u32,
        size: u32,
        read: impl FnOnce(&mut [u16]) -> Result<(), i32>,
    ) -> Result<(), i32> {
        let crtc = self.gamma_crtc(id)?;
        // SAFETY: The session retains the CRTC and fixed channel allocation.
        // A supported table has three nonempty, contiguous channels. Only
        // kernel-owned values are accessed during modeset retries.
        unsafe {
            if !drm_crtc_supports_legacy_gamma(crtc) {
                return Err(-ENOSYS);
            }
            let mut samples = gamma_buffer((*crtc).gamma_size, size)?;
            read(&mut samples)?;
            let error = with_modeset_lock_all((*crtc).dev, 0, |ctx| {
                let red = (*crtc).gamma_store;
                core::ptr::copy_nonoverlapping(samples.as_ptr(), red, samples.len());
                let green = red.add(size as usize);
                let blue = green.add(size as usize);
                drm_crtc_legacy_gamma_set(crtc, red, green, blue, size, ctx)
            });
            if error != 0 {
                return Err(error);
            }
            Ok(())
        }
    }
}

fn gamma_buffer(expected: u32, requested: u32) -> Result<Vec<u16>, i32> {
    if requested != expected {
        return Err(-EINVAL);
    }
    let count = (expected as usize).checked_mul(3).ok_or(-ENOMEM)?;
    let mut samples = Vec::new();
    samples.try_reserve_exact(count).map_err(|_| -ENOMEM)?;
    samples.resize(count, 0);
    Ok(samples)
}
