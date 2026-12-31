//! Snapshot a prefix for sync. Later operations may proceed while it drains.
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    future::poll_fn,
    sync::atomic::{AtomicU8, Ordering},
    task::Poll,
};

use ::kext4::access::LiveTickets;
use atomic_waker::AtomicWaker;
use ax_block::os::sync::Mutex;
use axfs_ng_vfs::{FilesystemMountLease, VfsError, VfsResult};

use super::{Ext4Filesystem, wait};

// VFS drops the final directory cache before this lease. The writeback
// registry can still own dirty pages, and therefore the backing device.
pub(super) struct MountLease(Arc<Ext4Filesystem>);

impl MountLease {
    pub(super) fn acquire(fs: &Ext4Filesystem) -> Arc<Self> {
        let mut slot = fs.mounts.lock();
        if let Some(current) = slot.upgrade() {
            return current;
        }
        let lease = Arc::new(Self(fs.this.upgrade().expect("live filesystem owner")));
        *slot = Arc::downgrade(&lease);
        lease
    }
}

impl core::fmt::Debug for MountLease {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("MountLease").field(&self.0.id).finish()
    }
}

impl FilesystemMountLease for MountLease {}

impl Drop for MountLease {
    fn drop(&mut self) {
        let fs = &self.0;
        // Serialize only with mount acquisition. A replacement generation
        // installed before this destructor owns the still-live registry.
        let slot = fs.mounts.lock();
        if !core::ptr::eq(slot.as_ptr(), self) {
            return;
        }
        if let Err(error) = fs.cache.retire_filesystem(fs.id) {
            log::error!("kext4: final cache writeback failed: {error:?}");
        }
        // A full shutdown closes admission permanently. A detached filesystem
        // may be mounted again, so drain earlier work without closing it.
        if !fs.engine.is_readonly()
            && let Err(error) = wait(fs.run_async(::kext4::Operation::Sync))
            && error != VfsError::BadState
        {
            log::error!("kext4: final mount sync failed: {error:?}");
        }
    }
}

#[derive(Default)]
struct State {
    next: u64,
    live: LiveTickets,
    exclusive: LiveTickets,
    waiters: Vec<Weak<AtomicWaker>>,
}

// State transitions are serialized by the ticket lock. These values only
// authorize sampling immutable snapshots, never block access or publication.
const OPEN: u8 = 0;
const FENCED: u8 = 1;
const CLOSED: u8 = 2;
// A validated overwrite owns physical I/O. A second writer can still
// dirty its own cached copy without allocating or looking up a block.
const OVERWRITE: u8 = 3;

pub(super) struct Lifecycle {
    state: Mutex<State>,
    sampling: AtomicU8,
}

