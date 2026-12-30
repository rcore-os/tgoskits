use alloc::{boxed::Box, vec::Vec};
use core::{cell::RefCell, marker::PhantomData, ptr, sync::atomic::Ordering};

use ax_sync::MutexGuard;

use crate::{VfsDomain, VfsError, VfsResult};

type DeferredAction<'a> = Box<dyn FnOnce() + 'a>;

#[derive(Default)]
struct DeferredOwners(RefCell<Vec<DeferredAction<'static>>>);

impl Drop for DeferredOwners {
    fn drop(&mut self) {
        for action in self.0.get_mut().drain(..) {
            action();
        }
    }
}

/// An optimistic check can inspect only locally synchronized bindings.
/// It cannot call a backend, retire entries or authorize a mutation.
#[derive(Clone, Copy)]
pub(crate) enum BindingCheck<'a> {
    Guarded(NamespaceAccess<'a>),
    Sampled(&'a VfsDomain, u64),
}

impl BindingCheck<'_> {
    pub(crate) fn check_domain(self, domain: &VfsDomain) -> VfsResult<()> {
        match self {
            Self::Guarded(access) => access.check_domain(domain),
            Self::Sampled(expected, _) if ptr::eq(expected, domain) => self.check_epoch(),
            Self::Sampled(..) => Err(VfsError::CrossesDevices),
        }
    }

    // A racing move can change the parent chain while it is being read.
    // Stop at the first changed edge instead of traversing a mixed chain.
    pub(crate) fn check_epoch(self) -> VfsResult<()> {
        if let Self::Sampled(domain, epoch) = self
            && domain.namespace_epoch() != epoch
        {
            return Err(VfsError::WouldBlock);
        }
        Ok(())
    }
}

/// A borrowed capability for namespace queries in one VFS domain.
///
/// Nested lookups must use this capability rather than opening another
/// transaction. It cannot outlive the guard from which it was borrowed.
#[derive(Clone, Copy)]
pub struct NamespaceAccess<'a> {
    domain: &'a VfsDomain,
    retired: &'a DeferredOwners,
    _guard: PhantomData<&'a MutexGuard<'a, ()>>,
}

impl NamespaceAccess<'_> {
    /// Rejects objects belonging to a different VFS domain.
    pub fn check_domain(self, domain: &VfsDomain) -> VfsResult<()> {
        if ptr::eq(self.domain, domain) {
            Ok(())
        } else {
            Err(VfsError::CrossesDevices)
        }
    }

    /// Keeps an owned value alive until after this transaction unlocks.
    pub fn defer_drop<T: 'static>(self, owner: T) {
        self.defer_owned(move || drop(owner));
    }

    pub(crate) fn defer_owned(self, action: impl FnOnce() + 'static) {
        self.retired.0.borrow_mut().push(Box::new(action));
    }
}

/// Serializes a namespace query with mutations in the same domain.
#[must_use]
pub struct NamespaceRead<'d> {
    domain: &'d VfsDomain,
    // Unlock before running the retirement queue (field declaration order).
    _guard: MutexGuard<'d, ()>,
    retired: DeferredOwners,
}

impl NamespaceRead<'_> {
    /// Borrows permission to inspect this domain's namespace.
    pub fn access(&self) -> NamespaceAccess<'_> {
        NamespaceAccess {
            domain: self.domain,
            retired: &self.retired,
            _guard: PhantomData,
        }
    }

    /// Returns the stable epoch of the query.
    pub fn epoch(&self) -> u64 {
        self.domain.namespace_epoch.load(Ordering::Relaxed)
    }
}

/// Serializes mutation and publication in one VFS domain.
///
/// A writer acquires the namespace before the backend or mount graph.
/// External notification and release of retired owners are deferred until
/// after the namespace guard has been released.
#[must_use]
pub struct NamespaceWrite<'d> {
    domain: &'d VfsDomain,
    guard: Option<MutexGuard<'d, ()>>,
    next_epoch: u64,
    deferred: Vec<DeferredAction<'d>>,
    retired: DeferredOwners,
}

impl<'d> NamespaceWrite<'d> {
    /// Borrows permission to inspect this domain during a mutation.
    pub fn access(&self) -> NamespaceAccess<'_> {
        NamespaceAccess {
            domain: self.domain,
            retired: &self.retired,
            _guard: PhantomData,
        }
    }

    /// Schedules owner release or notification after the guard is unlocked.
    ///
    /// Callers must release any nested locks before dropping the writer.
    pub fn defer(&mut self, action: impl FnOnce() + 'd) {
        self.deferred.push(Box::new(action));
    }
}

impl Drop for NamespaceWrite<'_> {
    fn drop(&mut self) {
        self.domain
            .namespace_epoch
            .store(self.next_epoch, Ordering::Release);
        drop(self.guard.take());
        for action in self.deferred.drain(..) {
            action();
        }
    }
}

impl VfsDomain {
    /// Samples the namespace version without blocking. Odd values mean a
    /// writer is active; a sampled value is not a capability.
    pub fn namespace_epoch(&self) -> u64 {
        self.namespace_epoch.load(Ordering::Acquire)
    }

