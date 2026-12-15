// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Port of Linux `drivers/gpu/drm/drm_file.c`.
//!
//! DRM file private data allocation, open/release lifecycle, pending event queue,
//! event reservation, timestamped event delivery, and read/poll file operations.

use alloc::boxed::Box;
use core::{
    ptr::NonNull,
    sync::atomic::{AtomicU64, Ordering},
};

use drm_kapi::{
    config::{EAGAIN, EFAULT, EINVAL, ENODEV, ENOMEM},
    list::{init_list_head, list_add, list_add_tail, list_del, list_del_init, list_empty},
    locks::{spin_lock_init, spin_lock_irqsave_raw, spin_unlock_irqrestore_raw},
    memory::kfree,
    mutex::{mutex_init, mutex_lock, mutex_lock_interruptible, mutex_unlock},
    types::Mutex,
    wait::{init_waitqueue_head, wake_up, wake_up_interruptible_poll},
};

use crate::{
    drm_auth_upstream::{drm_master_open, drm_master_release},
    drm_device_types::DrmDevice,
    drm_drv_upstream::{drm_minor_acquire, drm_minor_release},
    drm_file_types::{DrmFile, DrmMinor, DrmPendingEvent},
    drm_framebuffer_upstream::drm_fb_release,
    drm_ioctl_upstream::DRIVER_SYNCOBJ,
    drm_mode_object_upstream::DRIVER_MODESET,
    drm_property_upstream::drm_property_destroy_user_blobs,
    drm_syncobj_upstream::SyncobjHandles,
    uapi_drm_types::DrmEvent,
};

const DRIVER_LEGACY: u32 = 1 << 26;

static CLIENT_ID_COUNTER: AtomicU64 = AtomicU64::new(1);

// upstream: drivers/gpu/drm/drm_file.c drm_global_mutex
#[unsafe(no_mangle)]
// SAFETY: Zeroed memory represents a valid, unlocked Mutex state.
pub static mut drm_global_mutex: Mutex = unsafe { core::mem::zeroed() };

// upstream: drivers/gpu/drm/drm_file.c drm_dev_needs_global_mutex()
/// # Safety
///
/// `dev` must point to a live, properly aligned `DrmDevice`. Reads `dev->driver_features`.
pub unsafe extern "C" fn drm_dev_needs_global_mutex(dev: *mut DrmDevice) -> bool {
    if dev.is_null() {
        return false;
    }
    // SAFETY: dev is non-null and points to a valid DrmDevice per caller contract.
    if unsafe { (*dev).driver.is_null() } {
        return false;
    }
    // SAFETY: dev and dev.driver are non-null and point to valid driver memory.
    unsafe { ((*(*dev).driver).driver_features & DRIVER_LEGACY) != 0 }
}

// upstream: drivers/gpu/drm/drm_file.c drm_file_alloc()
#[unsafe(no_mangle)]
/// # Safety
///
/// `minor` must point to an initialized, live `DrmMinor` with a valid, non-null `dev` pointer.
/// Returns an owned file or null on failure. The caller keeps the minor live.
pub unsafe extern "C" fn drm_file_alloc(minor: *mut DrmMinor) -> *mut DrmFile {
    if minor.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: minor is non-null and points to a valid DrmMinor; the file stays at a stable address while its list heads are initialized.
    unsafe {
        let dev = (*minor).dev;
        let file_priv = Box::into_raw(Box::new(DrmFile::default()));

        (*file_priv).client_id = CLIENT_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
        (*file_priv).minor = minor;
        // Authentication belongs to the opening credentials, independently of
        // whether this open becomes master. Initialize before the driver hook.
        (*file_priv).authenticated.store(
            drm_kapi::kernel_services::capable(drm_kapi::config::CAP_SYS_ADMIN),
            Ordering::Relaxed,
        );
        spin_lock_init(&mut (*file_priv).master_lookup_lock);

        init_list_head(core::ptr::addr_of_mut!((*file_priv).fbs));
        mutex_init(core::ptr::addr_of_mut!((*file_priv).fbs_lock));
        init_list_head(core::ptr::addr_of_mut!((*file_priv).blobs));
        init_waitqueue_head(&mut (*file_priv).event_wait);
        init_list_head(core::ptr::addr_of_mut!((*file_priv).pending_event_list));
        init_list_head(core::ptr::addr_of_mut!((*file_priv).event_list));
        (*file_priv).event_space = 4096;
        mutex_init(core::ptr::addr_of_mut!((*file_priv).event_read_lock));

        if ((*dev).driver_features & DRIVER_SYNCOBJ) != 0 {
            (*file_priv).syncobj_handles = Some(Default::default());
        }

        if let Some(driver) = (*dev).driver.as_ref()
            && let Some(open_cb) = driver.open
        {
            let ret = open_cb(dev, file_priv);
            if ret < 0 {
                drop((*file_priv).syncobj_handles.take());
                crate::drm_gem_upstream::release_handles(file_priv);
                drop(Box::from_raw(file_priv));
                return core::ptr::null_mut();
            }
        }

        file_priv
    }
}

