// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! GEM handles, global names and ownership of the backing allocation.
//! Mapping permissions and offset allocation live in `gem_mapping`.

use core::{ffi::c_void, ptr::NonNull};

use crate::compat::drm::{
    buffer::{
        dma_buf::dma_buf_put,
        gem_mapping::{GemPin, drm_gem_free_mmap_offset},
        gem_types::DrmGemObject,
    },
    runtime::{
        config::EINVAL,
        memory::{kfree, kref_init, kref_put},
        mutex::{mutex_lock, mutex_unlock},
        types::Kref,
    },
    session::{device_types::DrmDevice, file::OpenFile, file_types::DrmFile},
};

const ENOENT: i32 = 2;

// upstream: drivers/gpu/drm/drm_gem.c drm_gem_object_init()
/// # Safety
///
/// - `dev` must point to a valid, live `DrmDevice`.
/// - `obj` must point to a fresh, default-initialized `DrmGemObject` at its permanent address.
/// - `size` must be page-aligned.
pub unsafe fn drm_gem_object_init(dev: *mut DrmDevice, obj: *mut DrmGemObject, size: usize) {
    if obj.is_null() {
        return;
    }
    // SAFETY: `obj` is checked non-null and caller guarantees exclusive ownership during object initialization; `dev` outlives this object.
    unsafe {
        (*obj).dev = dev;
        kref_init(core::ptr::addr_of_mut!((*obj).refcount));
        (*obj).handle_count = 0;
        (*obj).size = size;
        (*obj).mmap_page = core::sync::atomic::AtomicU64::new(0);
        (*obj).resv = core::ptr::addr_of_mut!((*obj).reservation);
    }
}

// upstream: drivers/gpu/drm/drm_gem.c drm_gem_object_handle_get()
/// # Safety
///
/// The caller pins the object and holds its device's object name lock.
unsafe fn drm_gem_object_handle_get(obj: *mut DrmGemObject) {
    // SAFETY: The lock serializes the first and last handle transitions.
    // All handles together retain one object reference.
    unsafe {
        if (*obj).handle_count == 0 {
            drm_gem_object_get(obj);
        }
        (*obj).handle_count += 1;
    }
}

/// Retain the handle group for a framebuffer, without reviving a closed group.
///
/// # Safety
/// The caller pins the initialized object and does not hold its name lock.
pub unsafe fn drm_gem_object_handle_get_if_exists_unlocked(obj: *mut DrmGemObject) -> bool {
    // SAFETY: The caller pins the object and device. Internal framebuffers
    // may have no device-backed user handle.
    unsafe {
        if obj.is_null() || (*obj).dev.is_null() {
            return false;
        }
        let lock = &raw mut (*(*obj).dev).object_name_lock;
        mutex_lock(lock);
        let exists = (*obj).handle_count != 0;
        if exists {
            drm_gem_object_handle_get(obj);
        }
        mutex_unlock(lock);
        exists
    }
}

// upstream: drivers/gpu/drm/drm_gem.c drm_gem_object_handle_free()
/// # Safety
///
/// `obj` must point to a live `DrmGemObject`. Caller must hold `dev->object_name_lock`.
unsafe fn drm_gem_object_handle_free(obj: *mut DrmGemObject) {
    if !obj.is_null()
        // SAFETY: `obj` is checked non-null; test if global flink name has been assigned.
        && unsafe {
            (*obj).name != 0
        }
    {
        // SAFETY: `obj` is non-null (checked above) and live per this function's `# Safety`, so reading its `dev` field is valid.
        let dev = unsafe { (*obj).dev };
        if !dev.is_null() {
            // SAFETY: `dev` is non-null (checked above) and owns `object_names`; the caller holds `dev->object_name_lock`, which serializes this IDR removal.
            unsafe { (*dev).object_names.remove((*obj).name as u32) };
        }
        // SAFETY: `obj` is valid; clear the assigned flink name.
        unsafe {
            (*obj).name = 0;
        }
    }
}

/// Release the group reference after its last handle and framebuffer retire.
///
/// # Safety
/// The caller transfers one live handle count and does not hold the name lock.
pub unsafe fn drm_gem_object_handle_put_unlocked(obj: *mut DrmGemObject) {
    // SAFETY: Each live handle pins its device through the group reference.
    // Detach the name and export under the lock. Both final puts may invoke
    // driver callbacks and must run after unlocking.
    unsafe {
        if obj.is_null() || (*obj).dev.is_null() {
            return;
        }
        let lock = &raw mut (*(*obj).dev).object_name_lock;
        mutex_lock(lock);
        let Some(count) = (*obj).handle_count.checked_sub(1) else {
            mutex_unlock(lock);
            return;
        };
        (*obj).handle_count = count;
        if count != 0 {
            mutex_unlock(lock);
            return;
        }
        drm_gem_object_handle_free(obj);
        let export = core::ptr::replace(&raw mut (*obj).dma_buf, core::ptr::null_mut());
        mutex_unlock(lock);
        if !export.is_null() {
            dma_buf_put(export.cast());
        }
        drm_gem_object_put(obj);
    }
}

