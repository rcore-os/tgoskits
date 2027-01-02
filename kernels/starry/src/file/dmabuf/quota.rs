//! NPU allocation quotas retained by the shared exporter.

use alloc::sync::Arc;
use core::{
    num::NonZeroUsize,
    sync::atomic::{AtomicUsize, Ordering},
};

use ax_lazyinit::LazyLock;
use ax_memory_addr::PAGE_SIZE_4K;
use axfs_ng_vfs::{VfsError, VfsResult};

// Resource policy, not RK3588 hardware limits. Charge full pages and leave
// room for other users of the shared allocator.
const MAX_ALLOCATION_BYTES: usize = 64 * 1024 * 1024;
const MAX_OWNER_BYTES: usize = 256 * 1024 * 1024;
const MAX_OWNER_OBJECTS: usize = 1024;
const MAX_DEVICE_BYTES: usize = 512 * 1024 * 1024;
const MAX_DEVICE_OBJECTS: usize = 4096;

static DEVICE_USAGE: LazyLock<Arc<GemUsage>> =
    LazyLock::new(|| Arc::new(GemUsage::new(MAX_DEVICE_BYTES, MAX_DEVICE_OBJECTS)));

/// Allocation account for one card1 open file description.
pub(crate) struct GemOwner {
    usage: Arc<GemUsage>,
}

impl Default for GemOwner {
    fn default() -> Self {
        Self {
            usage: Arc::new(GemUsage::new(MAX_OWNER_BYTES, MAX_OWNER_OBJECTS)),
        }
    }
}

/// Both charges follow the backing through exports, jobs, and VMAs.
pub(super) struct GemReservation {
    owner: GemCharge,
    _device: GemCharge,
}

impl GemReservation {
    pub(super) fn reserve(owner: &GemOwner, size: usize) -> VfsResult<Self> {
        Self::new(owner, &DEVICE_USAGE, size)
    }

    pub(super) fn bytes(&self) -> NonZeroUsize {
        self.owner.bytes
    }

    fn new(owner: &GemOwner, device: &Arc<GemUsage>, size: usize) -> VfsResult<Self> {
        let bytes = size
            .checked_next_multiple_of(PAGE_SIZE_4K)
            .and_then(NonZeroUsize::new)
            .ok_or(VfsError::InvalidInput)?;
        if bytes.get() > MAX_ALLOCATION_BYTES {
            return Err(VfsError::NoMemory);
        }
        Ok(Self {
            owner: owner.usage.reserve(bytes)?,
            _device: device.reserve(bytes)?,
        })
    }
}

struct GemUsage {
    bytes: AtomicUsize,
    objects: AtomicUsize,
    max_bytes: usize,
    max_objects: usize,
}

impl GemUsage {
    fn reserve(self: &Arc<Self>, bytes: NonZeroUsize) -> VfsResult<GemCharge> {
        // The counters account resources, not publication. A partial charge
        // temporarily overcounts usage and is rolled back before returning.
        self.objects
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(1).filter(|next| *next <= self.max_objects)
            })
            .map_err(|_| VfsError::NoMemory)?;
        if self
            .bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes.get())
                    .filter(|next| *next <= self.max_bytes)
            })
            .is_err()
        {
            self.objects.fetch_sub(1, Ordering::Relaxed);
            return Err(VfsError::NoMemory);
        }
        Ok(GemCharge {
            usage: self.clone(),
            bytes,
        })
    }

    fn new(max_bytes: usize, max_objects: usize) -> Self {
        Self {
            bytes: AtomicUsize::new(0),
            objects: AtomicUsize::new(0),
            max_bytes,
            max_objects,
        }
    }
}

struct GemCharge {
    usage: Arc<GemUsage>,
    bytes: NonZeroUsize,
}

impl Drop for GemCharge {
    fn drop(&mut self) {
        self.usage
            .bytes
            .fetch_sub(self.bytes.get(), Ordering::Relaxed);
        self.usage.objects.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    #[test]
    fn reservation_follows_exports_and_rolls_back_partial_charges() {
        let page = PAGE_SIZE_4K;
        let owner = GemOwner {
            usage: Arc::new(GemUsage::new(2 * page, 1)),
        };
        let peer = GemOwner {
            usage: Arc::new(GemUsage::new(page, 1)),
        };
        let device = Arc::new(GemUsage::new(2 * page, 2));
        let reserve = |owner, bytes| GemReservation::new(owner, &device, bytes);

        assert!(matches!(reserve(&owner, 0), Err(VfsError::InvalidInput)));
        assert!(matches!(
            reserve(&owner, usize::MAX),
            Err(VfsError::InvalidInput)
        ));
        assert!(matches!(
            reserve(&peer, MAX_ALLOCATION_BYTES + 1),
            Err(VfsError::NoMemory)
        ));
        let handle = Arc::new(reserve(&owner, page + 1).unwrap());
        let export = handle.clone();
        drop(handle);
        assert_eq!(export.bytes().get(), 2 * page);
        assert!(matches!(reserve(&owner, 1), Err(VfsError::NoMemory)));
        assert!(matches!(reserve(&peer, 1), Err(VfsError::NoMemory)));
        drop(export);

        // The failed device charge must not have consumed the peer's only slot
        // or any of its byte quota.
        let _peer = reserve(&peer, page).unwrap();
        let _owner = reserve(&owner, page).unwrap();
    }
}
