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

#[derive(PartialEq, Eq)]
enum Phase {
    Active,
    Preparing,
    Draining,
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
        Self(Mutex::new(State {
            phase: Phase::Active,
            publishing: 0,
            filesystems: Vec::new(),
        }))
    }

    pub(crate) fn begin(&self) -> VfsResult<Publication<'_>> {
        self.acquire(None)?;
        Ok(Publication(self))
    }

    pub(crate) fn shutdown(&self, prepare: impl FnOnce() -> VfsResult<()>) -> VfsResult<()> {
        let mut state = self.0.lock();
        match state.phase {
            Phase::Closed => return Ok(()),
            // A publisher can itself call into the filesystem. Do not wait
            // for it or report success against an incomplete snapshot.
            Phase::Active if state.publishing == 0 => {
                state.phase = Phase::Preparing;
                drop(state);
                if let Err(error) = prepare() {
                    self.0.lock().phase = Phase::Active;
                    return Err(error);
                }
                state = self.0.lock();
            }
            Phase::Retry => {}
            _ => return Err(VfsError::ResourceBusy),
        }
        state.phase = Phase::Draining;
        let mut pending = core::mem::take(&mut state.filesystems);
        drop(state);

        // Even a failed weak upgrade can run a final backend destructor.
        for entry in &mut pending {
            if entry.owner.is_none() {
                entry.owner = entry.weak.upgrade();
            }
        }
        while let Some(entry) = pending.last() {
            if let Some(fs) = &entry.owner
                && let Err(error) = fs.shutdown()
            {
                let mut state = self.0.lock();
                state.filesystems = pending;
                state.phase = Phase::Retry;
                return Err(error);
            }
            pending.pop();
        }
        self.0.lock().phase = Phase::Closed;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