// upstream: drivers/gpu/drm/drm_file.c drm_events_release()
/// # Safety
/// `file_priv` must point to a live `DrmFile` with valid minor and dev pointers.
unsafe fn drm_events_release(file_priv: *mut DrmFile) {
    // SAFETY: file_priv is valid and holds valid event lists; cancels and drains all pending and queued events under dev.event_lock.
    unsafe {
        let dev = (*(*file_priv).minor).dev;
        let mut flags: core::ffi::c_ulong = 0;
        spin_lock_irqsave_raw(core::ptr::addr_of_mut!((*dev).event_lock), &mut flags);

        // Cancel pending events
        while !list_empty(&(*file_priv).pending_event_list) {
            let cur = (*file_priv).pending_event_list.next;
            let pe = cur
                .cast::<u8>()
                .wrapping_sub(core::mem::offset_of!(DrmPendingEvent, pending_link))
                .cast::<DrmPendingEvent>();
            list_del_init(cur);
            (*pe).file_priv = core::ptr::null_mut();
        }

        // Cancel queued events
        while !list_empty(&(*file_priv).event_list) {
            let cur = (*file_priv).event_list.next;
            let pe = cur
                .cast::<u8>()
                .wrapping_sub(core::mem::offset_of!(DrmPendingEvent, link))
                .cast::<DrmPendingEvent>();
            list_del_init(cur);
            kfree(pe);
        }

        spin_unlock_irqrestore_raw(core::ptr::addr_of_mut!((*dev).event_lock), flags);
    }
}

// upstream: drivers/gpu/drm/drm_file.c drm_file_free()
#[unsafe(no_mangle)]
/// # Safety
///
/// If non-null, `file_priv` must point to an allocated `DrmFile` whose file descriptor is closed.
/// Caller transfers ownership of `file_priv` to this function, which drains events, releases
/// primes, and drops the underlying device reference.
pub unsafe extern "C" fn drm_file_free(file_priv: *mut DrmFile) {
    if file_priv.is_null() {
        return;
    }
    // SAFETY: file_priv is non-null and points to a valid DrmFile being released; releases all attached resources and reclaims heap memory.
    unsafe {
        let dev = (*(*file_priv).minor).dev;

        drm_events_release(file_priv);

        if ((*dev).driver_features & DRIVER_MODESET) != 0 {
            drm_fb_release(file_priv);
            drm_property_destroy_user_blobs(dev, file_priv);
        }

        // Detach before dropping references: final fence callbacks may run here.
        drop((*file_priv).syncobj_handles.take());

        crate::drm_gem_upstream::release_handles(file_priv);

        if (*(*file_priv).minor).r#type == 0 {
            drm_master_release(file_priv);
        }

        if let Some(driver) = (*dev).driver.as_ref()
            && let Some(postclose) = driver.postclose
        {
            postclose(dev, file_priv);
        }

        drop(Box::from_raw(file_priv));
    }
}

/// One open description. The minor and per-client state stay alive until the
/// last VFS reference disappears, including when publication fails.
pub struct OpenFile(NonNull<DrmFile>);

impl OpenFile {
    /// Acquire a published minor and join its device's open-file list.
    pub fn open(index: u32) -> Result<Self, i32> {
        let minor = drm_minor_acquire(index).ok_or(-ENODEV)?.as_ptr();
        // SAFETY: Acquiring the minor retains the device. On success Drop
        // assumes this reference, including for an unpublished description.
        unsafe {
            let dev = (*minor).dev;
            let global = drm_dev_needs_global_mutex(dev);
            if global {
                mutex_lock(&raw mut drm_global_mutex);
            }
            let result = Self::register(minor);
            if global {
                mutex_unlock(&raw mut drm_global_mutex);
            }
            if result.is_err() {
                drm_minor_release(minor);
            }
            result
        }
    }

