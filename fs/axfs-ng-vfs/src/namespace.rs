use alloc::{boxed::Box, vec::Vec};
use core::{marker::PhantomData, ptr, sync::atomic::Ordering};

use ax_sync::MutexGuard;

use crate::{VfsDomain, VfsError, VfsResult};

/// A borrowed capability for namespace queries in one VFS domain.
///
/// Nested lookups must use this capability rather than opening another
/// transaction. It cannot outlive the guard from which it was borrowed.
#[derive(Clone, Copy)]
pub struct NamespaceAccess<'a> {
    domain: &'a VfsDomain,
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
}

/// Serializes a namespace query with mutations in the same domain.
#[must_use]
pub struct NamespaceRead<'d> {
    domain: &'d VfsDomain,
    _guard: MutexGuard<'d, ()>,
}

impl NamespaceRead<'_> {
    /// Borrows permission to inspect this domain's namespace.
    pub fn access(&self) -> NamespaceAccess<'_> {
        NamespaceAccess {
            domain: self.domain,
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
    deferred: Vec<Box<dyn FnOnce() + 'd>>,
}

impl<'d> NamespaceWrite<'d> {
    /// Borrows permission to inspect this domain during a mutation.
    pub fn access(&self) -> NamespaceAccess<'_> {
        NamespaceAccess {
            domain: self.domain,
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

    /// Opens a read transaction. May sleep; must not be called recursively.
    pub fn read_namespace(&self) -> NamespaceRead<'_> {
        NamespaceRead {
            domain: self,
            _guard: self.namespace.lock(),
        }
    }

    /// Opens a query only if the observed epoch is still current.
    pub fn read_if_epoch(&self, expected: u64) -> VfsResult<NamespaceRead<'_>> {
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
        let prepared_epoch = domain.read_namespace().epoch();
        let mut write = domain.write_if_epoch(prepared_epoch).unwrap();
        assert_eq!(domain.namespace_epoch(), prepared_epoch + 1);
        assert_eq!(unrelated.read_namespace().epoch(), 0);
        assert_eq!(
            write.access().check_domain(&unrelated),
            Err(VfsError::CrossesDevices)
        );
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