/// A number stays reserved across driver open and close. Only a live slot
/// owns a handle reference and can be looked up by another ioctl.
pub(crate) enum GemHandle {
    Reserved,
    Live(NonNull<DrmGemObject>),
}

/// # Safety
/// The caller transfers one live handle reference and pins its file until
/// the driver and PRIME bookkeeping have all been unwound.
unsafe fn release_handle(id: u32, object: NonNull<DrmGemObject>, file_priv: *mut DrmFile) {
    let obj = object.as_ptr();
    // SAFETY: The transferred reference keeps the object and its functions live.
    if let Some(funcs) = unsafe { (*obj).funcs.as_ref() }
        && let Some(close) = funcs.close
    {
        // SAFETY: `close` was read from the object's live function table, and `obj` and `file_priv` are the two pointers that callback expects.
        unsafe { close(obj, file_priv) };
    }

    // SAFETY: The caller pins the file while the cache detaches its reference.
    unsafe { (*file_priv).prime.remove(id) };

    // SAFETY: Drops the handle's reference on `obj`; this is the last use of `obj` in the release path.
    unsafe { drm_gem_object_handle_put_unlocked(obj) };
}

// upstream: drivers/gpu/drm/drm_gem.c drm_gem_handle_delete()

/// # Safety
///
/// `filp` must point to an open, live `DrmFile` owning the handle table.
pub unsafe extern "C" fn drm_gem_handle_delete(filp: *mut DrmFile, handle: u32) -> i32 {
    if filp.is_null() || handle == 0 {
        return -EINVAL;
    }
    // SAFETY: The caller pins the file, including its synchronized table.
    let table = unsafe { &(*filp).gem_handles };
    let Some(GemHandle::Live(object)) =
        table.update(handle, |slot| core::mem::replace(slot, GemHandle::Reserved))
    else {
        return -EINVAL;
    };
    // SAFETY: Replacing a live slot transfers its reference to this close.
    unsafe { release_handle(handle, object, filp) };
    table.remove(handle);
    0
}

/// # Safety
/// The caller pins the open file and object and transfers the device
/// name lock. The callback runs after driver open but before publication.
pub(crate) unsafe fn create_handle_locked(
    file_priv: *mut DrmFile,
    obj: *mut DrmGemObject,
    prepare: impl FnOnce() -> Result<(), i32>,
) -> Result<u32, i32> {
    // SAFETY: The caller pins both objects and transfers object_name_lock.
    // The handle reference spans the unlocked driver callback.
    unsafe {
        drm_gem_object_handle_get(obj);
        mutex_unlock(core::ptr::addr_of_mut!((*(*obj).dev).object_name_lock));
        let table = &(*file_priv).gem_handles;
        let handle = match table.insert(GemHandle::Reserved) {
            Ok(id) if id <= i32::MAX as u32 => id,
            Ok(id) => {
                table.remove(id);
                drm_gem_object_handle_put_unlocked(obj);
                return Err(-crate::compat::drm::runtime::config::ENOSPC);
            }
            Err(err) => {
                drm_gem_object_handle_put_unlocked(obj);
                return Err(err);
            }
        };

        if let Some(open) = (*obj).funcs.as_ref().and_then(|funcs| funcs.open) {
            let ret = open(obj, file_priv);
            if ret != 0 {
                table.remove(handle);
                drm_gem_object_handle_put_unlocked(obj);
                return Err(ret);
            }
        }

        if let Err(error) = prepare() {
            release_handle(handle, NonNull::new_unchecked(obj), file_priv);
            table.remove(handle);
            return Err(error);
        }

        // Only this opener can publish or remove its reservation.
        table
            .update(handle, |slot| {
                *slot = GemHandle::Live(NonNull::new_unchecked(obj))
            })
            .expect("the file is pinned throughout handle creation");
        Ok(handle)
    }
}

// upstream: drivers/gpu/drm/drm_gem.c drm_gem_handle_create()

