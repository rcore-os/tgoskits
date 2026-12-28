//! Optimistic reads and ordered, nonblocking write reservations. A collision
//! only forces a fresh snapshot; it can never authorize a stale write.

use alloc::{
    boxed::Box,
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    future::{Future, poll_fn},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    task::Poll,
};

use ::kext4::{AccessPlan, Effect, Error, Filesystem, Input, Operation, Output, Request, Step};
use atomic_waker::AtomicWaker;
use ax_block::os::sync::Mutex;
use axfs_ng_vfs::{VfsError, VfsResult};

use super::{
    Identity,
    device::Volume,
    lifecycle::{Admission, Lifecycle},
    runtime::{Ticket, Worker},
    vfs_error,
};

const SLOTS: usize = 4096;
const BATCH: usize = 16;

pub(super) struct Engine {
    pub(super) core: Filesystem,
    pub(super) volume: Arc<Volume>,
    versions: Versions,
    lifecycle: Arc<Lifecycle>,
    tickets: AtomicU64,
    pub(super) aborted: AtomicBool,
    // Reaping may need a block reserved by a detached publication. The
    // completion path must never queue behind a waiter for its own lease.
    pub(super) reaper: Worker,
    cleanup: Worker,
}

impl Engine {
    pub(super) fn new(core: Filesystem, volume: Arc<Volume>) -> VfsResult<Arc<Self>> {
        Ok(Arc::new(Self {
            core,
            volume,
            lifecycle: Lifecycle::new(),
            versions: Versions::new(),
            tickets: AtomicU64::new(1),
            aborted: AtomicBool::new(false),
            reaper: Worker::start("ext4-reaper")?,
            cleanup: Worker::start("ext4-cleanup")?,
        }))
    }

    pub(super) async fn execute(self: &Arc<Self>, op: Option<Operation>) -> VfsResult<Output> {
        let admission = self.admit()?;
        if matches!(op, Some(Operation::Sync)) {
            admission.drain_earlier().await;
        }
        self.start(op, Some(admission), None).await
    }

    pub(super) fn admit(&self) -> VfsResult<Admission> {
        self.lifecycle.enter()
    }

    pub(super) async fn shutdown(self: &Arc<Self>) -> VfsResult<()> {
        self.lifecycle.drain(true).await;
        self.run_admitted(Some(Operation::Sync)).await.map(|_| ())
    }

    pub(super) async fn run_admitted(self: &Arc<Self>, op: Option<Operation>) -> VfsResult<Output> {
        self.start(op, None, None).await
    }

    /// Keep the displaced inode alive until commit, even if the namespace
    /// future disappears while the volume is writing its journal.
    pub(super) async fn displace(
        self: &Arc<Self>,
        op: Operation,
        victim: Option<Arc<Identity>>,
    ) -> VfsResult<Output> {
        self.start(Some(op), Some(self.admit()?), victim).await
    }

    async fn start(
        self: &Arc<Self>,
        op: Option<Operation>,
        admission: Option<Admission>,
        victim: Option<Arc<Identity>>,
    ) -> VfsResult<Output> {
        let engine = self.clone();
        Ticket::new(&self.cleanup, move |publishing| {
            Box::pin(async move {
                let _admission = admission;
                loop {
                    if engine.aborted.load(Ordering::Acquire) {
                        return Err(VfsError::Io);
                    }
                    let id = engine
                        .tickets
                        .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                            next.checked_add(1)
                        })
                        .map_err(|_| VfsError::ValueOverflow)?;
                    let request = match &op {
                        Some(operation) => engine.core.submit(id, operation.clone()),
                        None => engine.core.recover(id),
                    }
                    .map_err(vfs_error)?;
                    match engine.drive(request, &publishing).await {
                        Err(Error::Busy) => continue,
                        result => {
                            if matches!(result, Ok(Output::Done))
                                && let Some(identity) = victim
                            {
                                identity.removed.store(true, Ordering::Release);
                            }
                            return result.map_err(vfs_error);
                        }
                    }
                }
            })
        })
        .await
    }

    async fn drive(
        &self,
        mut request: Request<'_>,
        publishing: &AtomicBool,
    ) -> ::kext4::Result<Output> {
        let mut observed = BTreeMap::new();
        let mut grant = None;
        let mut step = request.advance(Input::Run, BATCH)?;
        loop {
            step = match step {
                Step::SubmitIo(batch) => {
                    let mut pending = Vec::with_capacity(batch.len());
                    for io in batch {
                        if let ::kext4::io::IoOperation::Read { block, .. } = &io.operation {
                            self.versions.observe(*block, &mut observed).await?;
                        }
                        pending.push(Box::pin(self.volume.submit(io, self.core.block_size())));
                    }
                    // Poll every transfer, retiring completions in device order.
                    // A failed member still drains all other admitted owners.
                    let mut next = Step::Wait;
                    while !pending.is_empty() {
                        let done = poll_fn(|cx| {
                            for i in 0..pending.len() {
                                if let Poll::Ready(done) = pending[i].as_mut().poll(cx) {
                                    drop(pending.swap_remove(i));
                                    return Poll::Ready(done);
                                }
                            }
                            Poll::Pending
                        })
                        .await;
                        next = request.advance(Input::Completion(done), BATCH)?;
                    }
                    next
                }
                Step::Access(plan) => {
                    let lease = self.versions.reserve(&plan, &observed).await?;
                    if self.aborted.load(Ordering::Acquire) {
                        return Err(Error::Io);
                    }
                    publishing.store(!plan.exclusive.is_empty(), Ordering::Release);
                    grant = Some(lease);
                    request.advance(Input::Grant, BATCH)?
                }
                Step::Complete => {
                    let outcome = request.try_take().ok_or(Error::Invalid)?;
                    if outcome.effect == Effect::Indeterminate {
                        // Do not allow a retry over a log of unknown durability.
                        self.aborted.store(true, Ordering::Release);
                    }
                    drop(grant);
                    return outcome.result;
                }
                Step::Yield => request.advance(Input::Run, BATCH)?,
                Step::Wait => return Err(Error::Invalid),
            };
        }
    }
}