impl Lifecycle {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new_initialized(State::default()),
            sampling: AtomicU8::new(OPEN),
        })
    }

    pub(super) fn enter(self: &Arc<Self>) -> VfsResult<Admission> {
        self.register(false)
    }

    // A version-pinned value can be copied without issuing a ticket. A
    // queued layout change must still precede this reader. This check grants
    // no access to backing blocks or permission to start an operation.
    pub(super) fn can_sample(&self) -> VfsResult<bool> {
        match self.sampling.load(Ordering::Acquire) {
            OPEN => Ok(true),
            CLOSED => Err(VfsError::BadState),
            _ => Ok(false),
        }
    }

    pub(super) fn can_dirty(&self) -> VfsResult<bool> {
        match self.sampling.load(Ordering::Acquire) {
            OPEN | OVERWRITE => Ok(true),
            CLOSED => Err(VfsError::BadState),
            _ => Ok(false),
        }
    }

    pub(super) async fn shared(self: &Arc<Self>) -> VfsResult<Admission> {
        let ticket = self.enter()?;
        if ticket.earlier_writer {
            self.wait_before(ticket.id, true).await;
        }
        Ok(ticket)
    }

    pub(super) async fn exclusive(self: &Arc<Self>) -> VfsResult<Admission> {
        let ticket = self.queue_exclusive()?;
        ticket.drain_earlier().await;
        Ok(ticket)
    }

    // Drop cannot wait. Reserve a position before handing the operation to
    // a worker, which must drain earlier layout users before freeing blocks.
    pub(super) fn queue_exclusive(self: &Arc<Self>) -> VfsResult<Admission> {
        self.register(true)
    }

    fn register(self: &Arc<Self>, exclusive: bool) -> VfsResult<Admission> {
        let mut state = self.state.lock();
        if self.sampling.load(Ordering::Relaxed) == CLOSED {
            return Err(VfsError::BadState);
        }
        let id = state.next;
        state.next = state.next.checked_add(1).ok_or(VfsError::ValueOverflow)?;
        // No later registration can add a predecessor. Only a nonempty
        // prefix needs another lock acquisition to check for completion.
        let earlier = state.live.first().is_some();
        let earlier_writer = state.exclusive.first().is_some();
        state.live.insert(id);
        if exclusive {
            state.exclusive.insert(id);
            self.sampling.store(FENCED, Ordering::Release);
        }
        Ok(Admission {
            owner: self.clone(),
            id,
            earlier,
            earlier_writer,
        })
    }

    pub(super) async fn drain(&self, shutdown: bool) {
        let limit = {
            let state = self.state.lock();
            if shutdown {
                self.sampling.store(CLOSED, Ordering::Release);
            }
            if state.live.first().is_none() {
                return;
            }
            state.next
        };
        self.wait_before(limit, false).await;
    }

    async fn wait_before(&self, limit: u64, exclusive_only: bool) {
        let ready = |state: &State| {
            let earlier = if exclusive_only {
                &state.exclusive
            } else {
                &state.live
            };
            earlier.first().is_none_or(|first| first >= limit)
        };
        let signal = Arc::new(AtomicWaker::new());
        poll_fn(|cx| {
            signal.register(cx.waker());
            let mut state = self.state.lock();
            if ready(&state) {
                return Poll::Ready(());
            }
            let waiter = Arc::downgrade(&signal);
            if !state
                .waiters
                .iter()
                .any(|existing| existing.ptr_eq(&waiter))
            {
                state.waiters.push(waiter);
            }
            Poll::Pending
        })
        .await
    }
}

pub(super) struct Admission {
    owner: Arc<Lifecycle>,
    id: u64,
    earlier: bool,
    earlier_writer: bool,
}

impl Admission {
    // Only the sole exclusive owner may relax admission for page dirtying.
    // A queued writer immediately fences it again under this same lock.
    pub(super) fn allow_cached_overwrite(&self) {
        let state = self.owner.state.lock();
        if state.exclusive.only(self.id) && self.owner.sampling.load(Ordering::Relaxed) == FENCED {
            self.owner.sampling.store(OVERWRITE, Ordering::Release);
        }
    }

    pub(super) async fn drain_earlier(&self) {
        if self.earlier {
            self.owner.wait_before(self.id, false).await;
        }
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        let waiters = {
            let mut state = self.owner.state.lock();
            state.live.remove(self.id);
            if state.exclusive.first().is_some() {
                state.exclusive.remove(self.id);
                if state.exclusive.first().is_none()
                    && self.owner.sampling.load(Ordering::Relaxed) != CLOSED
                {
                    self.owner.sampling.store(OPEN, Ordering::Release);
                }
            }
            core::mem::take(&mut state.waiters)
        };
        for wake in waiters.into_iter().filter_map(|weak| weak.upgrade()) {
            wake.wake();
        }
    }
}

/// Page dirtying can run outside engine tickets. Close its admission before
/// the last cache pass, while backing I/O is still allowed to enter.
#[derive(Default)]
pub(super) struct CachedWrites {
    count: core::sync::atomic::AtomicUsize,
    drained: AtomicWaker,
}

impl CachedWrites {
    const CLOSED: usize = 1 << (usize::BITS - 1);

    pub(super) fn acquire(&self) -> VfsResult<()> {
        self.count
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < Self::CLOSED - 1).then(|| count + 1)
            })
            .map(|_| ())
            .map_err(|_| VfsError::BadState)
    }

    pub(super) fn release(&self) {
        if self.count.fetch_sub(1, Ordering::AcqRel) == Self::CLOSED + 1 {
            self.drained.wake();
        }
    }

    pub(super) async fn close(&self) -> VfsResult<()> {
        if self.count.fetch_or(Self::CLOSED, Ordering::AcqRel) & Self::CLOSED != 0 {
            return Err(VfsError::ResourceBusy);
        }
        poll_fn(|cx| {
            self.drained.register(cx.waker());
            if self.count.load(Ordering::Acquire) == Self::CLOSED {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        })
        .await
    }

    pub(super) fn reopen(&self) {
        self.count.store(0, core::sync::atomic::Ordering::Release);
    }
}
