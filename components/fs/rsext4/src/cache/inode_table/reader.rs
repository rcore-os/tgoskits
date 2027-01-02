//! Cache-only inspection with no device access or wait on the mount owner.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[cfg(all(feature = "std", not(target_os = "none")))]
use hosted::Mutex;

// The mount owner may allocate or clone an entire map while holding this
// mutex. Readers only try once and can fall back to serialized lookup after
// contention, transaction-private visibility, or a cache miss.
#[cfg(not(all(feature = "std", not(target_os = "none"))))]
use crate::sync::mutex::Mutex;

// Standalone tools and fuzzers have no kernel synchronization provider.
#[cfg(all(feature = "std", not(target_os = "none")))]
mod hosted {
    extern crate std;

    use std::sync::{MutexGuard, TryLockError};

    pub(in crate::cache::inode_table) struct Mutex<T>(std::sync::Mutex<T>);

    impl<T> Mutex<T> {
        pub(super) fn new_initialized(value: T) -> Self {
            Self(std::sync::Mutex::new(value))
        }

        pub(in crate::cache::inode_table) fn lock(&self) -> MutexGuard<'_, T> {
            self.0.lock().expect("inode cache poisoned")
        }

        pub(super) fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
            match self.0.try_lock() {
                Ok(guard) => Some(guard),
                Err(TryLockError::WouldBlock) => None,
                Err(TryLockError::Poisoned(_)) => panic!("inode cache poisoned"),
            }
        }
    }
}

use super::*;

pub(super) struct SharedInodes {
    pub(super) entries: Mutex<BTreeMap<InodeCacheKey, CachedInode>>,
    paused: AtomicUsize,
    alive: AtomicBool,
}

impl SharedInodes {
    /// Publishes an initialized cache map behind the provider-selected mutex.
    ///
    /// Later writer operations may allocate, release memory, or copy the whole
    /// map while holding the mutex; the caller-selected provider must allow
    /// those operations and guarantee owner progress.
    pub(super) fn new(entries: BTreeMap<InodeCacheKey, CachedInode>) -> Self {
        Self {
            entries: Mutex::new_initialized(entries),
            paused: AtomicUsize::new(0),
            alive: AtomicBool::new(true),
        }
    }
}

/// Reads complete cached inodes without acquiring the mounted filesystem.
/// Busy, missing, transaction-private and retired state all return `None`.
/// Callers needing an authoritative answer then use their serialized path.
///
/// The underlying mutex may allow callers to wait, but it does not require
/// a sleeping backend. Its writer can allocate, free memory, iterate, or
/// clone the inode map while holding the lock, so the selected backend
/// must be legal for those operations and must let the owner make progress.
#[derive(Clone)]
pub struct InodeCacheReader {
    shared: Arc<SharedInodes>,
}

impl InodeCacheReader {
    /// Copies an existing inode without allocation, waiting, loading or I/O.
    /// The caller must separately retain the inode's allocation lifetime.
    pub fn try_get(&self, inode: InodeNumber) -> Option<Ext4Inode> {
        // A cache read never waits: contention and paused transaction state
        // both defer to the serialized filesystem path.
        let entries = self.shared.entries.try_lock()?;
        if !self.shared.alive.load(Ordering::Acquire)
            || self.shared.paused.load(Ordering::Acquire) != 0
        {
            return None;
        }
        entries.get(&inode).map(|cached| cached.inode)
    }
}

impl core::fmt::Debug for InodeCacheReader {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("InodeCacheReader")
            .field("alive", &self.shared.alive.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

/// Keeps partially updated or rolled-back metadata invisible to readers.
pub(crate) struct CacheReadPause(Arc<SharedInodes>);

impl Drop for CacheReadPause {
    fn drop(&mut self) {
        // All map publications/rollback precede reopening read visibility.
        self.0.paused.fetch_sub(1, Ordering::Release);
    }
}

impl InodeCache {
    /// Creates a read-only view of this owner, not a second metadata cache.
    pub fn reader(&self) -> InodeCacheReader {
        InodeCacheReader {
            shared: self.cache.clone(),
        }
    }

    pub(crate) fn pause_readers(&self) -> CacheReadPause {
        self.cache
            .paused
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                count.checked_add(1)
            })
            .expect("metadata nesting cannot exhaust the address space");
        // A reader that observed zero already owns entries and completes its
        // old snapshot before any mutation can acquire that same map lock.
        CacheReadPause(self.cache.clone())
    }

    pub(crate) fn restore_snapshot(&mut self, snapshot: Self) {
        self.invalidate_all_reads();
        // Keep readers paused across both copies/replacements so they cannot
        // observe a partially restored map. The existing Arc remains the
        // published identity; the temporary snapshot Arc is not installed.
        let entries = core::mem::take(&mut *snapshot.cache.entries.lock());
        let previous = core::mem::replace(&mut *self.cache.entries.lock(), entries);
        self.max_entries = snapshot.max_entries;
        self.access_counter = snapshot.access_counter;
        self.inode_size = snapshot.inode_size;
        // Retain our original Arc and pause depth. Readers must follow the
        // restored contents, not the temporary snapshot owner's identity.
        drop(previous);
    }
}

impl Clone for InodeCache {
    fn clone(&self) -> Self {
        Self {
            // Snapshot cloning copies the complete map while holding the
            // source mutex and initializes an independent destination mutex.
            cache: Arc::new(SharedInodes::new(self.cache.entries.lock().clone())),
            max_entries: self.max_entries,
            access_counter: self.access_counter,
            inode_size: self.inode_size,
            pending_reads: BTreeMap::new(),
        }
    }
}

impl Drop for InodeCache {
    fn drop(&mut self) {
        self.cache.alive.store(false, Ordering::Release);
    }
}