    /// # Safety
    /// The caller holds a minor reference and any required legacy lock.
    unsafe fn register(minor: *mut DrmMinor) -> Result<Self, i32> {
        // SAFETY: The new client is exclusively owned until list insertion.
        unsafe {
            let file = NonNull::new(drm_file_alloc(minor)).ok_or(-ENOMEM)?;
            let raw = file.as_ptr();
            if (*minor).r#type == 0 {
                let ret = drm_master_open(raw);
                if ret != 0 {
                    drm_file_free(raw);
                    return Err(ret);
                }
            }
            let dev = (*minor).dev;
            mutex_lock(&raw mut (*dev).filelist_mutex);
            list_add_tail(&raw mut (*raw).lhead, &raw mut (*dev).filelist);
            mutex_unlock(&raw mut (*dev).filelist_mutex);
            Ok(Self(file))
        }
    }

    /// The device feature set is fixed before publication.
    pub fn driver_features(&self) -> u32 {
        // SAFETY: The open client retains its minor and the parent device.
        unsafe { (*(*(*self.as_ptr()).minor).dev).driver_features }
    }

    /// The table is initialized before publication and detached only on final close.
    pub fn syncobjs(&self) -> Option<&SyncobjHandles> {
        // SAFETY: Borrow only the immutable table field. Its entries synchronize internally.
        unsafe { (*self.as_ptr()).syncobj_handles.as_ref() }
    }

    /// Borrow the client for a synchronous DRM operation.
    pub fn as_ptr(&self) -> *mut DrmFile {
        self.0.as_ptr()
    }
}

impl Drop for OpenFile {
    fn drop(&mut self) {
        // SAFETY: This is the sole owner. Unlink under the traversal lock
        // before freeing the client, then release the retained minor last.
        unsafe {
            let file = self.as_ptr();
            let minor = (*file).minor;
            let dev = (*minor).dev;
            let global = drm_dev_needs_global_mutex(dev);
            if global {
                mutex_lock(&raw mut drm_global_mutex);
            }
            mutex_lock(&raw mut (*dev).filelist_mutex);
            list_del(&raw mut (*file).lhead);
            mutex_unlock(&raw mut (*dev).filelist_mutex);
            drm_file_free(file);
            if global {
                mutex_unlock(&raw mut drm_global_mutex);
            }
            drm_minor_release(minor);
        }
    }
}

/// # Safety
/// The file and its minor/device remain live while the caller retains the fd.
unsafe fn events_pending(file: *mut DrmFile) -> bool {
    // SAFETY: The file retains its device. Producers and consumers use this
    // same lock for event_list; a readiness probe is a reader of that state.
    unsafe {
        let dev = (*(*file).minor).dev;
        let mut flags = 0;
        spin_lock_irqsave_raw(core::ptr::addr_of_mut!((*dev).event_lock), &mut flags);
        let pending = !list_empty(&(*file).event_list);
        spin_unlock_irqrestore_raw(core::ptr::addr_of_mut!((*dev).event_lock), flags);
        pending
    }
}

