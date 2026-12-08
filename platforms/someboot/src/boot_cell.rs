use core::{cell::UnsafeCell, ops::Deref};

/// Initialized boot data published through the primary-to-secondary CPU startup sequence.
pub(crate) struct BootCell<T>(UnsafeCell<T>);

// SAFETY: mutation requires exclusive access. After publication only shared
// borrows are permitted; T must support both transfer and shared access.
unsafe impl<T: Send + Sync> Sync for BootCell<T> {}

impl<T> BootCell<T> {
    pub(crate) const fn new(value: T) -> Self {
        Self(UnsafeCell::new(value))
    }

    /// # Safety
    /// Only the primary CPU may update this cell, before publishing it to any
    /// concurrent readers. No reference into the cell may survive an update.
    pub(crate) unsafe fn update<R>(&self, update: impl FnOnce(&mut T) -> R) -> R {
        // SAFETY: the caller owns the value exclusively throughout the closure.
        update(unsafe { &mut *self.0.get() })
    }
}

impl<T> Deref for BootCell<T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the cell is initialized statically. Updates require exclusive
        // access and synchronization precedes the first concurrent reader.
        unsafe { &*self.0.get() }
    }
}
