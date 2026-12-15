// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Port of Linux `drivers/gpu/drm/drm_ioctl.c`.
//!
//! Permission checks and device capabilities.

use core::ffi::c_void;

use drm_kapi::{
    config::{CAP_SYS_ADMIN, EFAULT, EINVAL},
    kernel_services::capable,
    mutex::{mutex_lock, mutex_unlock},
    usercopy::copy_to_user,
};

use crate::{
    drm_auth_upstream::drm_is_current_master,
    drm_device_types::DrmDevice,
    drm_file_types::DrmFile,
    drm_ioctl_types::{DRM_AUTH, DRM_MASTER, DRM_RENDER_ALLOW, DRM_ROOT_ONLY},
    uapi_drm_types::{DrmSetVersion, DrmUnique},
};

const EACCES: i32 = 13;
pub const DRIVER_SYNCOBJ: u32 = 1 << 5;
pub const DRIVER_SYNCOBJ_TIMELINE: u32 = 1 << 6;

// upstream: drivers/gpu/drm/drm_ioctl.c drm_getunique()
#[unsafe(no_mangle)]
/// # Safety
///
/// - If `dev`, `data`, or `file_priv` is null, returns `-EINVAL`.
/// - If non-null, `dev` must point to an initialized, live `DrmDevice` with an initialized `master_mutex`.
/// - If non-null, `data` must point to an aligned, writable `DrmUnique` struct; if `(*u).unique` is
///   non-null, it must point to user memory of at least `(*u).unique_len` bytes.
/// - If non-null, `file_priv` must point to a live `DrmFile` whose `master` field (if non-null)
///   points to a valid `DrmMaster`.
pub unsafe extern "C" fn drm_getunique(
    dev: *mut DrmDevice,
    data: *mut c_void,
    file_priv: *mut DrmFile,
) -> i32 {
    let u = data.cast::<DrmUnique>();
    if dev.is_null() || data.is_null() || file_priv.is_null() {
        return -EINVAL;
    }
    // SAFETY: `dev`, `data`, and `file_priv` are verified non-null above.
    // - Locking `(*dev).master_mutex` serializes concurrent reads and modifications of `(*file_priv).master`.
    // - If `master` is non-null, its `unique` buffer of `unique_len` bytes remains valid while holding `master_mutex`.
    // - `copy_to_user` copies up to `master_len` bytes into the user buffer `(*u).unique`.
    // - `(*u).unique_len` is written safely through the aligned, writable `DrmUnique` pointer `u`.
    unsafe {
        mutex_lock(core::ptr::addr_of_mut!((*dev).master_mutex));
        let master = (*file_priv).master;
        if master.is_null() {
            mutex_unlock(core::ptr::addr_of_mut!((*dev).master_mutex));
            return -EINVAL;
        }
        let master_len = (*master).unique_len as usize;
        if (*u).unique_len >= master_len
            && !(*master).unique.is_null()
            && !(*u).unique.is_null()
            && copy_to_user((*u).unique.cast(), (*master).unique.cast(), master_len) != 0
        {
            mutex_unlock(core::ptr::addr_of_mut!((*dev).master_mutex));
            return -EFAULT;
        }
        (*u).unique_len = master_len;
        mutex_unlock(core::ptr::addr_of_mut!((*dev).master_mutex));
        0
    }
}

