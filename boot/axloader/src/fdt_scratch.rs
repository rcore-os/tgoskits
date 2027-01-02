//! Non-blocking access to the loader's image-backed FDT scratch space.

use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicBool, Ordering},
};

pub(crate) struct ScratchSlot<T> {
    busy: AtomicBool,
    data: UnsafeCell<T>,
}

// SAFETY: Only the successful claimant can access the data. Release on drop
// publishes its writes to the next Acquire, and T can move between owners.
unsafe impl<T: Send> Sync for ScratchSlot<T> {}

pub(crate) struct ScratchLease<'a, T>(&'a ScratchSlot<T>);

impl<T> ScratchSlot<T> {
    pub(crate) const fn new(data: T) -> Self {
        Self {
            busy: AtomicBool::new(false),
            data: UnsafeCell::new(data),
        }
    }

    pub(crate) fn try_acquire(&self) -> Option<ScratchLease<'_, T>> {
        self.busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        Some(ScratchLease(self))
    }
}

impl<T> ScratchLease<'_, T> {
    pub(crate) fn get_mut(&mut self) -> &mut T {
        // SAFETY: The slot outlives this unique lease. The returned borrow
        // prevents both a second borrow and releasing the lease while in use.
        unsafe { &mut *self.0.data.get() }
    }
}

impl<T> Drop for ScratchLease<'_, T> {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_rejects_reentry_and_releases_after_error() {
        let slot = ScratchSlot::new([0u8; 1]);
        let receive = || -> Result<(), ()> {
            let mut lease = slot.try_acquire().unwrap();
            lease.get_mut()[0] = 42;
            assert!(slot.try_acquire().is_none());
            Err(())
        };
        assert_eq!(receive(), Err(()));
        assert_eq!(slot.try_acquire().unwrap().get_mut()[0], 42);
    }
}
