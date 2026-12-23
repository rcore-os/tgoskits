//! Decide which scanout updates an already validated transaction requires.

use crate::compat::drm::display::{
    atomic::{
        drm_atomic_crtc_needs_modeset, drm_atomic_get_new_crtc_state,
        drm_atomic_get_new_plane_state, drm_atomic_get_old_plane_state,
    },
    atomic_types::DrmAtomicCommit,
    crtc_types::DrmCrtc,
    plane_types::DrmPlane,
};

/// # Safety
/// The caller retains the checked transaction, its CRTC and primary plane.
pub(super) unsafe fn needs_primary_commit(
    state: *mut DrmAtomicCommit,
    crtc: *mut DrmCrtc,
    primary: *mut DrmPlane,
) -> bool {
    // SAFETY: The objects and the state's object arrays are retained by the
    // caller through this decision and subsequent hardware staging.
    unsafe {
        let crtc_state = drm_atomic_get_new_crtc_state(state, crtc);
        if !crtc_state.is_null() && drm_atomic_crtc_needs_modeset(crtc_state) {
            return true;
        }
        if !(*state).plane_requested((*primary).index) {
            return false;
        }
        let old = drm_atomic_get_old_plane_state(state, primary);
        let new = drm_atomic_get_new_plane_state(state, primary);
        old.as_ref().is_some_and(|plane| plane.crtc == crtc)
            || new.as_ref().is_some_and(|plane| plane.crtc == crtc)
    }
}

#[cfg(all(test, not(axtest)))]
mod tests;
