//! Order logical file times independently of later storage completions.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::{FileTime, RawSpinLock};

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

    /// A deferred access update belongs to this epoch. Zero means no read.
    pub fn access_epoch(&self) -> u64 {
        self.access_epoch.load(Ordering::Acquire)
    }

    /// A committed atime supersedes reads already deferred by any alias.
    pub fn access_updated(&self) {
        let _ = self
            .access_epoch
            .try_update(Ordering::AcqRel, Ordering::Acquire, |epoch| {
                Some(epoch.wrapping_add(1).max(1))
            });
    }
}

impl PendingWriteTime {
    /// Time of the logical write, shared by mtime and ctime.
    pub fn time(self) -> FileTime {
        self.time
    }
}
