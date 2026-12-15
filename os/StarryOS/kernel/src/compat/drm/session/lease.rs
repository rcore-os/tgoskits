// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! DRM display resource leasing implementation.
//!
//! Provides support for leasing subsets of display resources (CRTCs, planes,
//! and connectors) from a primary DRM master to secondary lessee processes,
//! enabling independent control over separate display outputs.

use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use linux_drm_uapi::uapi_drm_consts::{
    DRM_MODE_OBJECT_CONNECTOR, DRM_MODE_OBJECT_CRTC, DRM_MODE_OBJECT_PLANE,
};

use crate::compat::drm::{
    display::{
        crtc_types::DrmCrtc,
        mode_object::{drm_mode_object_find, drm_mode_object_put},
        mode_object_types::DrmModeObject,
    },
    runtime::{
        config::{EBUSY, EINVAL, ENOMEM, err_ptr, is_err, ptr_err},
        list::{list_add_tail, list_del},
        mutex::{mutex_lock, mutex_unlock},
        types::ListHead,
    },
    session::{
        auth::{drm_file_get_master, drm_master_create, drm_master_get, drm_master_put},
        auth_types::DrmMaster,
        device_types::DrmDevice,
        file::OpenFile,
        file_types::{ClientCapability, DrmFile},
    },
};

const EACCES: i32 = 13;
const ENOENT: i32 = 2;

/// Holds one master reference until it is transferred to a new session.
/// Closing an unpublished lease removes it from the lessor's registry.
pub struct PendingLease(*mut DrmMaster);

impl PendingLease {
    pub fn id(&self) -> u32 {
        // SAFETY: The lease owns the master and its immutable ID.
        unsafe { (*self.0).lessee_id as u32 }
    }

    /// # Safety
    /// The session must be a fresh, unpublished open on the lessor's minor.
    pub unsafe fn attach(mut self, session: &mut crate::compat::drm::session::file::OpenFile) {
        let file = session.as_ptr();
        // SAFETY: The new file has no observers. Transfer our reference in
        // place of its initial master before the VFS publishes the fd.
        unsafe {
            drm_master_put(&raw mut (*file).master);
            (*file).master = core::mem::take(&mut self.0);
            (*file).is_master.store(true, Ordering::Relaxed);
            (*file).authenticated.store(true, Ordering::Relaxed);
        }
    }
}

impl Drop for PendingLease {
    fn drop(&mut self) {
        // SAFETY: This is either our reference or null after transfer.
        unsafe { drm_master_put(&mut self.0) };
    }
}

#[inline]
fn master_from_lessee_list(node: *mut ListHead) -> *mut DrmMaster {
    node.cast::<u8>()
        .wrapping_sub(core::mem::offset_of!(DrmMaster, lessee_list))
        .cast::<DrmMaster>()
}

/// Derives the enclosing `DrmCrtc` pointer from its embedded `head` member.
#[inline]
fn crtc_from_head(node: *mut ListHead) -> *mut DrmCrtc {
    node.cast::<u8>()
        .wrapping_sub(core::mem::offset_of!(DrmCrtc, head))
        .cast::<DrmCrtc>()
}

/// Traverses direct child lessees attached to `lessor`.
///
/// # Safety
/// `lessor` must point to a live `DrmMaster`. Caller must hold `mode_config.registry_mutex`
/// to protect list iteration against concurrent modification.
unsafe fn for_each_lessee<F>(lessor: *mut DrmMaster, mut f: F)
where
    F: FnMut(*mut DrmMaster) -> bool,
{
    // SAFETY: `lessor` is live and callers synchronize list traversal with `registry_mutex`.
    unsafe {
        let head = core::ptr::addr_of_mut!((*lessor).lessees);
        let mut curr = (*head).next;
        while curr != head && !curr.is_null() {
            let lessee = master_from_lessee_list(curr);
            let next_node = (*curr).next;
            if !f(lessee) {
                break;
            }
            curr = next_node;
        }
    }
}

/// Locates the root owner of the lease hierarchy by traversing up `lessor` links.