/// # Safety
///
/// - `file_priv` must point to an open `DrmFile`.
/// - `obj` must point to a valid, live `DrmGemObject`.
/// - `handlep` must point to a writable `u32` to receive the allocated handle ID.
pub unsafe extern "C" fn drm_gem_handle_create(
    file_priv: *mut DrmFile,
    obj: *mut DrmGemObject,
    handlep: *mut u32,
) -> i32 {
    if file_priv.is_null() || obj.is_null() || handlep.is_null() {
        return -EINVAL;
    }
    // SAFETY: `obj` and `obj->dev` are valid; acquire `object_name_lock` to serialize handle creation.
    unsafe {
        mutex_lock(core::ptr::addr_of_mut!((*(*obj).dev).object_name_lock));
        match create_handle_locked(file_priv, obj, || Ok(())) {
            Ok(id) => {
                *handlep = id;
                0
            }
            Err(error) => error,
        }
    }
}

/// A mapping may start only while this file owns a published handle.
/// Reservations for driver open and close never grant access.
///
/// # Safety
/// The caller pins the open file and the GEM object throughout the check.
pub(crate) unsafe fn has_gem_handle(file: *const DrmFile, object: *const DrmGemObject) -> bool {
    // SAFETY: The file is pinned. The table lock excludes removal while
    // comparing pointers, and each live slot holds a reference to its object.
    unsafe { &(*file).gem_handles }.read(|slots| {
        slots.iter().any(|slot| matches!(slot, Some(GemHandle::Live(obj)) if core::ptr::eq(obj.as_ptr(), object)))
    })
}

fn lookup(slots: &[Option<GemHandle>], handle: u32) -> Option<NonNull<DrmGemObject>> {
    match slots.get(handle.checked_sub(1)? as usize)?.as_ref()? {
        GemHandle::Live(object) => Some(*object),
        GemHandle::Reserved => None,
    }
}

// upstream: drivers/gpu/drm/drm_gem.c drm_gem_object_lookup()

/// # Safety
///
/// `filp` must point to an open `DrmFile`.
/// On success, returns a referenced `DrmGemObject` pointer that caller must release via `drm_gem_object_put`.
pub unsafe extern "C" fn drm_gem_object_lookup(
    filp: *mut DrmFile,
    handle: u32,
) -> *mut DrmGemObject {
    if filp.is_null() || handle == 0 {
        return core::ptr::null_mut();
    }
    // SAFETY: The file is live and the slot retains the object until the
    // lookup takes an independent reference under the same lock.
    unsafe {
        (*filp).gem_handles.read(|slots| {
            let Some(object) = lookup(slots, handle) else {
                return core::ptr::null_mut();
            };
            drm_gem_object_get(object.as_ptr());
            object.as_ptr()
        })
    }
}

impl OpenFile {
    /// Keep the handle private until both the driver and the caller have
    /// finished setup. A failed preparation unwinds the matching driver open.
    pub fn publish_handle(
        &self,
        pin: &GemPin,
        prepare: impl FnOnce() -> Result<(), i32>,
    ) -> Result<u32, i32> {
        let file = self.as_ptr();
        let object = pin.as_ptr();
        // SAFETY: Both arguments are pinned. Reject objects from a different
        // device before transferring the device name lock to handle creation.
        unsafe {
            let dev = (*(*file).minor).dev;
            if (*object).dev != dev {
                return Err(-EINVAL);
            }
            mutex_lock(&raw mut (*dev).object_name_lock);
            create_handle_locked(file, object, prepare)
        }
    }

    /// Remove this file's handle, leaving other handles and VMAs intact.
    pub fn close_handle(&self, handle: u32) -> Result<(), i32> {
        // SAFETY: The file stays alive through the final driver callback.
        let status = unsafe { drm_gem_handle_delete(self.as_ptr(), handle) };
        if status == 0 { Ok(()) } else { Err(status) }
    }

    /// Publish a shareable name while at least one handle still exists.
    pub fn flink(&self, handle: u32) -> Result<u32, i32> {
        let pin = GemPin::lookup(self, handle).ok_or(-ENOENT)?;
        // SAFETY: The file retains the device and pin retains the object.
        unsafe { flink_name(pin.as_ptr()) }
    }

    /// Import a device-local name into this file's handle table.
    pub fn open_name(&self, name: u32) -> Result<(u32, u64), i32> {
        // SAFETY: The session pins both the file and its device.
        unsafe { open_name(self.as_ptr(), name) }
    }
}

