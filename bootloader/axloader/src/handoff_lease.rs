//! Exclusive ownership of the loader's outgoing firmware handoff.

use core::sync::atomic::{AtomicBool, Ordering};

use someboot::handoff::{HandoffError, HandoffGuard};

static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Keep this alive until the prepared handoff has released its firmware state.
pub(crate) struct HandoffLease(());

impl HandoffLease {
    pub(crate) fn acquire<T>(resources: T) -> Result<HandoffGuard<(T, Self)>, HandoffError> {
        ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| HandoffError::Busy)?;
        // SAFETY: this lease is the sole owner of ACTIVE. Only its destructor
        // releases the slot, after the resources and all publications are gone.
        Ok(unsafe { HandoffGuard::new((resources, Self(()))) })
    }
}

impl Drop for HandoffLease {
    fn drop(&mut self) {
        ACTIVE.store(false, Ordering::Release);
    }
}
