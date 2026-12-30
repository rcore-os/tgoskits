//! Order logical file times independently of later storage completions.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::{FileTime, RawSpinLock, VfsError, VfsResult};

/// Inode-owned state shared by file descriptions, the cache and its provider.
/// No lock is held while the provider performs metadata I/O.
pub struct BufferedFileTimes {
    writes: RawSpinLock<Writes>,
    access_epoch: AtomicU64,
}

#[derive(Default)]
struct Writes {
    sequence: u64,
    pending: Option<PendingWriteTime>,
}

/// The exact logical write observed at the start of a metadata operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PendingWriteTime {
    sequence: u64,
    time: FileTime,
}

impl Default for BufferedFileTimes {
    fn default() -> Self {
        Self {
            writes: RawSpinLock::new_initialized(Writes::default()),
            access_epoch: AtomicU64::new(1),
        }
    }
}

impl BufferedFileTimes {
    /// Publish together with the first dirty bytes of a buffered write.
    /// This operation never invokes a provider or waits for storage.
    pub fn modified(&self, time: FileTime) {
        let mut writes = self.writes.lock_irqsave();
        writes.sequence = writes.sequence.wrapping_add(1);
        writes.pending = Some(PendingWriteTime {
            sequence: writes.sequence,
            time,
        });
    }

    /// Snapshot the latest successful write for stat or persistence.
    pub fn pending(&self) -> Option<PendingWriteTime> {
        self.writes.lock_irqsave().pending
    }

    /// Retire only the completed sample. A redirty at exactly the same clock
    /// value must remain pending for the next writeback.
    pub fn persisted(&self, completed: PendingWriteTime) {
        let mut writes = self.writes.lock_irqsave();
        if writes.pending == Some(completed) {
            writes.pending = None;
        }
    }

    /// A deferred read belongs to one epoch. Zero disallows a deferred
    /// update while the provider is publishing an explicit access time.
    pub fn access_epoch(&self) -> u64 {
        self.access_epoch.load(Ordering::Acquire)
    }

    /// Exclude older closes before any part of this operation can outlive
    /// its caller. Keep the guard with the operation until its final result.
    pub fn begin_access_update(&self) -> VfsResult<AccessTimeUpdate<'_>> {
        let epoch = self.access_epoch.swap(0, Ordering::AcqRel);
        if epoch == 0 {
            return Err(VfsError::WouldBlock);
        }
        Ok(AccessTimeUpdate { times: self, epoch })
    }
}

/// Exclusive access-time publication. Cancellation before publication
/// restores the old epoch. A detached operation keeps its guard.
#[must_use]
pub struct AccessTimeUpdate<'a> {
    times: &'a BufferedFileTimes,
    epoch: u64,
}

impl AccessTimeUpdate<'_> {
    /// The new access time supersedes older reads through every alias.
    pub fn commit(mut self) {
        self.epoch = self.epoch.wrapping_add(1).max(1);
    }
}

impl Drop for AccessTimeUpdate<'_> {
    fn drop(&mut self) {
        self.times.access_epoch.store(self.epoch, Ordering::Release);
    }
}

impl PendingWriteTime {
    /// Time of the logical write, shared by mtime and ctime.
    pub fn time(self) -> FileTime {
        self.time
    }
}