/// Drain whole events without waiting. A short write leaves that event at
/// the front of the queue. Blocking and signal restart belong to the VFS.
///
/// # Safety
/// The file must remain live and queued payloads must contain initialized
/// bytes for their full advertised length.
pub unsafe fn drm_read_kernel_to(
    file_priv: *mut DrmFile,
    count: usize,
    mut writer: impl FnMut(&[u8]) -> isize,
) -> isize {
    const EPOLLIN: u32 = 0x0001;
    const EPOLLRDNORM: u32 = 0x0040;

    // SAFETY: The caller holds the file. event_read_lock serializes readers
    // and event_lock protects list membership and space accounting.
    unsafe {
        let dev = (*(*file_priv).minor).dev;

        let mut ret: isize =
            mutex_lock_interruptible(core::ptr::addr_of_mut!((*file_priv).event_read_lock))
                as isize;
        if ret != 0 {
            return ret;
        }

        loop {
            let mut e: *mut DrmPendingEvent = core::ptr::null_mut();

            let mut flags: core::ffi::c_ulong = 0;
            spin_lock_irqsave_raw(core::ptr::addr_of_mut!((*dev).event_lock), &mut flags);
            if !list_empty(&(*file_priv).event_list) {
                let cur = (*file_priv).event_list.next;
                e = cur
                    .cast::<u8>()
                    .wrapping_sub(core::mem::offset_of!(DrmPendingEvent, link))
                    .cast::<DrmPendingEvent>();
                (*file_priv).event_space += (*(*e).event).length as i32;
                list_del(core::ptr::addr_of_mut!((*e).link));
            }
            spin_unlock_irqrestore_raw(core::ptr::addr_of_mut!((*dev).event_lock), flags);

            if e.is_null() {
                if (*dev).unplugged.load(Ordering::Acquire) {
                    ret = -ENODEV as isize;
                    break;
                }
                if ret != 0 {
                    break;
                }

                ret = -EAGAIN as isize;
                break;
            } else {
                let length = (*(*e).event).length as usize;

                let fits = length <= count.saturating_sub(ret as usize);
                let copied = if fits {
                    writer(core::slice::from_raw_parts((*e).event.cast::<u8>(), length))
                } else {
                    0
                };
                if !fits || copied != length as isize {
                    if fits && ret == 0 {
                        ret = if copied < 0 { copied } else { -EFAULT as isize };
                    }
                    spin_lock_irqsave_raw(core::ptr::addr_of_mut!((*dev).event_lock), &mut flags);
                    (*file_priv).event_space -= length as i32;
                    list_add(
                        core::ptr::addr_of_mut!((*e).link),
                        core::ptr::addr_of_mut!((*file_priv).event_list),
                    );
                    spin_unlock_irqrestore_raw(core::ptr::addr_of_mut!((*dev).event_lock), flags);
                    wake_up_interruptible_poll(
                        core::ptr::addr_of_mut!((*file_priv).event_wait),
                        EPOLLIN | EPOLLRDNORM,
                    );
                    break;
                }

                ret += length as isize;
                kfree(e);
            }
        }

        mutex_unlock(core::ptr::addr_of_mut!((*file_priv).event_read_lock));
        ret
    }
}

/// Read current readiness. The host subscribes to event_wait at open.
///
/// # Safety
/// `file_priv` must be a live DRM file for the duration of this call.
pub unsafe fn drm_poll(file_priv: *mut DrmFile) -> u32 {
    const EPOLLIN: u32 = 0x0001;
    const EPOLLRDNORM: u32 = 0x0040;
    const EPOLLERR: u32 = 0x0008;
    const EPOLLHUP: u32 = 0x0010;

    // SAFETY: The caller retains the file, minor and device.
    unsafe {
        let dev = (*(*file_priv).minor).dev;

        let mut mask = 0;
        if events_pending(file_priv) {
            mask |= EPOLLIN | EPOLLRDNORM;
        }
        if (*dev).unplugged.load(Ordering::Acquire) {
            mask |= EPOLLERR | EPOLLHUP;
        }
        mask
    }
}

// upstream: drivers/gpu/drm/drm_file.c drm_event_reserve_init_locked()
#[unsafe(no_mangle)]
/// # Safety
///
/// Caller must hold `dev->event_lock`.
/// `dev`, `file_priv`, `p`, and `e` must be valid, live, non-null pointers.
/// `p` and `e` must point to allocated, properly aligned event structures.
pub unsafe extern "C" fn drm_event_reserve_init_locked(
    _dev: *mut DrmDevice,
    file_priv: *mut DrmFile,
    p: *mut DrmPendingEvent,
    e: *mut DrmEvent,
) -> i32 {
    if file_priv.is_null() || p.is_null() || e.is_null() {
        return -EINVAL;
    }
    // SAFETY: file_priv, p, and e are non-null and valid; caller holds dev.event_lock; links p into file_priv.pending_event_list.
    unsafe {
        if (*file_priv).event_space < (*e).length as i32 {
            return -ENOMEM;
        }
        (*file_priv).event_space -= (*e).length as i32;
        (*p).event = e;
        (*p).file_priv = file_priv;
        list_add_tail(
            core::ptr::addr_of_mut!((*p).pending_link),
            core::ptr::addr_of_mut!((*file_priv).pending_event_list),
        );
        0
    }
}

