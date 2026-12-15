// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Port of Linux `drivers/gpu/drm/drm_drv.c`.
//!
//! DRM core device allocation, initialization, registration, device-managed
//! lifetime, unplug semantics, minors, and drm_dev_enter/exit.

use core::{
    ffi::{c_char, c_int, c_ulong, c_void},
    sync::atomic::Ordering,
};

pub use drm_kapi::config::ENODEV;
use drm_kapi::{
    config::{EBUSY, EINVAL, ENOMEM, GFP_KERNEL},
    idr::idr_init_base,
    list::init_list_head,
    locks::spin_lock_init,
    memory::{kfree, kmalloc, kref_init, kref_put},
    mutex::{mutex_init, mutex_lock, mutex_unlock},
    types::Kref,
    wait::wake_up_interruptible_poll,
};

use crate::{
    drm_device_types::DrmDevice,
    drm_drv_types::DrmDriver,
    drm_file_types::{DrmFile, DrmMinor},
};

pub const DRM_MINOR_PRIMARY: c_int = 0;
pub const DRM_MINOR_CONTROL: c_int = 1;
pub const DRM_MINOR_RENDER: c_int = 2;
pub const DRM_MINOR_ACCEL: c_int = 3;

#[repr(C)]
pub struct DrmWedgeTaskInfo {
    pub pid: i32,
    pub comm: [u8; 16],
}

// Each device owns a primary (0..64) and render (128..192) minor. Reserve
// both at probe, publish together after registration and keep their numbers
// until the last open file has released the device.
const RENDER_BASE: u32 = 128;
enum Slot {
    Free,
    Reserved,
    Published(core::ptr::NonNull<DrmDevice>),
}

// SAFETY: The registry only exposes a device after acquiring a live reference
// under the same lock that excludes removal during final release.
unsafe impl Send for Slot {}

static MINORS: spin::Mutex<[Slot; 64]> = spin::Mutex::new([const { Slot::Free }; 64]);

/// # Safety
/// The device must be exclusively owned and have no minors yet.
unsafe fn reserve_minors(dev: *mut DrmDevice) -> Result<(), i32> {
    let minor = |kind| DrmMinor {
        index: 0,
        r#type: kind,
        dev,
        kdev: core::ptr::null_mut(),
        debugfs_symlink: core::ptr::null_mut(),
        debugfs_root: core::ptr::null_mut(),
    };
    let mut pair = alloc::boxed::Box::new([minor(DRM_MINOR_PRIMARY), minor(DRM_MINOR_RENDER)]);
    let mut slots = MINORS.lock();
    let index = slots
        .iter()
        .position(|slot| matches!(slot, Slot::Free))
        .ok_or(-EBUSY)?;
    slots[index] = Slot::Reserved;
    drop(slots);
    pair[0].index = index as i32;
    pair[1].index = (index as u32 + RENDER_BASE) as i32;
    let primary = alloc::boxed::Box::into_raw(pair).cast::<DrmMinor>();
    // SAFETY: The device owns the adjacent pair until release_minors.
    unsafe {
        (*dev).primary = primary;
        (*dev).render = primary.add(1);
    }
    Ok(())
}

/// # Safety
/// The device owns an initialized minor pair and registration is serialized.
unsafe fn set_visible(dev: *mut DrmDevice, visible: bool) {
    // SAFETY: The device's primary index is immutable after probe.
    let index = unsafe { (*(*dev).primary).index as usize };
    MINORS.lock()[index] = if visible {
        Slot::Published(core::ptr::NonNull::new(dev).expect("registered device"))
    } else {
        Slot::Reserved
    };
}

/// # Safety
/// Called exactly once on final release, after the last use of either minor.
unsafe fn release_minors(dev: *mut DrmDevice) {
    // SAFETY: reserve_minors transferred this pair to the device. Removal
    // excludes concurrent lookup before the storage is freed.
    unsafe {
        let primary = (*dev).primary;
        MINORS.lock()[(*primary).index as usize] = Slot::Free;
        drop(alloc::boxed::Box::from_raw(primary.cast::<[DrmMinor; 2]>()));
    }
}

