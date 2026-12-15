//! Driver ownership of atomic validation and primary scanout work.

use core::{mem::size_of, ptr};

use drm_kapi::{
    config::GFP_KERNEL,
    memory::{kfree, kzalloc},
};
use kdrm_core::{
    drm_atomic_helper_upstream::drm_atomic_helper_check,
    drm_atomic_types::DrmAtomicCommit,
    drm_atomic_upstream::{
        drm_atomic_commit_default_clear, drm_atomic_commit_default_release, drm_atomic_commit_init,
        drm_atomic_crtc_needs_modeset, drm_atomic_get_new_crtc_state,
        drm_atomic_get_new_plane_state, drm_atomic_get_old_plane_state,
    },
    drm_crtc_types::DrmCrtc,
    drm_device_types::DrmDevice,
    drm_plane_types::DrmPlane,
};

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum PrimaryIntent {
    Uncaptured,
    Preserve,
    Update,
}

/// Driver-owned extension: do not change the Linux-mirrored core records.
/// Core references retain this entire allocation through a NONBLOCK worker.
#[repr(C)]
struct AtomicState {
    base: DrmAtomicCommit,
    primary: PrimaryIntent,
    cursor_requested: bool,
}

const _: () = assert!(core::mem::offset_of!(AtomicState, base) == 0);

/// # Safety
/// `dev` must be a live device using this driver's atomic state hooks.
pub(crate) unsafe extern "C" fn allocate(dev: *mut DrmDevice) -> *mut DrmAtomicCommit {
    // The containing allocation keeps the core base prefix aligned and
    // remains exclusively owned until it is returned.
    let allocation = kzalloc(size_of::<AtomicState>(), GFP_KERNEL).cast::<AtomicState>();
    if allocation.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: The zeroed driver allocation owns the base prefix and its
    // transaction-local metadata before any reference is published.
    let state = unsafe {
        ptr::addr_of_mut!((*allocation).primary).write(PrimaryIntent::Uncaptured);
        ptr::addr_of_mut!((*allocation).base)
    };
    // SAFETY: `state` is an unaliased zeroed allocation and `dev` is retained.
    if unsafe { drm_atomic_commit_init(dev, state) } != 0 {
        // SAFETY: The initializer released its partial arrays on failure.
        unsafe { kfree(allocation) };
        return ptr::null_mut();
    }
    state
}

/// # Safety
/// `state` must be exclusively owned and allocated by `allocate`.
pub(crate) unsafe extern "C" fn clear(state: *mut DrmAtomicCommit) {
    // SAFETY: The core serializes clear with state mutation and final release.
    unsafe {
        drm_atomic_commit_default_clear(state);
        // A modeset backoff clears the request and then reuses this same
        // allocation; its next request must capture a fresh intent.
        (*state.cast::<AtomicState>()).primary = PrimaryIntent::Uncaptured;
    }
}

/// # Safety
/// `state` must have been allocated by `allocate` and cleared after its final
/// reference was released.
pub(crate) unsafe extern "C" fn free(state: *mut DrmAtomicCommit) {
    // SAFETY: The core has already cleared all object-state references. These
    // arrays and their containing allocation have a single release owner.
    unsafe {
        drm_atomic_commit_default_release(state);
        kfree(state);
    }
}

/// # Safety
/// All pointers must refer to live objects of this device in a serialized
/// atomic check. `state` must have been allocated by this driver's hooks.
pub(super) unsafe fn check(
    dev: *mut DrmDevice,
    state: *mut DrmAtomicCommit,
    primary: *mut DrmPlane,
    cursor: *mut DrmPlane,
) -> i32 {
    // SAFETY: This device's hooks allocated the base prefix. Core's modeset
    // locks serialize validation; no commit worker can observe it yet.
    unsafe {
        let driver_state = state.cast::<AtomicState>();
        if (*driver_state).primary == PrimaryIntent::Uncaptured {
            (*driver_state).cursor_requested =
                !drm_atomic_get_new_plane_state(state, cursor).is_null();
            (*driver_state).primary = if drm_atomic_get_new_plane_state(state, primary).is_null() {
                PrimaryIntent::Preserve
            } else {
                PrimaryIntent::Update
            };
        }
    }
    // Generic checks may add unchanged affected planes. Capture only once:
    // a repeated check must not turn that expansion into a primary request.
    // SAFETY: The caller retains the device, state and modeset locks.
    unsafe { drm_atomic_helper_check(dev, state) }
}

/// # Safety
/// All pointers must be non-null and belong to the same live DRM device.
/// `state` must have been allocated by this driver's hooks and validated by
/// `check`; core retains it and its object arrays through this decision.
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
        if (*state.cast::<AtomicState>()).primary != PrimaryIntent::Update {
            return false;
        }
        let old = drm_atomic_get_old_plane_state(state, primary);
        let new = drm_atomic_get_new_plane_state(state, primary);
        old.as_ref().is_some_and(|plane| plane.crtc == crtc)
            || new.as_ref().is_some_and(|plane| plane.crtc == crtc)
    }
}

/// # Safety
/// The driver allocated and checked this still-live atomic state.
pub(super) unsafe fn cursor_requested(state: *mut DrmAtomicCommit) -> bool {
    // SAFETY: The base prefix belongs to the checked driver state.
    unsafe { (*state.cast::<AtomicState>()).cursor_requested }
}

#[cfg(all(test, not(axtest)))]
mod tests;