// upstream: drivers/gpu/drm/drm_file.c drm_event_reserve_init()
#[unsafe(no_mangle)]
/// # Safety
///
/// `dev`, `file_priv`, `p`, and `e` must be valid, live, non-null pointers.
/// `dev->event_lock` will be acquired and released internally.
pub unsafe extern "C" fn drm_event_reserve_init(
    dev: *mut DrmDevice,
    file_priv: *mut DrmFile,
    p: *mut DrmPendingEvent,
    e: *mut DrmEvent,
) -> i32 {
    // SAFETY: dev, file_priv, p, and e are valid; acquires dev.event_lock and reserves event via drm_event_reserve_init_locked.
    unsafe {
        let mut flags: core::ffi::c_ulong = 0;
        spin_lock_irqsave_raw(core::ptr::addr_of_mut!((*dev).event_lock), &mut flags);
        let ret = drm_event_reserve_init_locked(dev, file_priv, p, e);
        spin_unlock_irqrestore_raw(core::ptr::addr_of_mut!((*dev).event_lock), flags);
        ret
    }
}

// upstream: drivers/gpu/drm/drm_file.c drm_event_cancel_free()
#[unsafe(no_mangle)]
/// # Safety
///
/// If non-null, `dev` and `p` must point to a live `DrmDevice` and a previously reserved `DrmPendingEvent`.
/// `p` must not currently be queued on any active event list.
pub unsafe extern "C" fn drm_event_cancel_free(dev: *mut DrmDevice, p: *mut DrmPendingEvent) {
    if p.is_null() {
        return;
    }
    // SAFETY: dev and p are non-null and valid; cancels and frees p under dev.event_lock.
    unsafe {
        let mut flags: core::ffi::c_ulong = 0;
        spin_lock_irqsave_raw(core::ptr::addr_of_mut!((*dev).event_lock), &mut flags);
        if !(*p).file_priv.is_null() {
            (*(*p).file_priv).event_space += (*(*p).event).length as i32;
            list_del(core::ptr::addr_of_mut!((*p).pending_link));
        }
        spin_unlock_irqrestore_raw(core::ptr::addr_of_mut!((*dev).event_lock), flags);
        if !(*p).fence.is_null() {
            drm_kapi::dma_fence::dma_fence_put((*p).fence);
        }
        // The event payload is embedded in the allocation whose base is `p`.
        // Freeing `p->event` separately is an interior-pointer kfree.
        kfree(p);
    }
}

// upstream: drivers/gpu/drm/drm_file.c drm_send_event_helper()
/// # Safety
/// `_dev` must point to a live `DrmDevice`; if `e` is non-null, it must point to an initialized `DrmPendingEvent`.
unsafe fn drm_send_event_helper(_dev: *mut DrmDevice, e: *mut DrmPendingEvent, timestamp: i64) {
    if e.is_null() {
        return;
    }
    // SAFETY: e is non-null and valid; signals fence/completion, moves e to event_list, and wakes event_wait.
    unsafe {
        if !(*e).completion.is_null() {
            if let Some(completion) = (*e).completion.as_ref() {
                completion.complete_all();
            }
            if let Some(rel) = (*e).completion_release {
                rel((*e).completion);
            }
            (*e).completion = core::ptr::null_mut();
        }
        if !(*e).fence.is_null() {
            let fence = (*e).fence;
            if timestamp != 0 {
                // SAFETY: the pending event owns this fence reference until the
                // matching put below; the event timestamp is in CLOCK_MONOTONIC.
                drm_kapi::dma_fence::dma_fence_signal_timestamp(fence, timestamp);
            } else {
                // SAFETY: the pending event owns this fence reference until the
                // matching put below.
                drm_kapi::dma_fence::dma_fence_signal(fence);
            }
            // SAFETY: drm_event_reserve_init() transferred one fence reference
            // to the pending event, which is consumed exactly once here.
            drm_kapi::dma_fence::dma_fence_put(fence);
            (*e).fence = core::ptr::null_mut();
        }
        if (*e).file_priv.is_null() {
            #[cfg(not(test))]
            kfree(e);
            return;
        }
        list_del_init(core::ptr::addr_of_mut!((*e).pending_link));
        list_add_tail(
            core::ptr::addr_of_mut!((*e).link),
            core::ptr::addr_of_mut!((*(*e).file_priv).event_list),
        );
        wake_up(core::ptr::addr_of_mut!((*(*e).file_priv).event_wait));
    }
}