/// Acquire one device reference, transferred to the file on successful open.
pub(crate) fn drm_minor_acquire(id: u32) -> Option<core::ptr::NonNull<DrmMinor>> {
    let render = id >= RENDER_BASE;
    let index = if render { id - RENDER_BASE } else { id };
    let slots = MINORS.lock();
    let Slot::Published(device) = slots.get(index as usize)? else {
        return None;
    };
    let dev = device.as_ptr();
    // SAFETY: Final release must take the registry lock before freeing either
    // minor. An already zero reference count cannot be raised again.
    unsafe {
        let minor = core::ptr::NonNull::new(if render {
            (*dev).render
        } else {
            (*dev).primary
        })?;
        if (*dev).unplugged.load(Ordering::Acquire)
            || !drm_kapi::memory::kref_get_unless_zero(&(*dev).r#ref)
        {
            return None;
        }
        Some(minor)
    }
}

// upstream: drivers/gpu/drm/drm_drv.c drm_minor_release()
#[unsafe(no_mangle)]
/// # Safety
///
/// `minor` must be null or point to a valid `DrmMinor` acquired via `drm_minor_acquire`.
pub unsafe extern "C" fn drm_minor_release(minor: *mut DrmMinor) {
    if !minor.is_null() {
        // SAFETY: the caller passes a minor reference previously returned by
        // drm_minor_acquire, so its embedded device pointer remains valid.
        let dev = unsafe { (*minor).dev };
        if !dev.is_null() {
            // SAFETY: this drops the device reference acquired with the minor.
            unsafe { drm_dev_put(dev) };
        }
    }
}

// upstream: drivers/gpu/drm/drm_drv.c drm_dev_enter()
#[unsafe(no_mangle)]
/// # Safety
///
/// - `dev` must be null or point to an active `DrmDevice`.
/// - `idx` must be null or point to a valid, writable `c_int`.
pub unsafe extern "C" fn drm_dev_enter(dev: *mut DrmDevice, idx: *mut c_int) -> bool {
    if dev.is_null() {
        return false;
    }
    // SAFETY: `dev` was checked non-null above; `idx` is checked non-null before writing.
    unsafe {
        if !idx.is_null() {
            *idx = 0;
        }
        !(*dev).unplugged.load(Ordering::Acquire)
    }
}

// upstream: drivers/gpu/drm/drm_drv.c drm_dev_exit()
#[unsafe(no_mangle)]
/// # Safety
///
/// Caller should pass the cookie `_idx` returned by matching `drm_dev_enter`.
pub unsafe extern "C" fn drm_dev_exit(_idx: c_int) {}

// upstream: drivers/gpu/drm/drm_drv.c drm_dev_unplug()
#[unsafe(no_mangle)]
/// # Safety
///
/// `dev` must be null or point to an active, initialized `DrmDevice`.
pub unsafe extern "C" fn drm_dev_unplug(dev: *mut DrmDevice) {
    if dev.is_null() {
        return;
    }
    // SAFETY: `dev` was checked non-null; `filelist_mutex` serializes filelist traversal and event wakeup.
    unsafe {
        (*dev).unplugged.store(true, Ordering::Release);
        const EPOLLERR: u32 = 0x0008;
        const EPOLLHUP: u32 = 0x0010;
        mutex_lock(core::ptr::addr_of_mut!((*dev).filelist_mutex));
        let head = core::ptr::addr_of_mut!((*dev).filelist);
        let mut cur = (*head).next;
        while cur != head {
            let file = cur
                .cast::<u8>()
                .sub(core::mem::offset_of!(DrmFile, lhead))
                .cast::<DrmFile>();
            wake_up_interruptible_poll(
                core::ptr::addr_of_mut!((*file).event_wait),
                EPOLLERR | EPOLLHUP,
            );
            cur = (*cur).next;
        }
        mutex_unlock(core::ptr::addr_of_mut!((*dev).filelist_mutex));
    }
}

// upstream: drivers/gpu/drm/drm_drv.c drm_dev_set_dma_dev()
#[unsafe(no_mangle)]
/// # Safety
///
/// `dev` must be null or point to an active `DrmDevice`.
pub unsafe extern "C" fn drm_dev_set_dma_dev(dev: *mut DrmDevice, dma_dev: *mut c_void) {
    if dev.is_null() {
        return;
    }
    // SAFETY: `dev` was checked non-null and is a valid, writable pointer.
    unsafe {
        (*dev).dma_dev = dma_dev;
    }
}

// upstream: drivers/gpu/drm/drm_drv.c drm_dev_wedged_event()
#[unsafe(no_mangle)]
/// # Safety
///
/// If `_dev` is non-null, it must point to an active `DrmDevice`.
pub unsafe extern "C" fn drm_dev_wedged_event(
    _dev: *mut DrmDevice,
    _method: c_ulong,
    _info: *mut DrmWedgeTaskInfo,
) -> i32 {
    0
}

/// The anonymous `struct inode` of `drm_fs_inode_new()`. Only the members DRM
/// consumers read are named: `i_mapping` at byte 48 (x86_64, Linux 7.2.3).
/// `mapping_file` is the
/// LinuxKPI shmem file that owns the address_space `i_mapping` points at, the
/// stand-in for `inode->i_data`; it is released by `drm_fs_inode_free()`.
#[repr(C, align(8))]
pub struct DrmFsInode {
    _before_i_mapping: [u8; 48],
    pub i_mapping: *mut c_void,
    mapping_file: *mut drm_kapi::shmem::File,
    _tail: [u8; 480],
}

const _: () = assert!(core::mem::size_of::<DrmFsInode>() == 544);
const _: () = assert!(core::mem::offset_of!(DrmFsInode, i_mapping) == 48);

// upstream: drivers/gpu/drm/drm_drv.c drm_fs_inode_new()
// Returns the inode, or an err_ptr when the page-cache owner cannot be created.
/// # Safety
///
/// Caller assumes ownership of the returned inode pointer, which must eventually be released with `drm_fs_inode_free`.
unsafe fn drm_fs_inode_new() -> *mut c_void {
    let inode = kmalloc(core::mem::size_of::<DrmFsInode>(), GFP_KERNEL).cast::<DrmFsInode>();
    if inode.is_null() {
        return (-ENOMEM as isize) as *mut c_void;
    }
    // SAFETY: `kmalloc` returned an allocation large enough for one inode.
    unsafe { core::ptr::write_bytes(inode, 0, 1) };
    // alloc_anon_inode(): the inode's mapping is a real address_space, which
    // the shmem file owns; the empty file grows on later page faults.
    // SAFETY: `c"drm"` is NUL-terminated and the shmem API consumes the name
    // during setup, retaining its own file state on success.
    let file = unsafe { drm_kapi::shmem::shmem_file_setup(c"drm".as_ptr(), 0, 0) };
    if drm_kapi::config::is_err(file) {
        // SAFETY: inode is the still-owned allocation from the earlier kmalloc.
        unsafe { kfree(inode) };
        return file.cast();
    }
    // SAFETY: both objects are live, and inode's mapping_file retains the
    // shmem file until drm_fs_inode_free releases it.
    unsafe {
        (*inode).i_mapping = (*file).f_mapping.cast();
        (*inode).mapping_file = file;
    }
    inode.cast()
}

// upstream: drivers/gpu/drm/drm_drv.c drm_fs_inode_free()
/// # Safety
///
/// `inode` must be null or a valid pointer previously returned by `drm_fs_inode_new`.
unsafe fn drm_fs_inode_free(inode: *mut c_void) {
    if inode.is_null() {
        return;
    }
    let inode = inode.cast::<DrmFsInode>();
    // SAFETY: this is the matching release for a live inode created above;
    // its owned shmem file and inode allocation are each released once.
    unsafe {
        drm_kapi::shmem::fput_file((*inode).mapping_file);
        kfree(inode);
    }
}

// upstream: drivers/gpu/drm/drm_drv.c drm_dev_init()
/// # Safety
///
/// - `dev` must point to an uninitialized or zeroed, writable `DrmDevice` allocation.
/// - `driver` must point to a valid `DrmDriver` that outlives `dev`.
/// - `parent` must be null or a valid parent device pointer.
unsafe fn drm_dev_init(dev: *mut DrmDevice, driver: *const DrmDriver, parent: *mut c_void) -> i32 {
    // SAFETY: Caller guarantees `dev` points to a writable `DrmDevice` allocation, and `driver` outlives `dev`.
    unsafe {
        kref_init(core::ptr::addr_of_mut!((*dev).r#ref));
        (*dev).dev = parent;
        (*dev).dma_dev = parent;
        (*dev).driver = driver.cast_mut();
        (*dev).unplugged.store(false, Ordering::Relaxed);
        (*dev).driver_features = if !driver.is_null() {
            (*driver).driver_features
        } else {
            0
        };

        init_list_head(core::ptr::addr_of_mut!((*dev).managed.resources));
        spin_lock_init(&mut (*dev).managed.lock);

        mutex_init(core::ptr::addr_of_mut!((*dev).master_mutex));
        mutex_init(core::ptr::addr_of_mut!((*dev).filelist_mutex));
        init_list_head(core::ptr::addr_of_mut!((*dev).filelist));
        init_list_head(core::ptr::addr_of_mut!((*dev).filelist_internal));
        mutex_init(core::ptr::addr_of_mut!((*dev).clientlist_mutex));
        init_list_head(core::ptr::addr_of_mut!((*dev).clientlist));
        init_list_head(core::ptr::addr_of_mut!((*dev).client_sysrq_list));

        spin_lock_init(&mut (*dev).event_lock);
        spin_lock_init(&mut (*dev).vblank_time_lock);
        spin_lock_init(&mut (*dev).vbl_lock);
        init_list_head(core::ptr::addr_of_mut!((*dev).vblank_event_list));

        mutex_init(core::ptr::addr_of_mut!((*dev).object_name_lock));
        idr_init_base(core::ptr::addr_of_mut!((*dev).object_name_idr), 1);
        mutex_init(core::ptr::addr_of_mut!((*dev).gem_lru_mutex));

        let inode = drm_fs_inode_new();
        if drm_kapi::config::is_err(inode) {
            return drm_kapi::config::ptr_err(inode);
        }
        if let Err(error) = reserve_minors(dev) {
            drm_fs_inode_free(inode);
            return error;
        }
        (*dev).anon_inode = inode;
        (*dev).offsets = Some(alloc::boxed::Box::default());
        if ((*dev).driver_features & (1 << 0)) != 0 {
            crate::drm_gem_upstream::drm_gem_init(dev);
        }

        0
    }
}

// upstream: drivers/gpu/drm/drm_drv.c __devm_drm_dev_alloc()
#[unsafe(no_mangle)]
/// # Safety
///
/// - `driver` must point to a valid `DrmDriver` that outlives the returned device container.
/// - `size >= offset + size_of::<DrmDevice>()`.
/// - `offset` must be suitably aligned for `DrmDevice`.
pub unsafe extern "C" fn __devm_drm_dev_alloc(
    parent: *mut c_void,
    driver: *const DrmDriver,
    size: usize,
    offset: usize,
) -> *mut c_void {
    let container = kmalloc(size, GFP_KERNEL);
    if container.is_null() {
        return (-ENOMEM as isize) as *mut c_void;
    }
    // SAFETY: the allocation has `size` bytes; the caller contract requires
    // `offset` to select an in-bounds, properly aligned DrmDevice region.
    unsafe { core::ptr::write_bytes(container, 0, size) };
    // SAFETY: container has `size` bytes and caller contract guarantees `offset` is within bounds and properly aligned.
    let dev = unsafe { container.cast::<u8>().add(offset).cast::<DrmDevice>() };
    // SAFETY: `dev` is the caller-selected DrmDevice subobject in the live
    // allocation, and driver/parent satisfy drm_dev_init's lifetime contract.
    let ret = unsafe { drm_dev_init(dev, driver, parent) };
    if ret != 0 {
        // SAFETY: initialization failed before the container was published.
        unsafe { kfree(container) };
        return (ret as isize) as *mut c_void;
    }
    // SAFETY: successful initialization leaves this live embedded devres field.
    unsafe { (*dev).managed.final_kfree = container };
    container
}

// upstream: drivers/gpu/drm/drm_drv.c __drm_dev_alloc()
#[unsafe(no_mangle)]
/// # Safety
///
/// - `driver` must point to a valid `DrmDriver` that outlives the returned device container.
/// - `size >= offset + size_of::<DrmDevice>()`.
/// - `offset` must be suitably aligned for `DrmDevice`.
pub unsafe extern "C" fn __drm_dev_alloc(
    parent: *mut c_void,
    driver: *const DrmDriver,
    size: usize,
    offset: usize,
) -> *mut c_void {
    let container = kmalloc(size, GFP_KERNEL);
    if container.is_null() {
        return (-ENOMEM as isize) as *mut c_void;
    }
    // SAFETY: the allocation has `size` bytes; the caller contract requires
    // `offset` to select an in-bounds, properly aligned DrmDevice region.
    unsafe { core::ptr::write_bytes(container, 0, size) };
    // SAFETY: container has `size` bytes and caller contract guarantees `offset` is within bounds and properly aligned.
    let dev = unsafe { container.cast::<u8>().add(offset).cast::<DrmDevice>() };
    // SAFETY: `dev` is the caller-selected DrmDevice subobject in the live
    // allocation, and driver/parent satisfy drm_dev_init's lifetime contract.
    let ret = unsafe { drm_dev_init(dev, driver, parent) };
    if ret != 0 {
        // SAFETY: initialization failed before the container was published.
        unsafe { kfree(container) };
        return (ret as isize) as *mut c_void;
    }
    // SAFETY: successful initialization leaves this live embedded devres field.
    unsafe { (*dev).managed.final_kfree = container };
    container
}

// upstream: drivers/gpu/drm/drm_drv.c drm_dev_alloc()
#[unsafe(no_mangle)]
/// # Safety
///
/// `driver` must point to a valid `DrmDriver` that outlives the allocated `DrmDevice`.
pub unsafe extern "C" fn drm_dev_alloc(
    driver: *const DrmDriver,
    parent: *mut c_void,
) -> *mut DrmDevice {
    // SAFETY: this allocates exactly one DrmDevice with a zero offset, so the
    // device region is in bounds and properly aligned within its allocation.
    let ptr = unsafe { __drm_dev_alloc(parent, driver, core::mem::size_of::<DrmDevice>(), 0) };
    if (ptr as isize) < 0 && (ptr as isize) > -4096 {
        return core::ptr::null_mut();
    }
    ptr.cast()
}

// upstream: drivers/gpu/drm/drm_drv.c drm_dev_release()
/// # Safety
///
/// `refcount` must point to the embedded `r#ref` field of an active `DrmDevice`.
unsafe extern "C" fn drm_dev_release(refcount: *mut Kref) {
    let dev = refcount
        .cast::<u8>()
        .wrapping_sub(core::mem::offset_of!(DrmDevice, r#ref))
        .cast::<DrmDevice>();
    // SAFETY: `dev` was derived via `container_of` from its embedded `r#ref` field;
    // this callback is invoked only when the last reference is dropped.
    unsafe {
        // Managed callbacks may access embedded modeset objects owned by
        // the driver's private state. Drain them before releasing that state.
        crate::drm_managed_upstream::drm_managed_release(dev);
        if let Some(driver) = (*dev).driver.as_ref()
            && let Some(release) = driver.release
        {
            release(dev);
        }
        drop((*dev).offsets.take());
        release_minors(dev);
        if !(*dev).unique.is_null() {
            kfree((*dev).unique.cast::<c_void>());
        }
        if !(*dev).anon_inode.is_null() {
            drm_fs_inode_free((*dev).anon_inode.cast());
        }
        let final_kfree = (*dev).managed.final_kfree;
        if !final_kfree.is_null() {
            kfree(final_kfree);
        } else {
            kfree(dev.cast::<c_void>());
        }
    }
}

// upstream: drivers/gpu/drm/drm_drv.c drm_dev_get()
#[unsafe(no_mangle)]
/// # Safety
///
/// If `dev` is non-null, it must point to an active `DrmDevice` with a positive reference count.
pub unsafe extern "C" fn drm_dev_get(dev: *mut DrmDevice) -> *mut DrmDevice {
    if !dev.is_null() {
        // SAFETY: `dev` is non-null and valid per caller contract; increments `r#ref`.
        unsafe {
            drm_kapi::memory::kref_get(core::ptr::addr_of_mut!((*dev).r#ref));
        }
    }
    dev
}

// upstream: drivers/gpu/drm/drm_drv.c drm_dev_put()
#[unsafe(no_mangle)]
/// # Safety
///
/// If `dev` is non-null, it must point to an active `DrmDevice` with a positive reference count.
pub unsafe extern "C" fn drm_dev_put(dev: *mut DrmDevice) {
    if !dev.is_null() {
        // SAFETY: `dev` is non-null and valid; decrements `r#ref` and calls `drm_dev_release` on final release.
        unsafe {
            kref_put(core::ptr::addr_of_mut!((*dev).r#ref), drm_dev_release);
        }
    }
}

// upstream: drivers/gpu/drm/drm_drv.c drm_put_dev()
#[unsafe(no_mangle)]
/// # Safety
///
/// If `dev` is non-null, it must point to an active `DrmDevice` with a positive reference count.
pub unsafe extern "C" fn drm_put_dev(dev: *mut DrmDevice) {
    // SAFETY: Delegated to `drm_dev_put`.
    unsafe {
        drm_dev_put(dev);
    }
}

// upstream: drivers/gpu/drm/drm_drv.c drmm_cgroup_register_region()
#[unsafe(no_mangle)]
/// # Safety
///
/// If `_dev` is non-null, it must point to an active `DrmDevice`.
pub unsafe extern "C" fn drmm_cgroup_register_region(
    _dev: *mut DrmDevice,
    _region_name: *const c_char,
    _size: u64,
) -> *mut c_void {
    core::ptr::null_mut()
}

// upstream: drivers/gpu/drm/drm_drv.c drm_dev_register()
#[unsafe(no_mangle)]
/// # Safety
///
/// `dev` must point to an initialized `DrmDevice` with a non-null `driver`.
pub unsafe extern "C" fn drm_dev_register(dev: *mut DrmDevice, flags: c_ulong) -> i32 {
    if dev.is_null() {
        return -EINVAL;
    }
    // SAFETY: `dev` is non-null; `(*dev).driver` is checked; registers minors and initializes KMS modeset objects.
    unsafe {
        let driver = (*dev).driver;
        if driver.is_null() {
            return -EINVAL;
        }
        if (*driver).load.is_none() {
            crate::drm_mode_config_upstream::drm_mode_config_validate(dev);
        }

        let need_global = crate::drm_file_upstream::drm_dev_needs_global_mutex(dev);
        if need_global {
            mutex_lock(core::ptr::addr_of_mut!(
                crate::drm_file_upstream::drm_global_mutex
            ));
        }

        let result = if (*dev).registered {
            -EBUSY
        } else {
            // Driver setup may inspect registered, but file opens must wait
            // until both the driver and all modeset objects are ready.
            (*dev).registered = true;
            let mut result = (*driver).load.map_or(0, |load| load(dev, flags));
            if result == 0 && ((*dev).driver_features & (1 << 1)) != 0 {
                result = crate::drm_mode_config_upstream::drm_modeset_register_all(dev);
                if result != 0
                    && let Some(unload) = (*driver).unload
                {
                    unload(dev);
                }
            }
            if result == 0 {
                set_visible(dev, true);
            } else {
                (*dev).registered = false;
            }
            result
        };
        if need_global {
            mutex_unlock(core::ptr::addr_of_mut!(
                crate::drm_file_upstream::drm_global_mutex
            ));
        }
        result
    }
}

// upstream: drivers/gpu/drm/drm_drv.c drm_dev_unregister()
#[unsafe(no_mangle)]
/// # Safety
///
/// If `dev` is non-null, it must point to an initialized `DrmDevice`.
pub unsafe extern "C" fn drm_dev_unregister(dev: *mut DrmDevice) {
    if dev.is_null() {
        return;
    }
    // SAFETY: `dev` is non-null; unregisters minors and unloads driver safely.
    unsafe {
        if !(*dev).registered {
            return;
        }
        set_visible(dev, false);
        (*dev).registered = false;
        crate::drm_client_event_upstream::drm_client_dev_unregister(dev);

        if ((*dev).driver_features & (1 << 1)) != 0 {
            crate::drm_mode_config_upstream::drm_modeset_unregister_all(dev);
        }

        if let Some(driver) = (*dev).driver.as_ref()
            && let Some(unload) = driver.unload
        {
            unload(dev);
        }
    }
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    static RELEASE_CALLED: AtomicBool = AtomicBool::new(false);

    /// # Safety
    ///
    /// Test driver release callback; `_dev` is ignored.
    unsafe extern "C" fn test_driver_release(_dev: *mut DrmDevice) {
        RELEASE_CALLED.store(true, Ordering::SeqCst);
    }

    unsafe extern "C" fn record_cleanup(_dev: *mut DrmDevice, data: *mut c_void) {
        // SAFETY: The test retains this counter through the last device put.
        unsafe { *data.cast::<u32>() += 1 };
    }

    #[test]
    fn test_device_lifecycle_and_enter_exit() {
        crate::test_support::init_runtime();
        // SAFETY: `DrmDriver` is a POD-like C struct with optional function pointer fields, valid to zero-initialize.
        let mut driver: DrmDriver = unsafe { core::mem::zeroed() };
        driver.driver_features = 0;
        driver.release = Some(test_driver_release);
        RELEASE_CALLED.store(false, Ordering::SeqCst);

        // SAFETY: Test exercises driver and device lifecycle using stack driver and dynamically allocated DrmDevice.
        unsafe {
            let dev = drm_dev_alloc(&driver, core::ptr::null_mut());
            assert!(!dev.is_null());
            assert!(!(*dev).primary.is_null());
            assert!(!(*dev).render.is_null());
            assert!((*dev).offsets.is_some());

            let mut cleaned = 0u32;
            assert_eq!(
                crate::drm_managed_upstream::drmm_add_action_or_reset(
                    dev,
                    record_cleanup,
                    (&raw mut cleaned).cast()
                ),
                0
            );

            // A second probe can finish before the first device is published.
            let other_driver: DrmDriver = core::mem::zeroed();
            let other = drm_dev_alloc(&other_driver, core::ptr::null_mut());
            assert!(!other.is_null());
            let primary = (*(*dev).primary).index;
            let render = (*(*dev).render).index;
            assert_ne!(primary, (*(*other).primary).index);
            assert_ne!(render, (*(*other).render).index);
            assert!(drm_minor_acquire(primary as u32).is_none());
            assert!(drm_minor_acquire(render as u32).is_none());
            drm_dev_put(other);

            // Test register
            assert_eq!(drm_dev_register(dev, 0), 0);
            assert!((*dev).registered);

            // Test enter/exit before unplug
            let mut idx: c_int = -1;
            assert!(drm_dev_enter(dev, &mut idx));
            assert_eq!(idx, 0);
            drm_dev_exit(idx);

            // Test minor acquire/release
            for id in [primary, render] {
                let minor = drm_minor_acquire(id as u32).unwrap().as_ptr();
                assert_eq!((*minor).dev, dev);
                assert_eq!((*minor).index, id);
                drm_minor_release(minor);
            }

            // Test unplug
            drm_dev_unplug(dev);
            assert!((*dev).unplugged.load(Ordering::Acquire));
            assert!(!drm_dev_enter(dev, &mut idx));

            // Test unregister
            drm_dev_unregister(dev);
            assert!(!(*dev).registered);
            assert!(drm_minor_acquire(primary as u32).is_none());
            assert!(drm_minor_acquire(render as u32).is_none());

            // Test refcounting & release
            drm_dev_get(dev);
            drm_dev_put(dev);
            assert!(!RELEASE_CALLED.load(Ordering::SeqCst));
            assert_eq!(cleaned, 0);

            drm_dev_put(dev);
            assert!(RELEASE_CALLED.load(Ordering::SeqCst));
            assert_eq!(cleaned, 1);
        }
    }
}
