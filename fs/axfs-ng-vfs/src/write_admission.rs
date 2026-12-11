//! Optional cached-write lifetime tracking owned by a filesystem instance.

use crate::{FilesystemOps, VfsError, VfsResult};

/// Counts cached mutations separately from internal filesystem writeback.
///
/// Callers use [`CachedWriteGuard`], not these callbacks directly. An
/// implementation serializes acquisition against closing and wakes drain
/// waiters after release, without retaining its state lock during notification.
pub trait CachedWriteAdmission: Send + Sync {
    /// Counts one operation, or returns an error without changing the count.
    fn acquire(&self) -> VfsResult<()>;

    /// Releases exactly one successful acquisition.
    fn release(&self);
}

/// Retains a filesystem's cached-write admission until a mutation completes.
/// Internal page writeback does not acquire this guard: shutdown must still
/// flush existing dirty pages after preventing new cached mutations.
#[must_use]
pub struct CachedWriteGuard<'a> {
    admission: Option<&'a dyn CachedWriteAdmission>,
}

impl<'a> CachedWriteGuard<'a> {
    /// Enters the optional filesystem boundary before taking file I/O locks.
    /// Returns the admission error unchanged if the filesystem is closing.
    /// A global [`write_admission_frozen`] freeze rejects every cached
    /// mutation first, so user writes fail deterministically inside the kexec
    /// handoff window while internal writeback keeps its guard-free path.
    pub fn acquire(filesystem: &'a dyn FilesystemOps) -> VfsResult<Self> {
        if write_admission_frozen() {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        let admission = filesystem.cached_write_admission();
        if let Some(admission) = admission {
            admission.acquire()?;
        }
        Ok(Self { admission })
    }
}

impl core::fmt::Debug for CachedWriteGuard<'_> {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("CachedWriteGuard")
            .field("tracked", &self.admission.is_some())
            .finish()
    }
}

impl Drop for CachedWriteGuard<'_> {
    fn drop(&mut self) {
        if let Some(admission) = self.admission {
            admission.release();
        }
    }
}

/// Global user-write admission freeze for the irreversible kexec handoff.
///
/// While frozen, [`CachedWriteGuard::acquire`] rejects every cached mutation
/// (buffered writes, truncation, shared-mapping dirtying) with
/// [`VfsError::ReadOnlyFilesystem`]; internal writeback does not acquire the
/// guard, so shutdown still flushes existing dirty pages. Virtual control
/// files bypass the cached-I/O path and keep operating, letting failure
/// recording and test hooks proceed during the window.
static WRITE_ADMISSION_FROZEN: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Freezes user write admission for the handoff window.
pub fn freeze_write_admission() {
    WRITE_ADMISSION_FROZEN.store(true, core::sync::atomic::Ordering::Release);
}

/// Lifts the freeze (used by the control-file rollback hook).
pub fn unfreeze_write_admission() {
    WRITE_ADMISSION_FROZEN.store(false, core::sync::atomic::Ordering::Release);
}

/// Returns whether user write admission is frozen.
pub fn write_admission_frozen() -> bool {
    WRITE_ADMISSION_FROZEN.load(core::sync::atomic::Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;
    use core::any::Any;

    use super::*;
    use crate::{path::ValidatedName, *};

    struct StubFs;
    struct StubNode;

    static STUB_FS: StubFs = StubFs;

    impl FilesystemOps for StubFs {
        fn name(&self) -> &str {
            "stub"
        }
        fn root_dir(&self) -> DirEntry {
            let node: Arc<dyn DirNodeOps> = Arc::new(StubNode);
            DirEntry::new_dir(|_| DirNode::new(node), Reference::root())
        }
        fn stat(&self) -> VfsResult<StatFs> {
            Err(VfsError::InvalidInput)
        }
    }

    impl NodeOps for StubNode {
        fn inode(&self) -> u64 {
            0
        }
        fn metadata(&self) -> VfsResult<Metadata> {
            Err(VfsError::InvalidInput)
        }
        fn update_metadata(&self, _update: MetadataUpdate) -> VfsResult<()> {
            Err(VfsError::InvalidInput)
        }
        fn filesystem(&self) -> &dyn FilesystemOps {
            &STUB_FS
        }
        fn sync(&self, _data_only: bool) -> VfsResult<()> {
            Err(VfsError::InvalidInput)
        }
        fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
            self
        }
    }

    impl DirNodeOps for StubNode {
        fn read_dir(
            &self,
            _cursor: DirectoryCursor,
            _sink: &mut dyn DirEntrySink,
        ) -> VfsResult<usize> {
            Ok(0)
        }
        fn lookup(&self, _name: ValidatedName<'_>) -> VfsResult<DirEntry> {
            Err(VfsError::NotFound)
        }
        fn mut_ops(&self) -> VfsResult<&dyn DirMutOps> {
            Err(VfsError::ReadOnlyFilesystem)
        }
    }

    #[test]
    fn freeze_guard_rejects_cached_write_admission() {
        let fs = StubFs;
        assert!(CachedWriteGuard::acquire(&fs).is_ok());
        freeze_write_admission();
        assert!(write_admission_frozen());
        assert!(matches!(
            CachedWriteGuard::acquire(&fs),
            Err(VfsError::ReadOnlyFilesystem)
        ));
        unfreeze_write_admission();
        assert!(!write_admission_frozen());
        assert!(CachedWriteGuard::acquire(&fs).is_ok());
    }
}