// upstream: drivers/gpu/drm/drm_file.c drm_send_event_timestamp_locked()
#[unsafe(no_mangle)]
/// # Safety
///
/// Caller must hold `dev->event_lock`.
/// `dev` and `e` must be valid, live pointers. `e` must be an initialized pending event;
/// its ownership is transferred into the destination file's event queue.
pub unsafe extern "C" fn drm_send_event_timestamp_locked(
    dev: *mut DrmDevice,
    e: *mut DrmPendingEvent,
    timestamp: i64,
) {
    if e.is_null() {
        return;
    }
    // SAFETY: dev and e satisfy drm_send_event_helper preconditions per caller contract.
    unsafe { drm_send_event_helper(dev, e, timestamp) }
}

// upstream: drivers/gpu/drm/drm_file.c drm_send_event_locked()
#[unsafe(no_mangle)]
/// # Safety
///
/// Caller must hold `dev->event_lock`.
/// `dev` and `e` must point to live, valid objects; `e` must be an initialized pending event.
pub unsafe extern "C" fn drm_send_event_locked(dev: *mut DrmDevice, e: *mut DrmPendingEvent) {
    // SAFETY: dev and e satisfy drm_send_event_timestamp_locked preconditions per caller contract.
    unsafe { drm_send_event_timestamp_locked(dev, e, 0) }
}

// upstream: drivers/gpu/drm/drm_file.c drm_send_event()
#[unsafe(no_mangle)]
/// # Safety
///
/// `dev` and `e` must point to live, valid objects; `dev->event_lock` is acquired internally.
pub unsafe extern "C" fn drm_send_event(dev: *mut DrmDevice, e: *mut DrmPendingEvent) {
    if e.is_null() {
        return;
    }
    // SAFETY: dev and e are non-null and valid; locks dev.event_lock and dispatches e via drm_send_event_helper.
    unsafe {
        let mut flags: core::ffi::c_ulong = 0;
        spin_lock_irqsave_raw(core::ptr::addr_of_mut!((*dev).event_lock), &mut flags);
        drm_send_event_timestamp_locked(dev, e, 0);
        spin_unlock_irqrestore_raw(core::ptr::addr_of_mut!((*dev).event_lock), flags);
    }
}

#[cfg(test)]
mod tests {
    use drm_kapi::{
        completion::Completion,
        config::GFP_KERNEL,
        memory::{kfree, kmalloc},
    };

    use super::*;
    use crate::{
        drm_drv_types::DrmDriver,
        drm_drv_upstream::{drm_dev_alloc, drm_dev_put},
        drm_vblank_types::DrmPendingVblankEvent,
    };

    #[test]
    fn open_authentication_follows_capability() {
        crate::test_support::init_runtime();
        // SAFETY: The fixture supplies a valid mock device and allocates each file with
        // the test task policy installed; both files are released before the device.
        unsafe {
            let driver: DrmDriver = core::mem::zeroed();
            let dev = drm_dev_alloc(&driver, core::ptr::null_mut());
            assert!(!dev.is_null());

            let unprivileged = crate::test_support::with_task_policy(false, false, || {
                drm_file_alloc((*dev).primary)
            });
            assert!(!unprivileged.is_null());
            assert!(!(*unprivileged).authenticated.load(Ordering::Relaxed));
            drm_file_free(unprivileged);

            let privileged = crate::test_support::with_task_policy(true, false, || {
                drm_file_alloc((*dev).primary)
            });
            assert!(!privileged.is_null());
            assert!((*privileged).authenticated.load(Ordering::Relaxed));
            drm_file_free(privileged);

            drm_dev_put(dev);
        }
    }

    /// # Safety
    /// `completion` must point to a live `Completion` instance.
    unsafe extern "C" fn assert_completion_signaled_before_release(completion: *mut Completion) {
        assert!(!completion.is_null());
        // SAFETY: completion is non-null and points to a live Completion instance.
        assert!(unsafe { &*completion }.is_done());
    }

