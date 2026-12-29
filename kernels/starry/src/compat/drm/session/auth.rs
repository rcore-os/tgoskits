// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Port of Linux `drivers/gpu/drm/drm_auth.c`.
//!
//! Master and authentication management for DRM devices. Implements master
//! creation/destruction, current-master checks, magic generation and authentication,
//! and the SET_MASTER / DROP_MASTER ioctls.

use alloc::boxed::Box;

use crate::compat::drm::{
    display::mode_object::{DRIVER_MODESET, drm_core_check_feature},
    runtime::{
        assert::warn_on,
        config::{EBUSY, EINVAL, ENOMEM},
        list::init_list_head,
        memory::{kref_init, kref_put},
        mutex::{mutex_lock, mutex_unlock},
        types::Kref,
    },
    session::{
        auth_types::DrmMaster,
        device_types::DrmDevice,
        file::OpenFile,
        file_types::DrmFile,
        lease::{drm_lease_destroy, drm_lease_owner, drm_lease_revoke},
    },
};

const EACCES: i32 = 13;

// upstream: drivers/gpu/drm/drm_auth.c drm_is_current_master_locked()
/// # Safety
/// `fpriv` must be non-null, properly aligned, and point to a live `DrmFile` whose
/// device `master_mutex` is held by the caller.
unsafe fn drm_is_current_master_locked(fpriv: *mut DrmFile) -> bool {
    // SAFETY: The file retains its minor/device and master_mutex protects both
    // master identities. Read only the protected field, without borrowing the
    // entire device whose unrelated state can change concurrently.
    unsafe {
        (*fpriv)
            .is_master
            .load(core::sync::atomic::Ordering::Relaxed)
            && !(*fpriv).master.is_null()
            && drm_lease_owner((*fpriv).master) == (*(*(*fpriv).minor).dev).master
    }
}

/// # Safety
/// The caller pins the file, minor and device through the entire operation.
/// The callback must not recursively enter the device master mutex.
unsafe fn with_master_lock<T>(
    file: *mut DrmFile,
    operation: impl FnOnce(*mut DrmDevice) -> T,
) -> T {
    struct Guard(*mut DrmDevice);
    impl Drop for Guard {
        fn drop(&mut self) {
            // SAFETY: The guard is local to the operation that took this lock.
            unsafe { mutex_unlock(&raw mut (*self.0).master_mutex) };
        }
    }
    // SAFETY: The file retains its minor and the device containing this mutex.
    let dev = unsafe { (*(*file).minor).dev };
    // SAFETY: The device has completed initialization before files can open.
    unsafe { mutex_lock(&raw mut (*dev).master_mutex) };
    let _guard = Guard(dev);
    operation(dev)
}

/// # Safety
/// The caller must pin the file and its associated device.
pub unsafe fn drm_is_current_master(file: *mut DrmFile) -> bool {
    // SAFETY: The file is retained and the identity check runs under the mutex.
    !file.is_null() && unsafe { with_master_lock(file, |_| drm_is_current_master_locked(file)) }
}

impl OpenFile {
    pub fn magic(&self) -> Result<u32, i32> {
        // SAFETY: The session holds the file for the duration of the lookup.
        unsafe { get_magic(self.as_ptr()) }
    }

    pub fn authenticate(&self, magic: u32) -> Result<(), i32> {
        // SAFETY: The session pins its file throughout authentication.
        unsafe { authenticate(self.as_ptr(), magic) }
    }

    pub fn set_master(&self, admin: bool) -> Result<(), i32> {
        // SAFETY: The session retains the minor and current master reference.
        unsafe { change_master(self.as_ptr(), MasterChange::Acquire, admin) }
    }

    pub fn drop_master(&self, admin: bool) -> Result<(), i32> {
        // SAFETY: The session pins its file throughout the release.
        unsafe { change_master(self.as_ptr(), MasterChange::Release, admin) }
    }
}

/// # Safety
/// The caller must retain the file while looking up its magic.
unsafe fn get_magic(file: *mut DrmFile) -> Result<u32, i32> {
    // SAFETY: Master membership and registry operations share this mutex.
    unsafe {
        with_master_lock(file, |_| {
            let master = (*file).master;
            if master.is_null() {
                return Err(-EINVAL);
            }
            if (*file).magic == 0 {
                (*file).magic = (*master).magic_map.insert(file)? as u32;
            }
            Ok((*file).magic)
        })
    }
}