/// # Safety
/// The caller holds a lookup reference and keeps the device alive.
unsafe fn flink_name(obj: *mut DrmGemObject) -> Result<u32, i32> {
    // SAFETY: The object and its parent stay live. The device's name
    // lock protects the name registry and the object's published name.
    unsafe {
        let dev = (*obj).dev;
        let lock = &raw mut (*dev).object_name_lock;
        mutex_lock(lock);
        // The last CLOSE may have won the lock after our lookup.
        let result = if (*obj).handle_count == 0 {
            Err(-ENOENT)
        } else if (*obj).name != 0 {
            Ok((*obj).name as u32)
        } else {
            (*dev).object_names.insert(obj).map(|name| {
                (*obj).name = name;
                name as u32
            })
        };
        mutex_unlock(lock);
        result
    }
}

/// # Safety
/// The caller must keep the file, minor and device alive.
unsafe fn open_name(file: *mut DrmFile, name: u32) -> Result<(u32, u64), i32> {
    // SAFETY: The registry lock protects lookup until handle creation takes
    // its own reference and releases the lock. The pin covers driver callbacks.
    unsafe {
        let dev = (*(*file).minor).dev;
        let lock = &raw mut (*dev).object_name_lock;
        mutex_lock(lock);
        let Some(object) = NonNull::new((*dev).object_names.get(name)) else {
            mutex_unlock(lock);
            return Err(-ENOENT);
        };
        let pin = GemPin::acquire(object);
        let handle = create_handle_locked(file, pin.as_ptr(), || Ok(()))?;
        Ok((handle, (*pin.as_ptr()).size as u64))
    }
}

/// # Safety
/// The file is exclusively owned by failed open or final close. No ioctl
/// may still be creating or deleting a handle.
pub(crate) unsafe fn release_handles(file: *mut DrmFile) {
    // SAFETY: The caller retains the file until all callbacks have returned.
    let handles = unsafe { (*file).gem_handles.drain() };
    for (id, slot) in handles {
        if let GemHandle::Live(object) = slot {
            // SAFETY: Each detached live slot transfers one handle reference.
            unsafe { release_handle(id, object, file) };
        }
    }
}

// upstream: drivers/gpu/drm/drm_gem.c drm_gem_object_release()

/// # Safety
///
/// `obj` must point to a valid `DrmGemObject` being torn down whose reference count is zero.
pub unsafe extern "C" fn drm_gem_object_release(obj: *mut DrmGemObject) {
    if obj.is_null() {
        return;
    }
    // SAFETY: `obj` is checked non-null; free the mmap offset if the device is still present.
    unsafe {
        if !(*obj).dev.is_null() {
            drm_gem_free_mmap_offset(obj);
        }
    }
}

// upstream: drivers/gpu/drm/drm_gem.c drm_gem_object_free()

/// # Safety
///
/// `kref` must point to the embedded `refcount` member of a `DrmGemObject` whose reference count reached zero.
pub unsafe extern "C" fn drm_gem_object_free(kref: *mut Kref) {
    let obj = kref
        .cast::<u8>()
        .wrapping_sub(core::mem::offset_of!(DrmGemObject, refcount))
        .cast::<DrmGemObject>();
    // SAFETY: `kref` container offset yields live `obj`; invoke driver `free` callback or release and kfree.
    unsafe {
        if let Some(funcs) = (*obj).funcs.as_ref()
            && let Some(free) = funcs.free
        {
            free(obj);
            return;
        }
        drm_gem_object_release(obj);
        core::ptr::drop_in_place(obj);
        kfree(obj.cast::<c_void>());
    }
}

// upstream: drivers/gpu/drm/drm_gem.c drm_gem_object_get()
#[inline]
/// # Safety
///
/// `obj` must point to a valid, live `DrmGemObject` with a non-zero reference count.
pub unsafe fn drm_gem_object_get(obj: *mut DrmGemObject) {
    if !obj.is_null() {
        // SAFETY: `obj` is checked non-null and caller holds live reference; increment kref.
        unsafe {
            crate::compat::drm::runtime::memory::kref_get(core::ptr::addr_of_mut!((*obj).refcount));
        }
    }
}