    #[test]
    fn cancel_free_releases_pending_event_allocation_not_embedded_payload() {
        crate::test_support::init_runtime();
        // SAFETY: test exercises mock device, file, and pending event allocation and cancel/free.
        unsafe {
            let driver: DrmDriver = core::mem::zeroed();
            let dev = drm_dev_alloc(&driver, core::ptr::null_mut());
            assert!(!dev.is_null());
            let file_priv = drm_file_alloc((*dev).primary);
            assert!(!file_priv.is_null());

            let event = kmalloc(core::mem::size_of::<DrmPendingVblankEvent>(), GFP_KERNEL)
                .cast::<DrmPendingVblankEvent>();
            assert!(!event.is_null());
            core::ptr::write_bytes(event, 0, 1);
            let event_data = core::ptr::addr_of_mut!((*event).event.base) as *mut DrmEvent;
            (*event_data).r#type = 0x55;
            (*event_data).length =
                core::mem::size_of::<crate::uapi_drm_types::DrmEventVblank>() as u32;

            assert_eq!(
                drm_event_reserve_init(
                    dev,
                    file_priv,
                    core::ptr::addr_of_mut!((*event).base),
                    core::ptr::addr_of_mut!((*event).event.base) as *mut DrmEvent,
                ),
                0
            );
            drm_event_cancel_free(dev, core::ptr::addr_of_mut!((*event).base));
            assert_eq!((*file_priv).event_space, 4096);
            assert!(list_empty(&(*file_priv).pending_event_list));

            drm_file_free(file_priv);
            drm_dev_put(dev);
        }
    }

    #[test]
    fn send_event_completes_commit_before_releasing_completion() {
        crate::test_support::init_runtime();
        // SAFETY: test exercises event completion signalling before callback release.
        unsafe {
            let driver: DrmDriver = core::mem::zeroed();
            let dev = drm_dev_alloc(&driver, core::ptr::null_mut());
            assert!(!dev.is_null());

            let pending = kmalloc(core::mem::size_of::<DrmPendingVblankEvent>(), GFP_KERNEL)
                .cast::<DrmPendingVblankEvent>();
            assert!(!pending.is_null());
            core::ptr::write_bytes(pending, 0, 1);
            let completion = Completion::new();
            (*pending).base.completion = &completion as *const Completion as *mut Completion;
            (*pending).base.completion_release = Some(assert_completion_signaled_before_release);

            drm_send_event(dev, core::ptr::addr_of_mut!((*pending).base));
            assert!(completion.is_done());
            // Host tests leave pending-event storage allocated in send helper;
            // release the same single allocation after observing its signal.
            kfree(pending);
            drm_dev_put(dev);
        }
    }