struct Versions {
    stamps: Vec<AtomicU64>,
    waiters: Mutex<Vec<Weak<AtomicWaker>>>,
}

impl Versions {
    fn new() -> Self {
        Self {
            stamps: (0..SLOTS).map(|_| AtomicU64::new(0)).collect(),
            waiters: Mutex::new_initialized(Vec::new()),
        }
    }

    async fn observe(
        &self,
        block: u64,
        observed: &mut BTreeMap<usize, u64>,
    ) -> ::kext4::Result<()> {
        let slot = block as usize % SLOTS;
        let value = self.stamps[slot].load(Ordering::Acquire);
        if value % 2 != 0 {
            self.wait_changed(slot, value).await;
            return Err(Error::Busy);
        }
        if observed
            .insert(slot, value)
            .is_some_and(|previous| previous != value)
        {
            return Err(Error::Busy);
        }
        Ok(())
    }

    async fn reserve(
        &self,
        plan: &AccessPlan,
        observed: &BTreeMap<usize, u64>,
    ) -> ::kext4::Result<Reservation<'_>> {
        let mut slots: Vec<_> = plan
            .exclusive
            .iter()
            .map(|block| *block as usize % SLOTS)
            .collect();
        slots.sort_unstable();
        slots.dedup();
        let mut lease = Reservation {
            versions: self,
            held: Vec::with_capacity(slots.len()),
        };
        for index in slots {
            let stamp = &self.stamps[index];
            let version = stamp.load(Ordering::Acquire);
            if version % 2 != 0 {
                drop(lease);
                self.wait_changed(index, version).await;
                return Err(Error::Busy);
            }
            if stamp
                .compare_exchange(version, version + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return Err(Error::Busy);
            }
            lease.held.push(index);
        }
        for (&index, &version) in observed {
            let held = lease.held.binary_search(&index).is_ok();
            if self.stamps[index].load(Ordering::Acquire) != version + u64::from(held) {
                return Err(Error::Busy);
            }
        }
        Ok(lease)
    }

    async fn wait_changed(&self, index: usize, value: u64) {
        let wake = Arc::new(AtomicWaker::new());

        poll_fn(|cx| {
            wake.register(cx.waker());
            let waiter = Arc::downgrade(&wake);
            let mut queue = self.waiters.lock();
            if !queue.iter().any(|item| item.ptr_eq(&waiter)) {
                queue.push(waiter);
            }
            if self.stamps[index].load(Ordering::Acquire) == value {
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
        .await;
    }

    fn notify(&self) {
        let waiters = core::mem::take(&mut *self.waiters.lock());
        for signal in waiters.into_iter().filter_map(|waiter| waiter.upgrade()) {
            signal.wake();
        }
    }
}

/// This token contains no lock guard. It can follow an in-flight transaction
/// across CPUs and is released only after the last completion.
struct Reservation<'a> {
    versions: &'a Versions,
    held: Vec<usize>,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.held.is_empty() {
            return;
        }
        for &slot in &self.held {
            self.versions.stamps[slot].fetch_add(1, Ordering::Release);
        }
        self.versions.notify();
    }
}
