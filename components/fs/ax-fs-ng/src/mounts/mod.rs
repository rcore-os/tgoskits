//! One shutdown owner for the runtime's boot and dynamic mounts.

use alloc::{sync::Arc, vec::Vec};

use ax_lazyinit::OnceLock;
use axfs_ng_vfs::{Filesystem, FilesystemId, MountAdmission, VfsError, VfsResult, WeakFilesystem};

use crate::os::sync::Mutex;

// Dynamic mounts must not pin a volume after ordinary unmount. Boot mounts
// have an explicit owner even after a pivot. Before the first close, pin ALL
// live instances: a failed child may need its backing instance on retry.
struct Entry {
    id: FilesystemId,
    weak: WeakFilesystem,
    owner: Option<Filesystem>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Active,
    ShuttingDown,
    Retry,
    Closed,
}

struct State {
    phase: Phase,
    publishing: usize,
    filesystems: Vec<Entry>,
}

impl State {
    fn track(&mut self, filesystem: &Filesystem) -> &mut Entry {
        self.filesystems.retain(|entry| entry.weak.is_alive());
        let id = filesystem.id();
        if let Some(index) = self.filesystems.iter().position(|entry| entry.id == id) {
            return &mut self.filesystems[index];
        }
        self.filesystems.push(Entry {
            id,
            weak: filesystem.downgrade(),
            owner: None,
        });
        self.filesystems.last_mut().unwrap()
    }
}

pub(crate) struct MountRegistry(Mutex<State>);

pub(crate) fn registry() -> &'static Arc<MountRegistry> {
    static MOUNTED_FILESYSTEMS: OnceLock<Arc<MountRegistry>> = OnceLock::new();
    MOUNTED_FILESYSTEMS.call_once(|| Arc::new(MountRegistry::new()))
}

impl MountAdmission for MountRegistry {
    fn acquire(&self, filesystem: Option<&Filesystem>) -> VfsResult<()> {
        let mut state = self.0.lock();
        if state.phase != Phase::Active {
            return Err(VfsError::ResourceBusy);
        }
        state.publishing += 1;
        if let Some(fs) = filesystem {
            state.track(fs);
        }
        Ok(())
    }

    fn release(&self) {
        self.0.lock().publishing -= 1;
    }
}

/// Covers construction and boot publication, including cancellation. A
/// prepared tree keeps this reservation through the last fallible pivot step.
pub(crate) struct Publication<'a>(&'a MountRegistry);

impl Drop for Publication<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl Publication<'_> {
    pub(crate) fn track(&self, filesystem: &Filesystem) {
        self.0.0.lock().track(filesystem);
    }

    pub(crate) fn retain(&self, filesystem: &Filesystem) {
        self.0
            .0
            .lock()
            .track(filesystem)
            .owner
            .get_or_insert_with(|| filesystem.clone());
    }
}

impl MountRegistry {
    pub(crate) fn new() -> Self {
        Self(Mutex::new_initialized(State {
            phase: Phase::Active,
            publishing: 0,
            filesystems: Vec::new(),
        }))
    }

    pub(crate) fn begin(&self) -> VfsResult<Publication<'_>> {
        self.acquire(None)?;
        Ok(Publication(self))
    }

    pub(crate) fn flush(&self) -> VfsResult<()> {
        // Keep shutdown out until the last pin drops. The registry lock
        // protects membership only, never backend calls or final destructors.
        let _admission = self.begin()?;
        let snapshot: Vec<_> = self
            .0
            .lock()
            .filesystems
            .iter()
            .rev()
            .map(|entry| entry.weak.clone())
            .collect();
        // A child may dirty its backing filesystem. Pin all live instances
        // before flushing the first child, then visit backing stores last.
        let filesystems: Vec<_> = snapshot.into_iter().filter_map(|fs| fs.upgrade()).collect();
        let mut result = Ok(());
        for filesystem in filesystems {
            result = result.and(filesystem.flush());
        }
        result
    }

    pub(crate) fn prepare_shutdown(
        &self,
        prepare: impl FnOnce() -> VfsResult<()>,
    ) -> VfsResult<FilesystemShutdown<'_>> {
        let mut state = self.0.lock();
        // A publisher can itself call into the filesystem. Do not wait for
        // it or report success against an incomplete snapshot.
        if state.publishing != 0 || state.phase == Phase::ShuttingDown {
            return Err(VfsError::ResourceBusy);
        }
        let shutdown = FilesystemShutdown {
            registry: self,
            pending: core::mem::take(&mut state.filesystems),
            restore: core::mem::replace(&mut state.phase, Phase::ShuttingDown),
        };
        drop(state);
        if shutdown.restore == Phase::Active {
            prepare()?;
        }
        Ok(shutdown)
    }

    pub(crate) fn shutdown(&self, prepare: impl FnOnce() -> VfsResult<()>) -> VfsResult<()> {
        self.prepare_shutdown(prepare)?.commit()
    }
}

/// Exclusive reservation for a filesystem shutdown. Dropping it before
/// commit restores the previous mount admission state without closing a backend.
#[must_use = "dropping the reservation cancels filesystem shutdown"]
pub struct FilesystemShutdown<'a> {
    registry: &'a MountRegistry,
    pending: Vec<Entry>,
    restore: Phase,
}

impl FilesystemShutdown<'_> {
    /// Drains and closes live filesystems in reverse registration order.
    /// Keep workers, devices and IRQs available until this returns success.
    /// On error, some filesystems may already be closed. Do not resume users
    /// or stop devices; a retry starts at the failed filesystem.
    pub fn commit(mut self) -> VfsResult<()> {
        self.restore = Phase::Retry;
        // Even a failed weak upgrade can run a final backend destructor.
        for entry in &mut self.pending {
            if entry.owner.is_none() {
                entry.owner = entry.weak.upgrade();
            }
        }
        while let Some(entry) = self.pending.last() {
            if let Some(fs) = &entry.owner {
                fs.shutdown()?;
            }
            self.pending.pop();
        }
        self.restore = Phase::Closed;
        Ok(())
    }
}

impl Drop for FilesystemShutdown<'_> {
    fn drop(&mut self) {
        let mut state = self.registry.0.lock();
        state.filesystems = core::mem::take(&mut self.pending);
        state.phase = self.restore;
    }
}

#[cfg(test)]
mod tests;
