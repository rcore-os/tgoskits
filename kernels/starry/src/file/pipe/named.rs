//! FIFO and anonymous pipe reopens share endpoint accounting and rendezvous.

use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
};
use core::ops::Bound::{Excluded, Unbounded};

use linux_raw_sys::general::{
    O_ACCMODE, O_APPEND, O_DIRECT, O_NONBLOCK, O_RDONLY, O_RDWR, O_WRONLY,
};

use super::{Pipe, PipeAccess, PipeState, Shared};
use crate::{
    StarryError, StarryResult,
    file::{File, InodeKey},
    sync::Mutex,
    task::UserTaskRef,
};

// The inode remains pinned by each opening/open file description. Weak entries
// never retain a buffer after the last endpoint and pending open have gone away.
struct FifoRegistry {
    channels: BTreeMap<InodeKey, Weak<Shared>>,
    cleanup_after: Option<InodeKey>,
}

impl FifoRegistry {
    fn live_channel(&self, key: InodeKey) -> Option<Arc<Shared>> {
        self.channels.get(&key).and_then(Weak::upgrade)
    }

    fn prune_stale(&mut self) {
        // Inspect two entries per open, advancing even past live channels.
        // This bounds lock work without allowing one long-lived first entry
        // to permanently shield all later stale entries from reclamation.
        for _ in 0..2 {
            let candidate = self
                .cleanup_after
                .and_then(|key| self.channels.range((Excluded(key), Unbounded)).next())
                .or_else(|| self.channels.first_key_value())
                .map(|(key, shared)| (*key, shared.strong_count() == 0));
            let Some((key, stale)) = candidate else {
                self.cleanup_after = None;
                break;
            };
            self.cleanup_after = Some(key);
            if stale {
                self.channels.remove(&key);
            }
        }
    }
}

static FIFOS: Mutex<FifoRegistry> = Mutex::new(FifoRegistry {
    channels: BTreeMap::new(),
    cleanup_after: None,
});

fn allocate_fifo_channel() -> StarryResult<Arc<Shared>> {
    let state = PipeState::try_empty().map_err(|_| StarryError::NoMemory)?;
    Ok(Arc::new(Shared::new(state, None)))
}

fn fifo_channel(key: InodeKey) -> StarryResult<Arc<Shared>> {
    {
        let mut registry = FIFOS.lock();
        registry.prune_stale();
        if let Some(shared) = registry.live_channel(key) {
            return Ok(shared);
        }
    }

    // As in Linux fifo_open(), allocate before checking for readers.
    // open_channel checks ENXIO against the selected channel's live state.
    let candidate = allocate_fifo_channel()?;

    // A concurrent open may have published its channel while we allocated.
    // The registry guard drops before any unused candidate.
    let mut registry = FIFOS.lock();
    if let Some(shared) = registry.live_channel(key) {
        return Ok(shared);
    }
    registry.channels.insert(key, Arc::downgrade(&candidate));
    Ok(candidate)
}

impl Pipe {
    pub(crate) fn named_file(&self) -> Option<&Arc<File>> {
        self.named.as_ref()
    }

    /// Opens a FIFO endpoint, publishing it before waiting for its partner.
    pub(crate) fn open_fifo(
        task: &UserTaskRef,
        file: ax_fs_ng::File,
        flags: u32,
    ) -> StarryResult<Self> {
        pipe_access(flags)?;
        let key = InodeKey::for_location(file.location());
        let file = Arc::new(File::new(file, flags)?);
        let shared = fifo_channel(key)?;
        Self::open_channel(Some(task), shared, Some(file), flags)
    }