// upstream: drivers/gpu/drm/drm_ioctl.c drm_setversion()
#[unsafe(no_mangle)]
/// # Safety
///
/// - If `dev` or `data` is null, returns `-EINVAL`.
/// - If non-null, `dev` must point to an initialized, live `DrmDevice` containing `master_mutex`.
/// - If non-null, `data` must point to an aligned, readable and writable `DrmSetVersion` struct.
/// - `_file_priv` is unused and may be any pointer or null.
pub unsafe extern "C" fn drm_setversion(
    dev: *mut DrmDevice,
    data: *mut c_void,
    _file_priv: *mut DrmFile,
) -> i32 {
    let sv = data.cast::<DrmSetVersion>();
    if dev.is_null() || data.is_null() {
        return -EINVAL;
    }
    // SAFETY: `dev` and `data` were checked non-null above.
    // - `sv` points to an aligned `DrmSetVersion` struct valid for reading and writing version fields.
    // - `mutex_lock` / `mutex_unlock` operate on the initialized `(*dev).master_mutex`.
    // - `(*dev).driver` is read while holding `master_mutex`, accessing static driver fields.
    unsafe {
        mutex_lock(core::ptr::addr_of_mut!((*dev).master_mutex));
        let mut ret = 0;
        if (*sv).drm_di_major != -1
            && ((*sv).drm_di_major != 1 || (*sv).drm_di_minor < 0 || (*sv).drm_di_minor > 4)
        {
            ret = -EINVAL;
        }
        (*sv).drm_di_major = 1;
        (*sv).drm_di_minor = 4;
        if let Some(driver) = (*dev).driver.as_ref() {
            (*sv).drm_dd_major = driver.major;
            (*sv).drm_dd_minor = driver.minor;
        }
        mutex_unlock(core::ptr::addr_of_mut!((*dev).master_mutex));
        ret
    }
}