/// # Safety
/// If `master` is non-null, it must point to an initialized `DrmMaster`.
pub unsafe extern "C" fn drm_lease_owner(mut master: *mut DrmMaster) -> *mut DrmMaster {
    if master.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `master` is non-null. We traverse upward along `lessor` links
    // until reaching the root master whose `lessor` pointer is null.
    unsafe {
        while !(*master).lessor.is_null() {
            master = (*master).lessor;
        }
        master
    }
}

/// Looks up a lessee master by its ID within the lease tree of `master`.
///
/// # Safety
/// `master` must be a valid pointer and caller must hold `mode_config.registry_mutex`.
unsafe fn find_lessee_master(master: *mut DrmMaster, lessee_id: i32) -> *mut DrmMaster {
    // SAFETY: `master` is valid and caller holds `registry_mutex`.
    unsafe {
        let owner = drm_lease_owner(master);
        if owner.is_null() {
            return core::ptr::null_mut();
        }
        (*owner).lessee_ids.get(lessee_id as u32)
    }
}

/// Checks whether `master` holds access rights to mode object `id`.
///
/// # Safety
/// `master` must point to a live `DrmMaster`.
unsafe fn master_holds_object(master: *mut DrmMaster, id: i32) -> bool {
    // SAFETY: `master` is live. If it is a root master (lessor is null), it owns all objects.
    // Otherwise, membership is determined by searching its sorted lease IDs.
    unsafe {
        if (*master).lessor.is_null() {
            return true;
        }
        (*master)
            .leases
            .as_deref()
            .is_some_and(|ids| ids.binary_search(&(id as u32)).is_ok())
    }
}

/// Determines whether mode object `id` has already been leased out to an active child lessee.
///
/// # Safety
/// `master` must be valid and caller must hold `mode_config.registry_mutex`.
unsafe fn is_object_already_leased(master: *mut DrmMaster, id: i32) -> bool {
    let mut leased = false;
    // SAFETY: `master` is valid and traversal is protected by `registry_mutex`.
    unsafe {
        for_each_lessee(master, |lessee| {
            if master_holds_object(lessee, id) {
                leased = true;
                false
            } else {
                true
            }
        });
    }
    leased
}

/// Checks whether the calling file holds lease access to mode object `id` without acquiring locks.

/// # Safety
/// If `file_priv` is non-null, it must point to an initialized `DrmFile`.
/// Caller must ensure appropriate synchronization for registry lookups (e.g. `registry_mutex` already held).
pub unsafe extern "C" fn _drm_lease_held(file_priv: *mut DrmFile, id: i32) -> bool {
    if file_priv.is_null() {
        return true;
    }
    // SAFETY: `file_priv` is non-null. We retrieve the associated master, check object access,
    // and release the acquired master reference.
    unsafe {
        let mut master = drm_file_get_master(file_priv);
        if master.is_null() {
            return true;
        }
        let held = master_holds_object(master, id);
        drm_master_put(core::ptr::addr_of_mut!(master));
        held
    }
}

/// Checks whether the calling file holds lease access to mode object `id`, acquiring locks as needed.

/// # Safety
/// If `file_priv` is non-null, it must point to an initialized `DrmFile`.
pub unsafe extern "C" fn drm_lease_held(file_priv: *mut DrmFile, id: i32) -> bool {
    if file_priv.is_null() {
        return true;
    }
    // SAFETY: `file_priv` is non-null. If the master is a lessee, we protect the lease lookup
    // with the device `registry_mutex`.
    unsafe {
        let mut master = drm_file_get_master(file_priv);
        if master.is_null() {
            return true;
        }
        if (*master).lessor.is_null() {
            drm_master_put(core::ptr::addr_of_mut!(master));
            return true;
        }

        let mutex_ptr = core::ptr::addr_of_mut!((*(*master).dev).mode_config.registry_mutex);
        mutex_lock(mutex_ptr);
        let held = master_holds_object(master, id);
        mutex_unlock(mutex_ptr);

        drm_master_put(core::ptr::addr_of_mut!(master));
        held
    }
}

/// Filters and remaps a bitmask of possible CRTCs to match the caller's leased view.