/// # Safety
/// The caller retains the file until the registry operation completes.
unsafe fn authenticate(file: *mut DrmFile, magic: u32) -> Result<(), i32> {
    // SAFETY: File close removes the entry under the same lock.
    unsafe {
        with_master_lock(file, |_| {
            if !drm_is_current_master_locked(file) {
                return Err(-EACCES);
            }
            let registry = &mut (*(*file).master).magic_map;
            let target = registry.get(magic);
            if target.is_null() {
                return Err(-EINVAL);
            }
            (*target)
                .authenticated
                .store(true, core::sync::atomic::Ordering::Relaxed);
            registry.replace(magic, core::ptr::null_mut());
            Ok(())
        })
    }
}

/// # Safety
/// The file and its old master are pinned and the device master mutex is held.
unsafe fn forget_magic(file: *mut DrmFile) {
    // SAFETY: A magic is local to the registry that issued it. Clear it
    // before switching masters so final close cannot remove another entry.
    unsafe {
        let magic = (*file).magic;
        let master = (*file).master;
        if magic != 0 && !master.is_null() {
            (*master).magic_map.remove(magic);
        }
        (*file).magic = 0;
    }
}

// upstream: drivers/gpu/drm/drm_auth.c drm_master_create()
/// # Safety
/// `dev` must point to a live `DrmDevice` that remains valid throughout the lifetime of the created master.
pub unsafe extern "C" fn drm_master_create(dev: *mut DrmDevice) -> *mut DrmMaster {
    // SAFETY: Zeroed allocation produces an unaliased, initialized `DrmMaster` on the heap.
    let master = Box::into_raw(Box::new(unsafe { core::mem::zeroed::<DrmMaster>() }));

    // SAFETY: `master` is a newly allocated non-null pointer. Initializing refcount and lists
    // sets up all invariants expected by the DRM master and lease subsystems.
    unsafe {
        (*master).dev = dev;
        kref_init(core::ptr::addr_of_mut!((*master).refcount));
        init_list_head(core::ptr::addr_of_mut!((*master).lessees));
        init_list_head(core::ptr::addr_of_mut!((*master).lessee_list));
    }

    master
}

// upstream: drivers/gpu/drm/drm_auth.c drm_set_master()
/// # Safety
/// Caller must hold `(*dev).master_mutex`. `dev` and `fpriv` must point to live `DrmDevice`
/// and `DrmFile` structures respectively.
unsafe fn drm_set_master(dev: *mut DrmDevice, fpriv: *mut DrmFile) {
    // SAFETY: `dev` and `fpriv` are live and `master_mutex` is held by caller.
    // `(*dev).master` receives an acquired reference to `(*fpriv).master`.
    unsafe {
        (*dev).master = drm_master_get((*fpriv).master);
        (*fpriv)
            .was_master
            .store(true, core::sync::atomic::Ordering::Relaxed);
    }
}

// upstream: drivers/gpu/drm/drm_auth.c drm_new_set_master()
/// # Safety
/// Caller must hold `(*dev).master_mutex`. `dev` and `fpriv` must point to live `DrmDevice`
/// and `DrmFile` structures respectively.
unsafe fn drm_new_set_master(dev: *mut DrmDevice, fpriv: *mut DrmFile) -> i32 {
    // SAFETY: Caller holds `master_mutex`. A new master is created and assigned to `fpriv` under
    // `master_lookup_lock`, and previous master (if any) is released.
    unsafe {
        warn_on(
            (*fpriv)
                .is_master
                .load(core::sync::atomic::Ordering::Relaxed),
        );
        let mut old_master = (*fpriv).master;
        let new_master = drm_master_create(dev);
        if new_master.is_null() {
            return -ENOMEM;
        }
        forget_magic(fpriv);
        let lock_ref_1 = &(*fpriv).master_lookup_lock;
        let lock_guard_1 = lock_ref_1.lock();
        (*fpriv).master = new_master;
        drop(lock_guard_1);

        (*fpriv)
            .is_master
            .store(true, core::sync::atomic::Ordering::Relaxed);
        (*fpriv)
            .authenticated
            .store(true, core::sync::atomic::Ordering::Relaxed);

        drm_set_master(dev, fpriv);

        if !old_master.is_null() {
            drm_master_put(core::ptr::addr_of_mut!(old_master));
        }

        0
    }
}

enum MasterChange {
    Acquire,
    Release,
}

