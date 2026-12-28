//! Optimistic reads and ordered, nonblocking write reservations. A collision
//! only forces a fresh snapshot; it can never authorize a stale write.

use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    future::{Future, poll_fn},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    task::Poll,
};

use ::kext4::{
    AccessPlan, Effect, Error, Filesystem, Input, Operation, Output, Request, Step,
    access::{BlockVersion, Conflict, Observations, Reservation, VersionIndex},
};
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

const SHARDS: usize = 64;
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
                    let request =
                        request.with_context(ax_block::os::time::wall_time().as_secs(), 0);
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
        let mut observed = Observations::default();
        let mut grant = None;
        let mut step = request.advance(Input::Run, BATCH)?;
        loop {
            step = match step {
                Step::SubmitIo(batch) => {
                    let mut next = Step::Wait;
                    let mut pending = Vec::with_capacity(batch.len());
                    for io in batch {
                        if let ::kext4::io::IoOperation::Read { block, .. } = &io.operation {
                            if let Err(conflict) = observed.observe(self.versions.pin(*block)) {
                                self.versions.wait_changed(conflict).await;
                                return Err(Error::Busy);
                            }
                        }
                        if let Some(block) = request.metadata_read(io.id) {
                            let bytes = self.versions.shard(block).lock().cached(&observed, block);
                            if let Some(bytes) = bytes {
                                let done = ::kext4::io::IoCompletion {
                                    id: io.id,
                                    result: Ok(bytes.to_vec()),
                                };
                                next = request.advance(Input::Completion(done), BATCH)?;
                                continue;
                            }
                        }
                        pending.push(Box::pin(self.volume.submit(io, self.core.block_size())));
                    }
                    // Poll every transfer, retiring completions in device order.
                    // A failed member still drains all other admitted owners.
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
                        if let Some((block, image)) = request.metadata_image(&observed, &done) {
                            self.versions.shard(block).lock().remember(image, 8);
                        }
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
                Step::Yield => {
                    let mut yielded = false;
                    poll_fn(|cx| {
                        if yielded {
                            Poll::Ready(())
                        } else {
                            yielded = true;
                            cx.waker().wake_by_ref();
                            Poll::Pending
                        }
                    })
                    .await;
                    request.advance(Input::Run, BATCH)?
                }
                Step::Wait => return Err(Error::Invalid),
            };
        }
    }
}

struct Versions {
    index: Vec<Mutex<VersionIndex>>,
    waiters: Mutex<Vec<Weak<AtomicWaker>>>,
}

impl Versions {
    fn new() -> Self {
        Self {
            index: (0..SHARDS)
                .map(|_| Mutex::new_initialized(VersionIndex::default()))
                .collect(),
            waiters: Mutex::new_initialized(Vec::new()),
        }
    }

    fn shard(&self, block: u64) -> &Mutex<VersionIndex> {
        &self.index[block as usize % SHARDS]
    }

    fn pin(&self, block: u64) -> BlockVersion {
        self.shard(block).lock().pin(block)
    }

    async fn reserve(
        &self,
        plan: &AccessPlan,
        observed: &Observations,
    ) -> ::kext4::Result<Grant<'_>> {
        match observed.reserve(plan, |block| self.pin(block)) {
            Ok(lease) => Ok(Grant {
                owner: self,
                lease: Some(lease),
                publishing: !plan.exclusive.is_empty(),
            }),
            Err(conflict) => {
                // A failed multi-block reservation may have released a prefix.
                self.notify();
                self.wait_changed(conflict).await;
                Err(Error::Busy)
            }
        }
    }

    async fn wait_changed(&self, conflict: Conflict) {
        if !conflict.pending() {
            return;
        }
        let wake = Arc::new(AtomicWaker::new());
        poll_fn(|cx| {
            wake.register(cx.waker());
            let waiter = Arc::downgrade(&wake);
            let mut queue = self.waiters.lock();
            if !conflict.pending() {
                return Poll::Ready(());
            }
            if !queue.iter().any(|item| item.ptr_eq(&waiter)) {
                queue.push(waiter);
            }
            Poll::Pending
        })
        .await;
    }

    fn notify(&self) {
        let waiters = core::mem::take(&mut *self.waiters.lock());
        for waiter in waiters.into_iter().filter_map(|item| item.upgrade()) {
            waiter.wake();
        }
    }
}

struct Grant<'a> {
    owner: &'a Versions,
    lease: Option<Reservation>,
    publishing: bool,
}

impl Drop for Grant<'_> {
    fn drop(&mut self) {
        drop(self.lease.take());
        if self.publishing {
            self.owner.notify();
        }
    }
}