/// # Safety
/// If `file_priv` is non-null, it must point to an initialized `DrmFile`.
pub unsafe extern "C" fn drm_lease_filter_crtcs(file_priv: *mut DrmFile, crtcs_in: u32) -> u32 {
    if file_priv.is_null() {
        return crtcs_in;
    }

    // SAFETY: `file_priv` is non-null.
    unsafe {
        let mut master = drm_file_get_master(file_priv);
        if master.is_null() {
            return crtcs_in;
        }

        // An unleased master has full access to all CRTCs
        if (*master).lessor.is_null() {
            drm_master_put(core::ptr::addr_of_mut!(master));
            return crtcs_in;
        }

        let dev = (*master).dev;
        let mutex_ptr = core::ptr::addr_of_mut!((*dev).mode_config.registry_mutex);
        mutex_lock(mutex_ptr);

        let mut crtcs_out = 0u32;
        let mut in_idx = 0u32;
        let mut out_idx = 0u32;

        let crtc_head = core::ptr::addr_of_mut!((*dev).mode_config.crtc_list);
        let mut curr = (*crtc_head).next;
        while curr != crtc_head && !curr.is_null() {
            let crtc = crtc_from_head(curr);
            let crtc_id = (*crtc).base.id as i32;

            if master_holds_object(master, crtc_id) {
                if in_idx < 32 && out_idx < 32 && (crtcs_in & (1u32 << in_idx)) != 0 {
                    crtcs_out |= 1u32 << out_idx;
                }
                out_idx += 1;
            }
            in_idx += 1;
            curr = (*curr).next;
        }

        mutex_unlock(mutex_ptr);
        drm_master_put(core::ptr::addr_of_mut!(master));
        crtcs_out
    }
}

/// Checks and publishes the final lease set atomically, returning an error
/// pointer if any object disappeared, is already leased, or allocation fails.
///
/// # Safety
/// `lessor` must be a referenced root master on a live device. `leases` must
/// be an ordered set of mode object IDs. The caller
/// must not hold `registry_mutex`. Success transfers the set; failure leaves it owned
/// by the caller.
unsafe fn create_lessee_master(lessor: *mut DrmMaster, leases: &mut Vec<u32>) -> *mut DrmMaster {
    // SAFETY: The caller owns the unpublished set and retains `lessor` and its
    // device. `registry_mutex` protects all published object/lease lookups through
    // publication, excluding concurrent creation, destruction and revocation.
    unsafe {
        let dev = (*lessor).dev;
        let lessee = drm_master_create(dev);
        if lessee.is_null() {
            return err_ptr(-ENOMEM);
        }

        let mutex_ptr = core::ptr::addr_of_mut!((*dev).mode_config.registry_mutex);
        mutex_lock(mutex_ptr);

        let result = (|| {
            for &object in leases.iter() {
                if (*dev).mode_config.objects.get(object).is_null() {
                    return Err(-ENOENT);
                }
                if is_object_already_leased(lessor, object as i32) {
                    return Err(-EBUSY);
                }
            }

            let owner = drm_lease_owner(lessor);
            let id_alloc = (*owner).lessee_ids.insert(lessee)?;
            (*lessee).lessee_id = id_alloc;
            (*lessee).lessor = drm_master_get(lessor);
            (*lessee).leases = Some(core::mem::take(leases).into_boxed_slice());
            list_add_tail(
                core::ptr::addr_of_mut!((*lessee).lessee_list),
                core::ptr::addr_of_mut!((*lessor).lessees),
            );
            Ok(())
        })();

        mutex_unlock(mutex_ptr);
        if let Err(error) = result {
            // Destruction can acquire `registry_mutex`, so drop the unpublished
            // master only after unlocking. The caller still owns `leases`.
            let mut lessee = lessee;
            drm_master_put(core::ptr::addr_of_mut!(lessee));
            err_ptr(error)
        } else {
            lessee
        }
    }
}

/// Unregisters and cleans up leasing structures associated with `master`.