    #[test]
    fn test_file_alloc_and_events() {
        crate::test_support::init_runtime();
        // SAFETY: test exercises file allocation, event queuing, and draining.
        unsafe {
            let driver: DrmDriver = core::mem::zeroed();
            let dev = drm_dev_alloc(&driver, core::ptr::null_mut());
            assert!(!dev.is_null());
            assert!(!(*dev).primary.is_null());

            let file_priv = drm_file_alloc((*dev).primary);
            assert!(!file_priv.is_null());
            assert_eq!((*file_priv).event_space, 4096);

            let poll_mask = drm_poll(file_priv);
            assert_eq!(poll_mask, 0);

            // Allocate and reserve event 1 (size 32, type 0x11)
            let pe1 = kmalloc(core::mem::size_of::<DrmPendingEvent>(), GFP_KERNEL)
                .cast::<DrmPendingEvent>();
            core::ptr::write_bytes(pe1, 0, 1);
            let e1 = drm_kapi::memory::kzalloc(32, GFP_KERNEL).cast::<DrmEvent>();
            (*e1).r#type = 0x11;
            (*e1).length = 32;
            assert_eq!(drm_event_reserve_init(dev, file_priv, pe1, e1), 0);
            assert_eq!((*file_priv).event_space, 4096 - 32);

            // Allocate and reserve event 2 (size 40, type 0x22)
            let pe2 = kmalloc(core::mem::size_of::<DrmPendingEvent>(), GFP_KERNEL)
                .cast::<DrmPendingEvent>();
            core::ptr::write_bytes(pe2, 0, 1);
            let e2 = drm_kapi::memory::kzalloc(40, GFP_KERNEL).cast::<DrmEvent>();
            (*e2).r#type = 0x22;
            (*e2).length = 40;
            assert_eq!(drm_event_reserve_init(dev, file_priv, pe2, e2), 0);
            assert_eq!((*file_priv).event_space, 4096 - 32 - 40);

            // Still not delivered to event_list, poll returns 0
            assert_eq!(drm_poll(file_priv), 0);

            // Send event 1 and event 2
            drm_send_event(dev, pe1);
            drm_send_event(dev, pe2);

            // Poll now reports readable (EPOLLIN | EPOLLRDNORM = 0x41)
            assert_eq!(drm_poll(file_priv), 0x41);

            // Read events: verify FIFO order (e1 then e2)
            let mut events = alloc::vec::Vec::new();
            let nread = drm_read_kernel_to(file_priv, 128, |bytes| {
                events.push((
                    u32::from_ne_bytes(bytes[..4].try_into().unwrap()),
                    bytes.len(),
                ));
                bytes.len() as isize
            });
            assert_eq!(nread, 72);
            assert_eq!(events, [(0x11, 32), (0x22, 40)]);
            assert_eq!((*file_priv).event_space, 4096);
            assert_eq!(
                drm_read_kernel_to(file_priv, 128, |_| unreachable!()),
                -(EAGAIN as isize)
            );
            kfree(e1);
            kfree(e2);

            let pe3 = kmalloc(core::mem::size_of::<DrmPendingEvent>(), GFP_KERNEL)
                .cast::<DrmPendingEvent>();
            core::ptr::write_bytes(pe3, 0, 1);
            let e3 = drm_kapi::memory::kzalloc(24, GFP_KERNEL).cast::<DrmEvent>();
            (*e3).r#type = 0x33;
            (*e3).length = 24;
            assert_eq!(drm_event_reserve_init(dev, file_priv, pe3, e3), 0);

            let pe4 = kmalloc(core::mem::size_of::<DrmPendingEvent>(), GFP_KERNEL)
                .cast::<DrmPendingEvent>();
            core::ptr::write_bytes(pe4, 0, 1);
            let e4 = drm_kapi::memory::kzalloc(24, GFP_KERNEL).cast::<DrmEvent>();
            (*e4).r#type = 0x44;
            (*e4).length = 24;
            assert_eq!(drm_event_reserve_init(dev, file_priv, pe4, e4), 0);
            drm_send_event(dev, pe4);

            drm_file_free(file_priv);
            assert!((*pe3).file_priv.is_null());
            kfree(pe3);
            kfree(e3);
            kfree(e4);
            drm_dev_put(dev);
        }
    }

    #[test]
    fn event_read_requeues_short_or_faulting_writes() {
        crate::test_support::init_runtime();
        // SAFETY: test exercises kernel_writer event requeue and ownership path.
        unsafe {
            let driver: DrmDriver = core::mem::zeroed();
            let dev = drm_dev_alloc(&driver, core::ptr::null_mut());
            let file_priv = drm_file_alloc((*dev).primary);
            let pending = kmalloc(core::mem::size_of::<DrmPendingEvent>(), GFP_KERNEL)
                .cast::<DrmPendingEvent>();
            core::ptr::write_bytes(pending, 0, 1);
            let event = drm_kapi::memory::kzalloc(32, GFP_KERNEL).cast::<DrmEvent>();
            (*event).r#type = 0x78;
            (*event).length = 32;
            assert_eq!(drm_event_reserve_init(dev, file_priv, pending, event), 0);
            drm_send_event(dev, pending);

            for result in [4, -(EFAULT as isize)] {
                assert_eq!(
                    drm_read_kernel_to(file_priv, 64, |_| result),
                    -(EFAULT as isize)
                );
                assert!(!list_empty(&(*file_priv).event_list));
                assert_eq!((*file_priv).event_space, 4096 - 32);
            }
            assert_eq!(drm_read_kernel_to(file_priv, 31, |_| unreachable!()), 0);
            let read = drm_read_kernel_to(file_priv, 64, |bytes| {
                assert_eq!(u32::from_ne_bytes(bytes[..4].try_into().unwrap()), 0x78);
                bytes.len() as isize
            });
            assert_eq!(read, 32);
            assert_eq!((*file_priv).event_space, 4096);
            assert!(list_empty(&(*file_priv).event_list));
            kfree(event);
            drm_file_free(file_priv);
            drm_dev_put(dev);
        }
    }
}