// upstream: drivers/gpu/drm/drm_gem.c drm_gem_object_put()
#[inline]
/// # Safety
///
/// `obj` must be null or point to a valid, live `DrmGemObject` with at least one reference owned by caller.
pub unsafe fn drm_gem_object_put(obj: *mut DrmGemObject) {
    if !obj.is_null() {
        // SAFETY: `obj` is checked non-null; decrement kref, releasing via `drm_gem_object_free` when zero.
        unsafe {
            kref_put(
                core::ptr::addr_of_mut!((*obj).refcount),
                drm_gem_object_free,
            );
        }
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;
    use crate::compat::drm::{
        buffer::gem_mapping::mmap_offset,
        runtime::config::{ENOMEM, PAGE_SIZE},
        session::{
            drv::{drm_dev_alloc, drm_dev_put},
            drv_types::DrmDriver,
            file::{drm_file_alloc, drm_file_free},
        },
    };

    #[test]
    fn test_gem_handles_flink_and_mmap() {
        // SAFETY: Test exercises GEM handles, flink, and mmap with valid mock structures.
        unsafe {
            let driver: DrmDriver = core::mem::zeroed();
            let dev = drm_dev_alloc(&driver, core::ptr::null_mut());
            let file_priv = drm_file_alloc((*dev).primary);

            let mut obj_raw = DrmGemObject::default();
            let obj = &mut obj_raw as *mut DrmGemObject;
            drm_gem_object_init(dev, obj, 4096);

            // A failed resource attachment must never expose the reserved
            // slot to lookups, and must return the handle group's reference.
            mutex_lock(&raw mut (*dev).object_name_lock);
            let failed = create_handle_locked(file_priv, obj, || {
                assert!(!has_gem_handle(file_priv, obj));
                Err(-ENOMEM)
            });
            assert_eq!(failed, Err(-ENOMEM));
            assert_eq!((*obj).handle_count, 0);
            assert_eq!(
                crate::compat::drm::runtime::memory::kref_read(&(*obj).refcount),
                1
            );

            // 1. Handle creation and lookup
            let mut handle: u32 = 0;
            assert_eq!(drm_gem_handle_create(file_priv, obj, &mut handle), 0);
            assert_ne!(handle, 0);
            assert_eq!((*obj).handle_count, 1);
            assert!(has_gem_handle(file_priv, obj));

            let looked_up = drm_gem_object_lookup(file_priv, handle);
            assert_eq!(looked_up, obj);
            drm_gem_object_put(looked_up);

            // 2. Flink and open by name
            let name = flink_name(obj).unwrap();
            assert_ne!(name, 0);
            let file_priv2 = drm_file_alloc((*dev).primary);
            let (opened, size) = open_name(file_priv2, name).unwrap();
            assert_ne!(opened, 0);
            assert_eq!(size, 4096);
            assert_eq!((*obj).handle_count, 2);
            assert!(has_gem_handle(file_priv2, obj));

            // 3. Mmap offset creation
            let offset = mmap_offset(obj).unwrap();
            assert_ne!(offset, 0);
            assert_eq!(mmap_offset(obj), Ok(offset));
            let file = NonNull::new(file_priv2).unwrap();
            let page = PAGE_SIZE as u64;
            assert!(matches!(
                crate::compat::drm::buffer::gem_mapping::lookup(file, offset, 2 * page),
                Err(err) if err == -EINVAL
            ));

            // Closing one alias leaves the other handle's mapping permission intact.
            let mut alias = 0;
            assert_eq!(drm_gem_handle_create(file_priv2, obj, &mut alias), 0);
            assert_ne!(alias, opened);
            assert_eq!(drm_gem_handle_delete(file_priv2, alias), 0);
            let (pin, relative) =
                crate::compat::drm::buffer::gem_mapping::lookup(file, offset, page).unwrap();
            assert_eq!(relative, 0);

            // Losing the last handle blocks new mappings but preserves old pins.
            assert_eq!(drm_gem_handle_delete(file_priv2, opened), 0);
            assert!(matches!(
                crate::compat::drm::buffer::gem_mapping::lookup(file, offset, page),
                Err(err) if err == -crate::compat::drm::runtime::config::EACCES
            ));
            assert!(has_gem_handle(file_priv, obj));
            drm_gem_free_mmap_offset(obj);
            assert!(matches!(
                crate::compat::drm::buffer::gem_mapping::lookup(file, offset, page),
                Err(err) if err == -EINVAL
            ));
            assert_eq!(drm_gem_handle_delete(file_priv, handle), 0);
            // FLINK looked up the object before the last CLOSE. The pin
            // retains storage but no longer confers the right to publish it.
            assert_eq!(flink_name(pin.as_ptr()), Err(-ENOENT));
            assert_eq!(open_name(file_priv2, name), Err(-ENOENT));
            assert_eq!((*obj).name, 0);
            assert_eq!((*obj).handle_count, 0);
            assert_eq!(pin.as_ptr(), obj);
            assert_eq!(
                crate::compat::drm::runtime::memory::kref_read(&(*obj).refcount),
                2
            );
            drop(pin);
            // Both files closed their handles. Only the creator still owns the object.
            assert_eq!(
                crate::compat::drm::runtime::memory::kref_read(&(*obj).refcount),
                1
            );

            drm_file_free(file_priv2);
            drm_file_free(file_priv);
            drm_gem_object_release(obj);
            drm_dev_put(dev);
        }
    }
}