/// # Safety
/// If `master` is non-null, it must point to an allocated `DrmMaster` being destroyed.
pub unsafe extern "C" fn drm_lease_destroy(master: *mut DrmMaster) {
    if master.is_null() {
        return;
    }
    // SAFETY: `master` is non-null. We unregister the lessee ID and unlink from lessor's list.
    unsafe {
        let mut lessor = (*master).lessor;
        if lessor.is_null() {
            return;
        }

        let dev = (*master).dev;
        let mutex_ptr = core::ptr::addr_of_mut!((*dev).mode_config.registry_mutex);
        mutex_lock(mutex_ptr);

        let owner = drm_lease_owner(lessor);
        if !owner.is_null() {
            (*owner).lessee_ids.remove((*master).lessee_id as u32);
        }
        list_del(core::ptr::addr_of_mut!((*master).lessee_list));

        mutex_unlock(mutex_ptr);

        drm_master_put(core::ptr::addr_of_mut!(lessor));
        (*master).lessor = core::ptr::null_mut();
    }
}

/// Recursively empties the lease maps of `top` and all of its descendant lessees.
///
/// # Safety
/// `top` must point to a live `DrmMaster`. Caller must hold `mode_config.registry_mutex`.
unsafe fn revoke_lease_hierarchy(top: *mut DrmMaster) {
    // SAFETY: Recursive traversal of active lessees protected by caller's lock on `registry_mutex`.
    unsafe {
        for_each_lessee(top, |sub_lessee| {
            revoke_lease_hierarchy(sub_lessee);
            true
        });

        (*top).leases = None;
    }
}

/// Revokes all resources leased to `top` and all its subordinate lessees.

/// # Safety
/// If `top` is non-null, it must point to an initialized `DrmMaster`.
pub unsafe extern "C" fn drm_lease_revoke(top: *mut DrmMaster) {
    if top.is_null() {
        return;
    }
    // SAFETY: `top` is non-null. We acquire `registry_mutex` to wipe the lease hierarchy.
    unsafe {
        let dev = (*top).dev;
        let mutex_ptr = core::ptr::addr_of_mut!((*dev).mode_config.registry_mutex);
        mutex_lock(mutex_ptr);
        revoke_lease_hierarchy(top);
        mutex_unlock(mutex_ptr);
    }
}