// upstream: drivers/gpu/drm/drm_ioctl.c drm_ioctl_permit()
#[unsafe(no_mangle)]
/// # Safety
///
/// - If `file_priv` is null, returns `-EINVAL`.
/// - If non-null, `file_priv` must point to an initialized, live `DrmFile` with a valid, non-null
///   `minor` pointer to a `DrmMinor`.
pub unsafe extern "C" fn drm_ioctl_permit(flags: u32, file_priv: *mut DrmFile) -> i32 {
    if file_priv.is_null() {
        return -EINVAL;
    }
    // SAFETY: `file_priv` is verified non-null above.
    // - `(*file_priv).minor` is guaranteed non-null and valid for an open DRM file, allowing
    //   reading `(*(*file_priv).minor).r#type` to check for render nodes.
    // - `(*file_priv).authenticated.load(core::sync::atomic::Ordering::Relaxed)` is safely read from the live `file_priv`.
    // - `drm_is_current_master` queries the master state of `file_priv`.
    unsafe {
        if (flags & DRM_ROOT_ONLY != 0) && !capable(CAP_SYS_ADMIN) {
            return -EACCES;
        }
        let is_render = (*(*file_priv).minor).r#type == 2;
        if (flags & DRM_AUTH != 0)
            && !is_render
            && !(*file_priv)
                .authenticated
                .load(core::sync::atomic::Ordering::Relaxed)
        {
            return -EACCES;
        }
        if (flags & DRM_MASTER != 0) && !drm_is_current_master(file_priv) {
            return -EACCES;
        }
        if (flags & DRM_RENDER_ALLOW == 0) && is_render {
            return -EACCES;
        }
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        drm_drv_types::DrmDriver,
        drm_drv_upstream::{drm_dev_alloc, drm_dev_put},
        drm_file_upstream::{drm_file_alloc, drm_file_free},
    };

    #[test]
    fn client_name_replacement_validates_before_publishing() {
        use crate::drm_file_types::ClientName;
        crate::test_support::init_runtime();
        // SAFETY: The test owns the allocated file until the final release.
        unsafe {
            let driver: DrmDriver = core::mem::zeroed();
            let dev = drm_dev_alloc(&driver, core::ptr::null_mut());
            let file = drm_file_alloc((*dev).primary);
            let name = &(*file).client_name;
            let full = [b'a'; ClientName::CAPACITY];
            assert!(name.replace(&full));
            for bad in [
                &b"bad name"[..],
                b"bad\nname",
                b"bad\0name",
                &[b'a'; ClientName::CAPACITY + 1],
            ] {
                assert!(!name.replace(bad));
                assert_eq!(name.snapshot(), full);
            }
            assert!(name.replace(b""));
            assert_eq!(name.snapshot(), [0; ClientName::CAPACITY]);
            drm_file_free(file);
            drm_dev_put(dev);
        }
    }

    #[test]
    fn pending_signal_interrupts_input_fence_wait_without_signaling_it() {
        crate::test_support::init_runtime();
        let owner = crate::fence::FenceRef::software().unwrap();
        let fence = owner.as_ptr();
        crate::test_support::with_task_policy(false, true, || {
            // SAFETY: The test holds the fence reference until after both waits.
            unsafe {
                assert_eq!(
                    drm_kapi::dma_fence::dma_fence_wait_timeout(fence, true, 1),
                    -(drm_kapi::config::ERESTARTSYS as i64)
                );
                assert!(!drm_kapi::dma_fence::dma_fence_is_signaled(fence));
            }
        });
        // SAFETY: The test still retains its software fence; completion must
        // win over a zero timeout in both the wrapper and direct default op.
        unsafe {
            drm_kapi::dma_fence::dma_fence_signal(fence);
            assert_eq!(
                drm_kapi::dma_fence::dma_fence_wait_timeout(fence, false, 0),
                1
            );
            assert_eq!(
                drm_kapi::dma_fence::dma_fence_default_wait(fence, false, 0),
                1
            );
        }
    }

    #[test]
    fn test_ioctl_permit_flags() {
        crate::test_support::init_runtime();
        // SAFETY: Test allocates mock DrmDevice and DrmFile structures to test ioctl permit logic, then cleans them up.
        unsafe {
            let driver: DrmDriver = core::mem::zeroed();
            let dev = drm_dev_alloc(&driver, core::ptr::null_mut());
            assert!(!dev.is_null());

            let primary_file = drm_file_alloc((*dev).primary);
            assert!(!primary_file.is_null());
            assert_eq!(crate::drm_auth_upstream::drm_master_open(primary_file), 0);

            let render_file = drm_file_alloc((*dev).render);
            assert!(!render_file.is_null());

            // 1. DRM_ROOT_ONLY: without CAP_SYS_ADMIN provider, returns -EACCES
            assert_eq!(drm_ioctl_permit(DRM_ROOT_ONLY, primary_file), -EACCES);

            // 2. DRM_AUTH on primary file:
            (*primary_file)
                .authenticated
                .store(false, core::sync::atomic::Ordering::Relaxed);
            assert_eq!(drm_ioctl_permit(DRM_AUTH, primary_file), -EACCES);
            (*primary_file)
                .authenticated
                .store(true, core::sync::atomic::Ordering::Relaxed);
            assert_eq!(drm_ioctl_permit(DRM_AUTH, primary_file), 0);

            // 3. DRM_MASTER on primary file:
            // Since primary_file was first opened, it is master
            assert_eq!(drm_ioctl_permit(DRM_MASTER, primary_file), 0);
            (*primary_file)
                .is_master
                .store(false, core::sync::atomic::Ordering::Relaxed);
            assert_eq!(drm_ioctl_permit(DRM_MASTER, primary_file), -EACCES);

            // 4. Render node permissions:
            // Without DRM_RENDER_ALLOW -> -EACCES
            assert_eq!(drm_ioctl_permit(0, render_file), -EACCES);
            // With DRM_RENDER_ALLOW -> 0
            assert_eq!(drm_ioctl_permit(DRM_RENDER_ALLOW, render_file), 0);
            // With DRM_RENDER_ALLOW | DRM_AUTH -> bypasses AUTH check on render node
            (*render_file)
                .authenticated
                .store(false, core::sync::atomic::Ordering::Relaxed);
            assert_eq!(
                drm_ioctl_permit(DRM_RENDER_ALLOW | DRM_AUTH, render_file),
                0
            );

            drm_file_free(render_file);
            drm_file_free(primary_file);
            drm_dev_put(dev);
        }
    }
}
