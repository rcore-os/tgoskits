//! A listener may have one replica per transport shard. A reservation follows
//! the child through SYN_RECV and the accept queue, including error teardown.
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

use super::{Error, R};

pub struct Backlog {
    limit: AtomicUsize,
    occupied: AtomicUsize,
}

impl Backlog {
    pub fn new(limit: usize) -> Self {
        Self {
            limit: AtomicUsize::new(limit.max(1)),
            occupied: AtomicUsize::new(0),
        }
    }

    /// Reducing the limit does not discard children already queued.
    pub fn set_limit(&self, limit: usize) {
        self.limit.store(limit.max(1), Ordering::Release);
    }

    pub(super) fn reserve(self: &Arc<Self>) -> R<Reservation> {
        self.occupied
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < self.limit.load(Ordering::Acquire)).then(|| count + 1)
            })
            .map_err(|_| Error::NoBuffer)?;
        Ok(Reservation(self.clone()))
    }
}

pub(super) struct Reservation(Arc<Backlog>);

impl Drop for Reservation {
    fn drop(&mut self) {
        self.0.occupied.fetch_sub(1, Ordering::Release);
    }
}