/// Validates that requested lease objects only comprise allowed display object types,
/// and requires an explicit plane when the client uses universal planes.
///
/// # Safety
/// `objects` must point to an array of `count` valid `DrmModeObject` pointers.
unsafe fn validate_lease_objects(
    count: usize,
    objects: *const *mut DrmModeObject,
    universal_planes: bool,
) -> i32 {
    let mut has_crtc = false;
    let mut has_connector = false;
    let mut has_plane = false;

    for i in 0..count {
        // SAFETY: `i` is within `0..count`, and `objects` points to `count` entries.
        let obj_ptr = unsafe { *objects.add(i) };
        if obj_ptr.is_null() {
            continue;
        }
        // SAFETY: `obj_ptr` is non-null and valid.
        let obj_type = unsafe { (*obj_ptr).r#type };
        match obj_type {
            DRM_MODE_OBJECT_CRTC => has_crtc = true,
            DRM_MODE_OBJECT_CONNECTOR => has_connector = true,
            DRM_MODE_OBJECT_PLANE => has_plane = true,
            _ => return -EINVAL,
        }
    }

    if count > 0 && (!has_crtc || !has_connector || (universal_planes && !has_plane)) {
        return -EINVAL;
    }
    0
}

/// Keep the query order stable and reject duplicate explicit or implicit IDs.
fn insert_lease_object(leases: &mut Vec<u32>, object_id: u32) -> i32 {
    if object_id >= i32::MAX as u32 {
        return -EINVAL;
    }
    let Err(index) = leases.binary_search(&object_id) else {
        return -crate::compat::drm::runtime::config::ENOSPC;
    };
    if leases.try_reserve(1).is_err() {
        return -ENOMEM;
    }
    leases.insert(index, object_id);
    0
}

/// Resolves mode object IDs, checks object type constraints, and records the
/// explicit and implicit IDs into `leases`. Publication rechecks availability.
///
/// # Safety
/// The device and lessor must stay live throughout object resolution.
unsafe fn populate_lease_set(
    dev: *mut DrmDevice,
    lessor_priv: *mut DrmFile,
    leases: &mut Vec<u32>,
    object_ids: &[u32],
) -> i32 {
    let object_count = object_ids.len();
    let mut resolved_objects: alloc::vec::Vec<*mut DrmModeObject> = alloc::vec::Vec::new();
    // Reserve before acquiring object references, so every later push fits
    // and allocation failure follows the caller's unpublished-lease cleanup.
    if resolved_objects.try_reserve_exact(object_count).is_err() {
        return -ENOMEM;
    }
    // SAFETY: The live lessor file owns this atomic. This single snapshot
    // selects both validation and implicit-plane expansion for this request;
    // it does not publish other state, so relaxed ordering is sufficient.
    let universal_planes = unsafe {
        (*lessor_priv)
            .capabilities
            .snapshot()
            .has(ClientCapability::UniversalPlanes)
    };

    // SAFETY: Resolves each requested object ID, enforces lease rules, and populates `leases`.
    unsafe {
        for &obj_id in object_ids {
            let obj = drm_mode_object_find(dev, lessor_priv, obj_id, 0);
            if obj.is_null() {
                for &held in &resolved_objects {
                    drm_mode_object_put(held);
                }
                return -ENOENT;
            }

            resolved_objects.push(obj);
        }

        let validation =
            validate_lease_objects(object_count, resolved_objects.as_ptr(), universal_planes);
        if validation != 0 {
            for &held in &resolved_objects {
                drm_mode_object_put(held);
            }
            return validation;
        }

        let result = (|| {
            for &object in &resolved_objects {
                let ret = insert_lease_object(leases, (*object).id);
                if ret < 0 {
                    return ret;
                }
                if universal_planes || (*object).r#type != DRM_MODE_OBJECT_CRTC {
                    continue;
                }
                // `object` is the base of a referenced CRTC. Its primary and
                // optional cursor planes are fixed while the device is live.
                let crtc = object
                    .cast::<u8>()
                    .sub(core::mem::offset_of!(DrmCrtc, base))
                    .cast::<DrmCrtc>();
                if (*crtc).primary.is_null() {
                    return -EINVAL;
                }
                for plane in [(*crtc).primary, (*crtc).cursor] {
                    if !plane.is_null() {
                        let ret = insert_lease_object(leases, (*plane).base.id);
                        if ret < 0 {
                            return ret;
                        }
                    }
                }
            }
            0
        })();

        for &held in &resolved_objects {
            drm_mode_object_put(held);
        }

        result
    }
}

/// Selects the IDs visible to the current master.
pub enum LeaseQuery {
    Lessees,
    Objects,
}

struct MasterRef(*mut DrmMaster);

impl Drop for MasterRef {
    fn drop(&mut self) {
        // SAFETY: Acquisition took one reference under the file lookup lock.
        unsafe { drm_master_put(&mut self.0) }
    }
}

impl MasterRef {
    /// # Safety
    /// The caller must keep the file alive during lookup.
    unsafe fn acquire(file: *mut DrmFile) -> Result<Self, i32> {
        // SAFETY: The live file serializes replacement with reference acquisition.
        let master = unsafe { drm_file_get_master(file) };
        if master.is_null() {
            Err(-EINVAL)
        } else {
            Ok(Self(master))
        }
    }

    fn with_registry<T>(&self, op: impl FnOnce(*mut DrmMaster, *mut DrmDevice) -> T) -> T {
        // SAFETY: This reference pins the master and its device. The private
        // callbacks only inspect or change registry state and never access user memory.
        unsafe {
            let dev = (*self.0).dev;
            let lock = &raw mut (*dev).mode_config.registry_mutex;
            mutex_lock(lock);
            let result = op(self.0, dev);
            mutex_unlock(lock);
            result
        }
    }
}

impl OpenFile {
    /// Pin the lessor before reading the object list. Nested leases are
    /// rejected without consuming the caller's input.
    pub fn prepare_lease(
        &self,
        read_ids: impl FnOnce() -> Result<Vec<u32>, i32>,
    ) -> Result<PendingLease, i32> {
        // SAFETY: The open session keeps the file alive across input and publication.
        unsafe { prepare_lease(self.as_ptr(), read_ids) }
    }

