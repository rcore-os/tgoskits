use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    any::Any,
    fmt,
    sync::atomic::{AtomicU64, Ordering},
};

use ax_sync::{Mutex, RawSpinLock};

use crate::{Filesystem, FilesystemId, FilesystemRegistry, InodeId, TypeMap, VfsResult};

/// Backend-owned reservation keeping an inode's `(FilesystemId, InodeId)`
/// identity stable across dentry or object cache eviction while still linked.
///
/// Implementations must retain only identity metadata (never open file
/// handles, data storage, or strong mount leases) so that final unlink
/// retirement and filesystem unmount proceed without obstruction.
pub trait InodeIdentityReservation: Send + Sync {}

/// Opaque token retaining a node's `(FilesystemId, InodeId)` identity across
/// cache eviction and re-lookup.
///
/// Dropping this token releases the identity reservation. Real inode
/// retirement ([`InodeLifecycleObserver::on_inode_retired`]) and unmount run
/// independently of whether any token is still held.
pub struct InodeIdentityToken {
    _reservation: Arc<dyn InodeIdentityReservation>,
}

impl InodeIdentityToken {
    /// Wraps a backend-owned inode identity reservation.
    pub fn new(reservation: Arc<dyn InodeIdentityReservation>) -> Self {
        Self {
            _reservation: reservation,
        }
    }
}

impl fmt::Debug for InodeIdentityToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("InodeIdentityToken(..)")
    }
}

/// Domain-scoped observer notified when an unlinked inode reaches the end of
/// its live object lifetime (zero links and no remaining live references),
/// before its inode number can be recycled by the filesystem backend.
pub trait InodeLifecycleObserver: Send + Sync {
    /// Called after an unlinked inode's final reference is released.
    ///
    /// Implementations must not sleep or re-enter VFS namespace locks.
    fn on_inode_retired(&self, filesystem: FilesystemId, inode: InodeId);
}

/// Domain owner's admission boundary for publishing mounts. Called in task
/// context without topology locks. A new instance is supplied for a fresh
/// mount; copied mounts share the original registration.
pub trait MountAdmission: Send + Sync {
    /// Reserve publication before any filesystem callbacks. On success the
    /// owner may track the instance weakly, including during preparation.
    fn acquire(&self, filesystem: Option<&Filesystem>) -> VfsResult<()>;
    /// Finish or abandon one admitted publication.
    fn release(&self);
}

pub(crate) struct MountPermit<'a>(Option<&'a dyn MountAdmission>);

impl Drop for MountPermit<'_> {
    fn drop(&mut self) {
        if let Some(owner) = self.0 {
            owner.release();
        }
    }
}

/// Owns the identifiers and synchronization of one VFS instance.
///
/// Namespace clones share the domain so mount propagation can update related
/// namespaces under the same lock.
pub struct VfsDomain {
    pub(crate) id: u64,
    filesystem_types: FilesystemRegistry,
    mount_admission: Option<Arc<dyn MountAdmission>>,
    extensions: RawSpinLock<TypeMap>,
    inode_observers: RawSpinLock<Vec<Weak<dyn InodeLifecycleObserver>>>,
    /// Acquired before topology, native filesystem, and short node locks.
    pub(crate) namespace: Mutex<()>,
    pub(crate) namespace_epoch: AtomicU64,
    /// Acquired before node-local locks for topology mutations.
    pub(crate) topology: Mutex<()>,
    topology_version: AtomicU64,
    pub(crate) next_filesystem_id: AtomicU64,
    pub(crate) next_mount_id: AtomicU64,
    pub(crate) next_namespace_id: AtomicU64,
    pub(crate) next_device_number: AtomicU64,
    pub(crate) next_peer_group: AtomicU64,
    pub(crate) next_synthetic_inode: AtomicU64,
}

impl VfsDomain {
    /// Allocates an independent VFS domain.
    pub fn new() -> Arc<Self> {
        Self::with_mount_admission(None)
    }