/// # Safety
/// The caller retains the file and supplies the current task's privilege.
unsafe fn change_master(file: *mut DrmFile, change: MasterChange, admin: bool) -> Result<(), i32> {
    use core::sync::atomic::Ordering::Relaxed;
    // SAFETY: The mutex covers the check and the entire state change.
    unsafe {
        with_master_lock(file, |dev| {
            if !admin && !(*file).was_master.load(Relaxed) {
                return Err(-EACCES);
            }
            let current = drm_is_current_master_locked(file);
            let master = (*file).master;
            match change {
                MasterChange::Acquire => {
                    if current {
                        return Ok(());
                    }
                    if !(*dev).master.is_null() {
                        return Err(-EBUSY);
                    }
                    if master.is_null() {
                        return Err(-EINVAL);
                    }
                    if !(*file).is_master.load(Relaxed) {
                        let status = drm_new_set_master(dev, file);
                        return if status == 0 { Ok(()) } else { Err(status) };
                    }
                    if !(*master).lessor.is_null() {
                        return Err(-EINVAL);
                    }
                    drm_set_master(dev, file);
                }
                MasterChange::Release => {
                    if !current || (*dev).master.is_null() || !(*master).lessor.is_null() {
                        return Err(-EINVAL);
                    }
                    drm_master_put(&raw mut (*dev).master);
                    #[cfg(feature = "local-terminal")]
                    request_console_if_idle(dev);
                }
            }
            Ok(())
        })
    }
}

/// # Safety
/// The device is live and the caller holds its master mutex.
#[cfg(feature = "local-terminal")]
unsafe fn request_console_if_idle(dev: *mut DrmDevice) {
    // SAFETY: The master mutex serializes this check with the next acquisition.
    unsafe {
        if (*dev).master.is_null()
            && crate::compat::drm::device::kms_from_device(dev)
                .is_some_and(|kms| Some(kms.session.device_id()) == ax_graphics::boot_display_id())
        {
            ax_graphics::request_console();
        }
    }
}

// upstream: drivers/gpu/drm/drm_auth.c drm_master_open()
/// # Safety
/// `file_priv` must point to a live `DrmFile` whose `minor` and underlying `dev` are initialized.
pub(crate) unsafe fn drm_master_open(file_priv: *mut DrmFile) -> i32 {
    // SAFETY: `file_priv` and `(*(*file_priv).minor).dev` are live. Acquiring `master_mutex`
    // coordinates initial master assignment or reference retrieval.
    unsafe {
        with_master_lock(file_priv, |dev| {
            if (*dev).master.is_null() {
                return drm_new_set_master(dev, file_priv);
            }
            let lock_ref_2 = &(*file_priv).master_lookup_lock;
            let lock_guard_2 = lock_ref_2.lock();
            (*file_priv).master = drm_master_get((*dev).master);
            drop(lock_guard_2);
            0
        })
    }
}

// upstream: drivers/gpu/drm/drm_auth.c drm_master_release()
/// # Safety
/// `file_priv` must point to a live `DrmFile` being closed.
pub(crate) unsafe fn drm_master_release(file_priv: *mut DrmFile) {
    // SAFETY: `file_priv` is being released. Holding `master_mutex` allows removing magic entries,
    // dropping master if current, revoking leases, and dropping the file master reference.
    unsafe {
        with_master_lock(file_priv, |dev| {
            let master = (*file_priv).master;
            forget_magic(file_priv);

            if drm_is_current_master_locked(file_priv)
                && !(*dev).master.is_null()
                && (*dev).master == (*file_priv).master
            {
                drm_master_put(&raw mut (*dev).master);
            }
            // Refresh text written during graphics ownership, including when
            // file cleanup already rebound the console or no FB was attached.
            #[cfg(feature = "local-terminal")]
            if (*file_priv)
                .was_master
                .load(core::sync::atomic::Ordering::Relaxed)
            {
                request_console_if_idle(dev);
            }

            if drm_core_check_feature(dev, DRIVER_MODESET)
                && (*file_priv)
                    .is_master
                    .load(core::sync::atomic::Ordering::Relaxed)
                && !master.is_null()
            {
                drm_lease_revoke(master);
            }

            if !(*file_priv).master.is_null() {
                drm_master_put(core::ptr::addr_of_mut!((*file_priv).master));
            }
        });
    }
}

// upstream: drivers/gpu/drm/drm_auth.c drm_master_get()
/// # Safety
/// If `master` is non-null, it must point to a live `DrmMaster` with an initialized `refcount`.
pub unsafe extern "C" fn drm_master_get(master: *mut DrmMaster) -> *mut DrmMaster {
    if !master.is_null() {
        // SAFETY: `master` is checked non-null and caller guarantees its `refcount` is initialized.
        unsafe {
            crate::compat::drm::runtime::memory::kref_get(core::ptr::addr_of_mut!(
                (*master).refcount
            ));
        }
    }
    master
}