    /// Return the full count and a bounded prefix from the same snapshot.
    pub fn lease_ids(&self, query: LeaseQuery, limit: u32) -> Result<(u32, Vec<u32>), i32> {
        // SAFETY: The open session retains the file during lookup.
        let master = unsafe { MasterRef::acquire(self.as_ptr()) }?;
        let mut ids = Vec::new();
        loop {
            ids.clear();
            let mut total = 0u32;
            let mut emit = |id| {
                if total < limit && ids.len() < ids.capacity() {
                    ids.push(id);
                }
                total += 1;
            };
            master.with_registry(|owner, dev| {
                // SAFETY: The registry lock protects the hierarchy, object IDs
                // and leased sets. Only scalar IDs escape the critical section.
                unsafe {
                    match query {
                        LeaseQuery::Lessees => for_each_lessee(owner, |child| {
                            if (*child)
                                .leases
                                .as_deref()
                                .is_some_and(|set| !set.is_empty())
                            {
                                emit((*child).lessee_id as u32);
                            }
                            true
                        }),
                        LeaseQuery::Objects if (*owner).lessor.is_null() => {
                            for (id, _) in (*dev).mode_config.objects.published() {
                                emit(id);
                            }
                        }
                        LeaseQuery::Objects => {
                            for &id in (*owner).leases.as_deref().unwrap_or_default() {
                                emit(id);
                            }
                        }
                    }
                }
            });
            let needed = total.min(limit) as usize;
            if ids.len() == needed {
                return Ok((total, ids));
            }
            // Size from the observed registry, never from an unchecked user
            // count. Retry if a concurrent publication grew the next snapshot.
            ids.try_reserve_exact(needed - ids.len())
                .map_err(|_| -ENOMEM)?;
        }
    }

    pub fn revoke_lease(&self, id: u32) -> Result<(), i32> {
        // SAFETY: The open session retains the file during lookup.
        let master = unsafe { MasterRef::acquire(self.as_ptr()) }?;
        master.with_registry(|owner, _| {
            // SAFETY: Lookup, parent check and revocation share the registry lock.
            unsafe {
                let target = find_lessee_master(owner, id as i32);
                if target.is_null() {
                    return Err(-ENOENT);
                }
                if (*target).lessor != owner {
                    return Err(-EACCES);
                }
                revoke_lease_hierarchy(target);
                Ok(())
            }
        })
    }
}