    /// Allocates a domain with an optional lifecycle owner shared by all its
    /// namespaces. Standalone root construction does not publish a mount.
    pub fn with_mount_admission(mount_admission: Option<Arc<dyn MountAdmission>>) -> Arc<Self> {
        static NEXT_DOMAIN_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_DOMAIN_ID
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("VFS domain identity space exhausted");
        Arc::new(Self {
            id,
            filesystem_types: FilesystemRegistry::default(),
            mount_admission,
            extensions: RawSpinLock::new_initialized(TypeMap::new()),
            inode_observers: RawSpinLock::new_initialized(Vec::new()),
            namespace: Mutex::new_initialized(()),
            namespace_epoch: AtomicU64::new(0),
            topology: Mutex::new_initialized(()),
            topology_version: AtomicU64::new(1),
            next_filesystem_id: AtomicU64::new(1),
            next_mount_id: AtomicU64::new(1),
            next_namespace_id: AtomicU64::new(1),
            next_device_number: AtomicU64::new(1),
            next_peer_group: AtomicU64::new(1),
            next_synthetic_inode: AtomicU64::new(1_u64 << 63),
        })
    }

    pub(crate) fn admit_mount(
        &self,
        filesystem: Option<&Filesystem>,
    ) -> VfsResult<MountPermit<'_>> {
        let owner = self.mount_admission.as_deref();
        if let Some(owner) = owner {
            owner.acquire(filesystem)?;
        }
        Ok(MountPermit(owner))
    }

    /// Returns the filesystem type registry for this domain.
    pub fn filesystem_types(&self) -> &FilesystemRegistry {
        &self.filesystem_types
    }

    /// Returns caller-owned state scoped to this VFS domain. Initialization
    /// runs under the extension lock, so it must not block.
    pub fn extension<T: Any + Default + Send + Sync>(&self) -> Arc<T> {
        self.extensions
            .lock_irqsave()
            .get_or_insert_with(T::default)
    }

    /// Registers a non-owning observer for domain-wide inode retirement events.
    pub fn register_inode_lifecycle_observer(&self, observer: Weak<dyn InodeLifecycleObserver>) {
        let mut replacement: Vec<Weak<dyn InodeLifecycleObserver>> = Vec::new();
        let mut stale: Vec<Weak<dyn InodeLifecycleObserver>> = Vec::new();
        let mut observer = Some(observer);
        loop {
            let (reserve_target, stale_target) = {
                let mut observers = self.inode_observers.lock_irqsave();
                if observers.len() < observers.capacity() {
                    observers.push(observer.take().expect("observer available"));
                    return;
                }
                let required = observers
                    .len()
                    .checked_add(1)
                    .expect("VFS inode observer table overflow");
                (
                    required.max(observers.capacity().saturating_mul(2)).max(4),
                    observers.len(),
                )
            };

            replacement.reserve(reserve_target.saturating_sub(replacement.len()));
            stale.reserve(stale_target.saturating_sub(stale.len()));

            let mut observers = self.inode_observers.lock_irqsave();
            if observers.len() < observers.capacity() {
                observers.push(observer.take().expect("observer available"));
                drop(observers);
                drop(replacement);
                drop(stale);
                return;
            }
            let required = observers
                .len()
                .checked_add(1)
                .expect("VFS inode observer table overflow");
            if replacement.capacity() < required || stale.capacity() < observers.len() {
                continue;
            }
            for existing in observers.drain(..) {
                if existing.strong_count() != 0 {
                    replacement.push(existing);
                } else {
                    stale.push(existing);
                }
            }
            replacement.push(observer.take().expect("observer available"));
            core::mem::swap(&mut *observers, &mut replacement);
            drop(observers);
            // Drop displaced backing storage and pruned Weak handles outside the
            // IRQ-save spinlock so deallocation runs with IRQs enabled.
            drop(replacement);
            drop(stale);
            return;
        }
    }

    /// Notifies registered observers that an unlinked inode has reached zero
    /// links and zero live references, before its inode number can be reused.
    ///
    /// Callers must invoke this outside backend and VFS namespace locks.
    pub fn notify_inode_retired(&self, filesystem: FilesystemId, inode: InodeId) {
        let live = snapshot_live_weak(&self.inode_observers);
        for observer in live {
            observer.on_inode_retired(filesystem, inode);
        }
    }

    pub(crate) fn topology_changed(&self) {
        self.topology_version.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn topology_version(&self) -> u64 {
        self.topology_version.load(Ordering::Acquire)
    }
}