// upstream: drivers/gpu/drm/drm_auth.c drm_file_get_master()
/// # Safety
/// If `file_priv` is non-null, it must point to a live `DrmFile`.
pub unsafe extern "C" fn drm_file_get_master(file_priv: *mut DrmFile) -> *mut DrmMaster {
    if file_priv.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `file_priv` is non-null. `master_lookup_lock` protects reading `(*file_priv).master`
    // and taking a reference via `drm_master_get`.
    unsafe {
        let lock_ref_3 = &(*file_priv).master_lookup_lock;
        let lock_guard_3 = lock_ref_3.lock();
        let master = if !(*file_priv).master.is_null() {
            drm_master_get((*file_priv).master)
        } else {
            core::ptr::null_mut()
        };
        drop(lock_guard_3);
        master
    }
}

// upstream: drivers/gpu/drm/drm_auth.c drm_master_destroy()
/// # Safety
/// `kref` must point to the `refcount` field of a `DrmMaster` allocated via `Box::into_raw`
/// whose reference count has reached zero.
unsafe extern "C" fn drm_master_destroy(kref: *mut Kref) {
    let master = kref.cast::<DrmMaster>();
    // SAFETY: The kref count reached zero with no remaining references. Destroys leases and registries,
    // then reclaims the allocation via `Box::from_raw(master)`.
    unsafe {
        let dev = (*master).dev;
        if drm_core_check_feature(dev, DRIVER_MODESET) {
            drm_lease_destroy(master);
        }

        drop(Box::from_raw(master));
    }
}

// upstream: drivers/gpu/drm/drm_auth.c drm_master_put()
/// # Safety
/// If `master` and `*master` are non-null, `*master` must point to a live `DrmMaster`
/// with initialized `refcount`.
pub unsafe extern "C" fn drm_master_put(master: *mut *mut DrmMaster) {
    // SAFETY: Reads `*master` and verifies it is non-null before invoking `kref_put`.
    if !master.is_null() && !unsafe { (*master).is_null() } {
        // SAFETY: `*master` is verified non-null and valid for refcount decrement.
        // It is nulled out immediately to prevent dangling pointer reuse.
        unsafe {
            kref_put(
                core::ptr::addr_of_mut!((**master).refcount),
                drm_master_destroy,
            );
            *master = core::ptr::null_mut();
        }
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;
    use crate::compat::drm::session::{
        drv::{drm_dev_alloc, drm_dev_put},
        drv_types::DrmDriver,
        file::{drm_file_alloc, drm_file_free},
    };

    #[test]
    fn test_master_set_drop_and_magic() {
        // SAFETY: Test exercises master set/drop and magic authentication with mock driver, dev, and files.
        unsafe {
            let driver: DrmDriver = core::mem::zeroed();
            let dev = drm_dev_alloc(&driver, core::ptr::null_mut());
            assert!(!dev.is_null());

            // 1. First file opened becomes master (drm_open_helper() -> drm_master_open())
            let file1 = drm_file_alloc((*dev).primary);
            assert!(!file1.is_null());
            assert_eq!(super::drm_master_open(file1), 0);
            assert!(drm_is_current_master(file1));
            assert!(
                (*file1)
                    .authenticated
                    .load(core::sync::atomic::Ordering::Relaxed)
            );

            // 2. Second file opened is not master, and not authenticated
            let file2 = drm_file_alloc((*dev).primary);
            assert!(!file2.is_null());
            assert_eq!(super::drm_master_open(file2), 0);
            assert!(!drm_is_current_master(file2));
            assert!(
                !(*file2)
                    .authenticated
                    .load(core::sync::atomic::Ordering::Relaxed)
            );

            // 3. Magic authentication
            let magic = get_magic(file2).unwrap();
            assert_ne!(magic, 0);
            assert_eq!(get_magic(file2), Ok(magic));
            assert_eq!(authenticate(file1, magic), Ok(()));
            assert!(
                (*file2)
                    .authenticated
                    .load(core::sync::atomic::Ordering::Relaxed)
            );
            assert_eq!(authenticate(file1, magic), Err(-EINVAL));

            use MasterChange::{Acquire, Release};
            assert_eq!(change_master(file2, Release, false), Err(-EACCES));
            assert_eq!(change_master(file1, Release, false), Ok(()));
            assert!(!drm_is_current_master(file1));
            assert!((*dev).master.is_null());
            assert_eq!(change_master(file1, Acquire, false), Ok(()));
            assert!(drm_is_current_master(file1));
            assert_eq!(change_master(file2, Acquire, false), Err(-EACCES));
            assert_eq!(change_master(file2, Acquire, true), Err(-EBUSY));

            // Promotion must retire magic from the original registry.
            assert_eq!(change_master(file1, Release, false), Ok(()));
            assert_eq!(change_master(file2, Acquire, true), Ok(()));
            assert_eq!((*file2).magic, 0);
            assert_ne!((*file1).master, (*file2).master);
            drm_file_free(file2);
            drm_file_free(file1);
            drm_dev_put(dev);
        }
    }
}