    pub(super) fn open_channel(
        task: Option<&UserTaskRef>,
        shared: Arc<Shared>,
        named: Option<Arc<File>>,
        flags: u32,
    ) -> StarryResult<Self> {
        let access = pipe_access(flags)?;
        let nonblocking = flags & O_NONBLOCK != 0;
        let is_pipe = named.is_none();
        debug_assert_eq!(is_pipe, shared.anonymous_inode.is_some());
        debug_assert!(is_pipe || task.is_some());
        // Mirror Linux fs/pipe.c fifo_open(): reopening an anonymous pipe via
        // /proc/self/fd/N or /dev/fd/N skips FIFO partner rendezvous,
        // nonblocking O_WRONLY ENXIO, and nonblocking O_RDONLY POLLHUP
        // suppression.
        let (wait_generation, initial_writer_generation) = shared.update_state(|state| {
            if !is_pipe && access == PipeAccess::Write && nonblocking && state.readers == 0 {
                return Err(StarryError::NoSuchDeviceOrAddress);
            }
            let wait_generation = if is_pipe {
                None
            } else {
                match access {
                    PipeAccess::Read if !nonblocking && state.writers == 0 => {
                        Some(state.writer_generation)
                    }
                    PipeAccess::Write if state.readers == 0 => Some(state.reader_generation),
                    _ => None,
                }
            };
            let initial_writer_generation =
                (!is_pipe && access == PipeAccess::Read && nonblocking && state.writers == 0)
                    .then_some(state.writer_generation);
            state.add_endpoint(access);
            Ok((wait_generation, initial_writer_generation))
        })?;
        // From here every cancellation, failed fd installation and final close
        // rolls back endpoint counts through the same Pipe destructor.
        let endpoint = Self {
            access,
            shared,
            non_blocking: core::sync::atomic::AtomicBool::new(nonblocking),
            append: core::sync::atomic::AtomicBool::new(flags & O_APPEND != 0),
            named,
            initial_writer_generation,
        };
        if !is_pipe {
            endpoint.shared.open_wait.notify_all();
        }
        if let Some(generation) = wait_generation {
            let task = task.expect("named FIFO partner rendezvous requires a user task");
            endpoint.wait_for_partner(task, generation)?;
        }
        // Mirror Linux fs/open.c do_dentry_open(): reject O_DIRECT after
        // fifo_open completes, letting endpoint Drop roll back counts.
        if flags & O_DIRECT != 0 {
            return Err(StarryError::InvalidInput);
        }
        Ok(endpoint)
    }

    fn wait_for_partner(&self, task: &UserTaskRef, generation: u64) -> StarryResult<()> {
        let partner_opened = || {
            let state = self.shared.state.lock();
            // A partner that opened and closed before this task ran still
            // completes the rendezvous. Current endpoint counts cannot show it.
            match self.access {
                PipeAccess::Read => state.writer_generation != generation,
                PipeAccess::Write => state.reader_generation != generation,
                PipeAccess::ReadWrite => true,
            }
        };
        loop {
            if partner_opened() {
                return Ok(());
            }
            if task.take_interrupt() {
                return Err(StarryError::Interrupted);
            }
            self.shared
                .open_wait
                .wait_until(|| partner_opened() || task.interrupted());
        }
    }
}

fn pipe_access(flags: u32) -> StarryResult<PipeAccess> {
    match flags & O_ACCMODE {
        O_RDONLY => Ok(PipeAccess::Read),
        O_WRONLY => Ok(PipeAccess::Write),
        O_RDWR => Ok(PipeAccess::ReadWrite),
        _ => Err(StarryError::InvalidInput),
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::allocate_fifo_channel;
    use crate::{
        Errno,
        file::pipe::{PIPE_BUF, PipeBuffer, RING_BUFFER_INIT_SIZE},
        host_alloc::with_allocation_failure,
    };

    #[test]
    fn fifo_reports_enomem_on_ring_allocation_failure() {
        let layout =
            core::alloc::Layout::array::<PipeBuffer>(RING_BUFFER_INIT_SIZE / PIPE_BUF).unwrap();
        let (result, rejected, balance) = with_allocation_failure(layout, allocate_fifo_channel);
        assert!(
            rejected,
            "the initial FIFO ring allocation must actually fail"
        );
        assert!(matches!(result, Err(error) if error.linux_errno() == Errno::ENOMEM));
        assert_eq!(balance, 0, "failed FIFO creation leaked an allocation");
    }
}