impl fmt::Debug for VfsDomain {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VfsDomain")
            .field("topology_version", &self.topology_version())
            .finish_non_exhaustive()
    }
}

fn snapshot_live_weak<T: ?Sized>(registry_lock: &RawSpinLock<Vec<Weak<T>>>) -> Vec<Arc<T>> {
    let mut live = Vec::new();
    let mut stale = Vec::new();
    loop {
        let needed = {
            let registry = registry_lock.lock_irqsave();
            if registry.is_empty() {
                drop(registry);
                drop(stale);
                return live;
            }
            registry.len()
        };

        live.reserve(needed.saturating_sub(live.len()));
        stale.reserve(needed.saturating_sub(stale.len()));

        let mut registry = registry_lock.lock_irqsave();
        if registry.is_empty() {
            drop(registry);
            drop(stale);
            return live;
        }
        if live.capacity() < registry.len() || stale.capacity() < registry.len() {
            continue;
        }

        let mut write = 0;
        for read in 0..registry.len() {
            if let Some(strong) = registry[read].upgrade() {
                live.push(strong);
                if write != read {
                    registry.swap(write, read);
                }
                write += 1;
            }
        }
        while registry.len() > write {
            if let Some(dead) = registry.pop() {
                stale.push(dead);
            }
        }
        drop(registry);
        // Drop pruned Weak handles outside the IRQ-save spinlock so any final
        // ArcInner deallocation runs with IRQs enabled.
        drop(stale);
        return live;
    }
}

#[cfg(all(test, feature = "host-test"))]
mod tests {
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::{
        sync::{Arc, Barrier},
        thread,
    };

    use super::*;

    struct CountingObserver(AtomicUsize);

    impl InodeLifecycleObserver for CountingObserver {
        fn on_inode_retired(&self, _filesystem: FilesystemId, _inode: InodeId) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    #[test]
    fn concurrent_observer_registration_and_snapshot_pruning_never_misses_live_observer() {
        let domain = VfsDomain::new();
        let fs_id = FilesystemId::allocate(&domain);
        let pinned = Arc::new(CountingObserver(AtomicUsize::new(0)));
        domain.register_inode_lifecycle_observer(
            Arc::downgrade(&pinned) as Weak<dyn InodeLifecycleObserver>
        );

        let barrier = Arc::new(Barrier::new(5));
        let mut handles = Vec::new();
        for tid in 0..3 {
            let domain = domain.clone();
            let barrier = barrier.clone();
            handles.push(thread::spawn(move || {
                barrier.wait();
                for iter in 0..64 {
                    let ephemeral = Arc::new(CountingObserver(AtomicUsize::new(0)));
                    domain.register_inode_lifecycle_observer(
                        Arc::downgrade(&ephemeral) as Weak<dyn InodeLifecycleObserver>
                    );
                    if (tid + iter) % 2 == 0 {
                        drop(ephemeral);
                    }
                }
            }));
        }

        const NOTIFY_ROUNDS: usize = 64;
        for tid in 0..2 {
            let domain = domain.clone();
            let barrier = barrier.clone();
            handles.push(thread::spawn(move || {
                barrier.wait();
                for iter in 0..NOTIFY_ROUNDS {
                    domain
                        .notify_inode_retired(fs_id, InodeId::new((tid * 1000 + iter + 1) as u64));
                }
            }));
        }

        for handle in handles {
            handle.join().unwrap();
        }

        assert_eq!(pinned.0.load(Ordering::Acquire), NOTIFY_ROUNDS * 2);

        // One final notification prunes all dropped ephemeral observers while
        // keeping the pinned live observer registered.
        domain.notify_inode_retired(fs_id, InodeId::new(99_999));
        assert_eq!(pinned.0.load(Ordering::Acquire), NOTIFY_ROUNDS * 2 + 1);
        assert_eq!(domain.inode_observers.lock_irqsave().len(), 1);
    }
}