/// # Safety
/// The open session must outlive input collection and publication.
unsafe fn prepare_lease(
    file: *mut DrmFile,
    read_ids: impl FnOnce() -> Result<Vec<u32>, i32>,
) -> Result<PendingLease, i32> {
    // SAFETY: The file remains live, and the master pins its immutable parent.
    let lessor = unsafe { MasterRef::acquire(file) }?;
    // SAFETY: The parent link is immutable while referenced.
    if !unsafe { (*lessor.0).lessor.is_null() } {
        return Err(-EINVAL);
    }
    let ids = read_ids()?;
    let mut leases = Vec::new();
    if !ids.is_empty() {
        // SAFETY: The master retains its device and the input is kernel-owned.
        let error = unsafe { populate_lease_set((*lessor.0).dev, file, &mut leases, &ids) };
        if error != 0 {
            return Err(error);
        }
    }
    // SAFETY: Publication rechecks the object set under the registry lock.
    let master = unsafe { create_lessee_master(lessor.0, &mut leases) };
    if is_err(master) {
        Err(ptr_err(master))
    } else {
        Ok(PendingLease(master))
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;
    use crate::compat::drm::{
        display::mode_object::{DRIVER_MODESET, drm_mode_object_add, drm_mode_object_unregister},
        runtime::config::{EBUSY, is_err, ptr_err},
        session::{
            drv::{drm_dev_alloc, drm_dev_put},
            drv_types::DrmDriver,
            file::{drm_file_alloc, drm_file_free},
        },
    };

    #[test]
    fn test_lease_owner_and_held() {
        // SAFETY: Test setup allocates a mock device and file for verification.
        unsafe {
            let driver: DrmDriver = core::mem::zeroed();
            let dev = drm_dev_alloc(&driver, core::ptr::null_mut());
            let file_priv = drm_file_alloc((*dev).primary);
            let master = (*file_priv).master;

            assert_eq!(drm_lease_owner(master), master);
            assert!(drm_lease_held(file_priv, 42));
            assert!(_drm_lease_held(file_priv, 42));

            drm_file_free(file_priv);
            drm_dev_put(dev);
        }
    }

    #[test]
    fn lease_publication_rechecks_pending_objects() {
        let mut fixture = crate::compat::drm::test_support::TestDrm::new(DRIVER_MODESET);
        fixture.init_registry();
        let dev = fixture.ptr();
        // SAFETY: The fixture owns the device and registry until all masters
        // and the stack-owned mode object have been removed below.
        unsafe {
            let mut master = drm_master_create(dev);
            let mut plane: DrmModeObject = core::mem::zeroed();
            assert_eq!(
                drm_mode_object_add(dev, &mut plane, DRM_MODE_OBJECT_PLANE),
                0
            );
            // Fail the real scratch Vec allocation after the fallible input
            // copy has been allocated. This stack file borrows our live master.
            let mut file = DrmFile::default();
            file.master = master;
            crate::compat::drm::runtime::locks::spin_lock_init(&mut file.master_lookup_lock);
            let objects = [plane.id; 3];
            let refs = crate::compat::drm::runtime::memory::kref_read(&(*master).refcount);
            let (result, rejected, balance) = crate::host_alloc::with_allocation_failure(
                core::alloc::Layout::array::<*mut DrmModeObject>(objects.len()).unwrap(),
                || prepare_lease(&mut file, || Ok(objects.to_vec())).err(),
            );
            assert!(rejected, "the scratch allocation must actually fail");
            assert_eq!(result, Some(-ENOMEM));
            assert_eq!(balance, 0, "the copied input buffer must be freed");
            assert_eq!(
                crate::compat::drm::runtime::memory::kref_read(&(*master).refcount),
                refs
            );
            assert!((*master).lessee_ids.published().next().is_none());

            let mut first = Vec::new();
            let mut pending = Vec::new();
            assert!(insert_lease_object(&mut first, plane.id) >= 0);
            assert!(insert_lease_object(&mut pending, plane.id) >= 0);

            // Both requests built their unpublished object sets before either
            // committed. The second publisher must recheck the final set,
            // including planes added implicitly during request preparation.
            let mut winner = create_lessee_master(master, &mut first);
            assert!(!winner.is_null() && !is_err(winner));
            let loser = create_lessee_master(master, &mut pending);
            assert!(is_err(loser));
            assert_eq!(ptr_err(loser), -EBUSY);
            assert!(master_holds_object(winner, plane.id as i32));
            assert_eq!(pending, [plane.id]);

            drm_master_put(&mut winner);
            let mut retry = create_lessee_master(master, &mut pending);
            assert!(!retry.is_null() && !is_err(retry));
            drm_master_put(&mut retry);
            drm_mode_object_unregister(dev, &mut plane);

            drm_master_put(&mut master);
        }
    }

    #[test]
    fn test_lease_owner_hierarchy() {
        // SAFETY: Testing synthetic hierarchy of DrmMaster pointers without mock hardware.
        unsafe {
            let mut root: DrmMaster = core::mem::zeroed();
            let mut mid: DrmMaster = core::mem::zeroed();
            let mut leaf: DrmMaster = core::mem::zeroed();

            mid.lessor = core::ptr::addr_of_mut!(root);
            leaf.lessor = core::ptr::addr_of_mut!(mid);

            assert_eq!(
                drm_lease_owner(core::ptr::addr_of_mut!(root)),
                core::ptr::addr_of_mut!(root)
            );
            assert_eq!(
                drm_lease_owner(core::ptr::addr_of_mut!(mid)),
                core::ptr::addr_of_mut!(root)
            );
            assert_eq!(
                drm_lease_owner(core::ptr::addr_of_mut!(leaf)),
                core::ptr::addr_of_mut!(root)
            );
        }
    }
}
