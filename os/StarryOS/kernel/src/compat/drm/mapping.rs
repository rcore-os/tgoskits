// SPDX-License-Identifier: MIT
// Copyright 2026 The TGOSKits contributors.
//! Starry VMA lookup for GEM offsets owned by the DRM core.

use alloc::sync::Arc;
use core::ptr::NonNull;

use ax_memory_addr::{MemoryAddr, PhysAddrRange};

use super::{backend::gem, device};
use crate::compat::drm::{
    buffer::{
        gem_mapping::{self, GemPin},
        gem_types::DrmGemObject,
    },
    runtime::config::PAGE_SIZE,
    session::file_types::DrmFile,
};

const NEG_EINVAL: i32 = -crate::compat::drm::runtime::config::EINVAL;
const NEG_ENODEV: i32 = -crate::compat::drm::runtime::config::ENODEV;

/// A VMA pin for the exact GEM object and RDIF allocation backing a mapping.
///
/// Keep this object (normally inside `DeviceMmap`'s `Arc` retainer) until all
/// forked and cloned VMAs have closed. The retained GEM reference prevents
/// object teardown, including its DMA backing or host BAR lease.
pub struct MmapLease {
    physical: PhysAddrRange,
    cached: bool,
    // Drop the pin while the device is still live.
    _gem: GemPin,
    _device: Arc<device::DeviceOwner>,
}

// SAFETY: The lease contains immutable physical metadata and an owned GEM
// reference that pins its backing or BAR lease. The GEM pointer
// has no other dereferences here; its only
// use after construction is the matching final put in Drop.
unsafe impl Send for MmapLease {}
// SAFETY: Shared access only reads immutable range/allocation state. The GEM
// reference count and backing's interior synchronization protect teardown.
unsafe impl Sync for MmapLease {}

impl MmapLease {
    /// Physical range resolved for this already-offset-adjusted request.
    pub fn physical(&self) -> PhysAddrRange {
        self.physical
    }

    /// Whether the device requires a normal cacheable shared-memory mapping.
    pub fn cached(&self) -> bool {
        self.cached
    }
}

/// Resolve a DRM-node mmap offset through the DRM core's VMA offset manager.
///
/// The returned range is offset-adjusted. The caller must retain the lease
/// with the resulting VMA (including clones/fork) instead of applying the
/// synthetic DRM offset a second time.
///
/// # Safety
///
/// `file` must be null or point to a live, properly aligned `DrmFile` that remains open
/// and valid for the duration of this call.
pub unsafe fn mmap(file: *mut DrmFile, offset: u64, length: u64) -> Result<MmapLease, i32> {
    let file = NonNull::new(file).ok_or(NEG_EINVAL)?;
    // SAFETY: The caller holds the open DRM file for this lookup.
    let (pin, relative) = unsafe { gem_mapping::lookup(file, offset, length) }?;
    lease_for_object(pin, relative, length)
}

/// Resolve an exported DRM DMA-BUF mapping without a second synthetic GEM
/// offset table. The fd itself authorizes the object; its provider retains
/// the resulting lease through all VMA clones.
///
/// # Safety
///
/// `obj` must be null or point to a live GEM object reference held by the
/// caller for the duration of this call.
pub unsafe fn mmap_gem_object(
    obj: *mut DrmGemObject,
    offset: u64,
    length: u64,
) -> Result<MmapLease, i32> {
    let object = NonNull::new(obj).ok_or(NEG_EINVAL)?;
    if !offset.is_multiple_of(PAGE_SIZE as u64) || !length.is_multiple_of(PAGE_SIZE as u64) {
        return Err(NEG_EINVAL);
    }
    // SAFETY: The exporting DMA-BUF file pins its object for this callback.
    let pin = unsafe { GemPin::acquire(object) };
    lease_for_object(pin, offset, length)
}

fn lease_for_object(pin: GemPin, offset: u64, length: u64) -> Result<MmapLease, i32> {
    let obj = pin.as_ptr();
    if length == 0 || gem::is_imported(obj) {
        return Err(NEG_EINVAL);
    }
    let mapping = gem::cpu_mapping(obj).ok_or(NEG_ENODEV)?;
    let offset = usize::try_from(offset).map_err(|_| NEG_EINVAL)?;
    let length = usize::try_from(length).map_err(|_| NEG_EINVAL)?;
    // SAFETY: The pin keeps the object's immutable size available.
    let size = unsafe { (*obj).size };
    let end = offset.checked_add(length).ok_or(NEG_EINVAL)?;
    if end > size || end > mapping.physical.size() {
        return Err(NEG_EINVAL);
    }
    let start = mapping
        .physical
        .start
        .checked_add(offset)
        .ok_or(NEG_EINVAL)?;
    Ok(MmapLease {
        physical: PhysAddrRange::from_start_size(start, length),
        cached: mapping.cached,
        _gem: pin,
        _device: device::device().ok_or(NEG_ENODEV)?,
    })
}
