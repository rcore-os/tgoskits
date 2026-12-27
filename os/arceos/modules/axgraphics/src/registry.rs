use alloc::{sync::Arc, vec::Vec};
use core::num::NonZeroU64;

#[cfg(not(target_has_atomic = "64"))]
use ax_atomic::AtomicExt;
use ax_atomic::{AtomicU64, Ordering};

static NEXT_DEVICE: AtomicU64 = AtomicU64::new(1);

/// Instance identity. A later registration never inherits a previous ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceId(NonZeroU64);

/// Owns registered devices without taking their device-local locks. A caller
/// publishes updates via its registration boundary and takes device references
/// out of that boundary before performing work.
pub struct Registry<T> {
    entries: Vec<(DeviceId, Arc<T>)>,
}

impl<T> Registry<T> {
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// On failure the caller retains the unregistered owner.
    pub fn register(&mut self, owner: T) -> Result<DeviceId, T> {
        if self.entries.try_reserve(1).is_err() {
            return Err(owner);
        }
        let Ok(serial) =
            NEXT_DEVICE.try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        else {
            return Err(owner);
        };
        let id = DeviceId(NonZeroU64::new(serial).expect("device IDs start at one"));
        self.entries.push((id, Arc::new(owner)));
        Ok(id)
    }

    pub fn get(&self, id: DeviceId) -> Option<Arc<T>> {
        self.entries
            .iter()
            .find(|(candidate, _)| *candidate == id)
            .map(|(_, owner)| Arc::clone(owner))
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = (DeviceId, Arc<T>)> + '_ {
        self.entries
            .iter()
            .map(|(id, owner)| (*id, Arc::clone(owner)))
    }
}

impl<T> Default for Registry<T> {
    fn default() -> Self {
        Self::new()
    }
}