    /// Samples an even namespace epoch without spinning or blocking.
    /// Returns `None` when a namespace writer is currently active.
    pub fn try_stable_epoch(&self) -> Option<u64> {
        let epoch = self.namespace_epoch();
        (epoch & 1 == 0).then_some(epoch)
    }

    /// Samples the version before path selection. Only wait for a writer
    /// if it is already publishing. This grants no access to backend state.
    pub fn stable_epoch(&self) -> u64 {
        // A short publication may finish while we sample. Do not join
        // the sleep queue just to read a version, but bound the wait for
        // preempted writers and backends that need I/O.
        for _ in 0..128 {
            let epoch = self.namespace_epoch();
            if epoch & 1 == 0 {
                return epoch;
            }
            core::hint::spin_loop();
        }
        self.read_namespace().epoch()
    }

    /// Finishes an optimistic observation begun at an even epoch. This
    /// confirms only namespace publication, never dynamic backend state.
    pub fn confirms_epoch(&self, epoch: u64) -> bool {
        // Complete all locally locked observations before the closing sample.
        core::sync::atomic::fence(Ordering::Acquire);
        epoch & 1 == 0 && self.namespace_epoch() == epoch
    }

    /// Opens a read transaction. May sleep; must not be called recursively.
    pub fn read_namespace(&self) -> NamespaceRead<'_> {
        NamespaceRead {
            domain: self,
            _guard: self.namespace.lock(),
            retired: DeferredOwners::default(),
        }
    }

    /// Opens a query only if the observed epoch is still current.
    pub fn read_if_epoch(&self, expected: u64) -> VfsResult<NamespaceRead<'_>> {
        if self.namespace_epoch() != expected {
            return Err(VfsError::WouldBlock);
        }
        let read = self.read_namespace();
        if read.epoch() != expected {
            return Err(VfsError::WouldBlock);
        }
        Ok(read)
    }

    /// Opens a write transaction. May sleep; must not be called recursively.
    pub fn write_namespace(&self) -> NamespaceWrite<'_> {
        let guard = self.namespace.lock();
        let epoch = self.namespace_epoch.load(Ordering::Relaxed);
        self.mark_namespace_write(guard, epoch)
    }

    /// Opens a writer only if the observed stable epoch is still current.
    ///
    /// A failure does not mark a write in progress or advance the epoch.
    pub fn write_if_epoch(&self, expected: u64) -> VfsResult<NamespaceWrite<'_>> {
        if self.namespace_epoch() != expected {
            return Err(VfsError::WouldBlock);
        }
        let guard = self.namespace.lock();
        let epoch = self.namespace_epoch.load(Ordering::Relaxed);
        if epoch != expected {
            return Err(VfsError::WouldBlock);
        }
        Ok(self.mark_namespace_write(guard, epoch))
    }

    fn mark_namespace_write<'d>(
        &'d self,
        guard: MutexGuard<'d, ()>,
        epoch: u64,
    ) -> NamespaceWrite<'d> {
        // Refuse to wrap: an epoch can outlive a guard in a prepared path.
        let next_epoch = epoch.checked_add(2).expect("namespace epoch exhausted");
        // The odd marker precedes publication; readers verify it after
        // acquiring the same mutex, never by trusting an unlocked sample.
        self.namespace_epoch.fetch_add(1, Ordering::AcqRel);
        NamespaceWrite {
            domain: self,
            guard: Some(guard),
            next_epoch,
            deferred: Vec::new(),
            retired: DeferredOwners::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_rejects_stale_admission_and_retires_outside_the_gate() {
        let domain = VfsDomain::new();
        let unrelated = VfsDomain::new();
        struct MustDropUnlocked(alloc::sync::Arc<VfsDomain>);

        impl Drop for MustDropUnlocked {
            fn drop(&mut self) {
                assert!(self.0.namespace.try_lock().is_some());
            }
        }

        let read = domain.read_namespace();
        read.access().defer_drop(MustDropUnlocked(domain.clone()));
        let prepared_epoch = read.epoch();
        drop(read);
        let mut write = domain.write_if_epoch(prepared_epoch).unwrap();
        assert_eq!(domain.namespace_epoch(), prepared_epoch + 1);
        assert_eq!(unrelated.read_namespace().epoch(), 0);
        assert_eq!(
            write.access().check_domain(&unrelated),
            Err(VfsError::CrossesDevices)
        );
        write.access().defer_drop(MustDropUnlocked(domain.clone()));
        write.defer(|| {
            assert_eq!(domain.read_namespace().epoch(), prepared_epoch + 2);
        });
        drop(write);
        assert!(matches!(
            domain.read_if_epoch(prepared_epoch),
            Err(VfsError::WouldBlock)
        ));
        assert!(matches!(
            domain.write_if_epoch(prepared_epoch),
            Err(VfsError::WouldBlock)
        ));
        assert_eq!(domain.read_namespace().epoch(), prepared_epoch + 2);
    }
}
