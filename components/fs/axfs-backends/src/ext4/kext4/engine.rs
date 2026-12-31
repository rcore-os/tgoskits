//! Optimistic reads and ordered, nonblocking write reservations. A collision
//! only forces a fresh snapshot; it can never authorize a stale write.

use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
    vec,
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
use ax_block::{IoHold, os::sync::Mutex};
use axfs_ng_vfs::VfsResult;

use super::{
    Identity,
    device::Volume,
    lifecycle::{Admission, Lifecycle},
    runtime::{Ticket, Worker},
    vfs_error,
};

const SHARDS: usize = 64;
const CACHE_PER_SHARD: usize = 8;
const BATCH: usize = 32;
const RUN_BYTES: usize = 128 * 1024;

mod journal;
mod mapping;
mod read;
mod writeback;
use journal::Journal;
pub(super) use mapping::Snapshots;
pub(super) use writeback::Writeback;

pub(super) struct Engine {
    pub(super) core: Filesystem,
    // Distinct from the immutable format capability. Publication is one-way.
    readonly: AtomicBool,
    pub(super) volume: Arc<Volume>,
    versions: Versions,
    journal: Journal,
    lifecycle: Arc<Lifecycle>,
    tickets: AtomicU64,
    pub(super) aborted: Arc<AtomicBool>,
    // Reaping may need a block reserved by a detached publication. The
    // completion path must never queue behind a waiter for its own lease.
    pub(super) reaper: Worker,
    pub(super) cleanup: Worker,
    publisher: Worker,
}

// Namespace admissions are retained through detached publication. Each
// parent fsync can then wait for its own mutations, including cross-dir moves.
#[derive(Clone, Copy, Default)]
struct RequestContext<'a> {
    unlink: Option<&'a Identity>,
    writeback: bool,
    hold: Option<&'a IoHold>,
}

struct Namespace {
    _parent: (Arc<Identity>, Admission),
    _peer: Option<(Arc<Identity>, Admission)>,
    affected: Option<(Arc<Identity>, Admission)>,
}

impl Engine {
    pub(super) fn new(core: Filesystem, volume: Arc<Volume>) -> VfsResult<Arc<Self>> {
        Ok(Arc::new(Self {
            readonly: AtomicBool::new(core.is_readonly()),
            core,
            volume,
            lifecycle: Lifecycle::new(),
            versions: Versions::new(),
            journal: Journal::new(),
            tickets: AtomicU64::new(1),
            aborted: Arc::new(AtomicBool::new(false)),
            reaper: Worker::start("ext4-reaper")?,
            cleanup: Worker::start("ext4-cleanup")?,
            publisher: Worker::start("ext4-commit")?,
        }))
    }

    pub(super) fn is_readonly(&self) -> bool {
        self.readonly.load(Ordering::Acquire)
    }

    pub(super) fn promote(&self, permissions: &ax_block::VolumePermissions) -> VfsResult<()> {
        if self.core.is_readonly() {
            return Err(axfs_ng_vfs::VfsError::PermissionDenied);
        }
        // Restoration checks overlapping owners and pending I/O atomically.
        // No fallible work may follow the restoration of device access.
        permissions
            .restore_read_write()
            .map_err(|error| match error {
                ax_block::BlockError::Unsupported => axfs_ng_vfs::VfsError::PermissionDenied,
                error => ax_fs_ng::block_error_to_vfs_error(error),
            })?;
        self.readonly.store(false, Ordering::Release);
        Ok(())
    }

    pub(super) async fn execute(self: &Arc<Self>, op: Option<Operation>) -> VfsResult<Output> {
        let admission = self.admit()?;
        if matches!(op, Some(Operation::Sync)) {
            admission.drain_earlier().await;
        }
        self.start(op, Some(admission), None, None).await
    }

    pub(super) fn admit(&self) -> VfsResult<Admission> {
        self.volume.check_lease()?;
        self.lifecycle.enter()
    }

    pub(super) async fn flush_due(self: &Arc<Self>) -> VfsResult<()> {
        let _admission = self.admit()?;
        self.sync_volume().await.map_err(vfs_error)
    }

    pub(super) async fn shutdown(self: &Arc<Self>) -> VfsResult<()> {
        self.lifecycle.drain(true).await;
        self.run_admitted(Some(Operation::Sync)).await.map(|_| ())
    }

    pub(super) async fn run_admitted(self: &Arc<Self>, op: Option<Operation>) -> VfsResult<Output> {
        self.start(op, None, None, None).await
    }

    pub(super) async fn namespace(
        self: &Arc<Self>,
        op: Operation,
        parent: Arc<Identity>,
        peer: Option<Arc<Identity>>,
        affected: Option<Arc<Identity>>,
    ) -> VfsResult<Output> {
        if let Some(inode) = &affected {
            inode.flush_times().await?;
        }
        let mount = self.admit()?;
        let register = |dir: Arc<Identity>| -> VfsResult<_> {
            let admission = dir.writes.enter()?;
            Ok((dir, admission))
        };
        let scope = Namespace {
            _parent: register(parent)?,
            _peer: peer.map(register).transpose()?,
            affected: match affected {
                Some(inode) => {
                    let guard = inode.writes.shared().await?;
                    Some((inode, guard))
                }
                None => None,
            },
        };
        self.start(Some(op), Some(mount), Some(scope), None).await
    }

    pub(super) async fn execute_file(
        self: &Arc<Self>,
        op: Operation,
        identity: Arc<Identity>,
        data_only: bool,
    ) -> VfsResult<Output> {
        if matches!(op, Operation::Sync) {
            identity.flush_times().await?;
        }
        let mount = self.admit()?;
        let file = if matches!(
            op,
            Operation::Truncate { .. }
                | Operation::SetAttr { .. }
                | Operation::SetXattr { .. }
                | Operation::Write { .. }
                | Operation::Append { .. }
                | Operation::EditRange { .. }
        ) {
            identity.writes.exclusive().await?
        } else {
            identity.writes.shared().await?
        };
        if matches!(op, Operation::Sync) {
            file.drain_earlier().await;
            // The journal owns a sealed commit even if this waiter goes
            // away. No request or second publication worker is needed.
            if self.core.superblock().features().has_journal() {
                self.sync_inode(identity.ino, data_only).await?;
                return Ok(Output::Done);
            }
        }
        self.start(Some(op), Some(mount), None, Some((identity, file)))
            .await
    }

    async fn start(
        self: &Arc<Self>,
        op: Option<Operation>,
        admission: Option<Admission>,
        namespace: Option<Namespace>,
        file: Option<(Arc<Identity>, Admission)>,
    ) -> VfsResult<Output> {
        if self.is_readonly() && matches!(op, Some(Operation::Sync)) {
            return Ok(Output::Done);
        }
        if let Some(query) = op.as_ref().filter(|op| op.is_query()) {
            return self.query(query).await.map(|(out, _)| out);
        }
        let engine = self.clone();
        Ticket::new(&self.cleanup, move |publishing| {
            Box::pin(async move {
                let _admission = admission;
                // Keep the inode and its fence live through detached publication.
                let barrier = if matches!(op, Some(Operation::Sync)) {
                    let plan = engine.journal.state.lock().wb.plan_sync(None);
                    engine
                        .commit_through(plan.target(), plan.needs_checkpoint())
                        .await
                        .map_err(vfs_error)?;
                    plan.into_barrier()
                } else {
                    None
                };
                let mut access_update = None;
                if let Some((identity, _)) = &file
                    && !matches!(op, Some(Operation::Sync))
                {
                    // A detached ticket outlives the VFS metadata transaction.
                    // Fence old closes before even the first timestamp I/O.
                    if matches!(op, Some(Operation::SetAttr { atime: Some(_), .. })) {
                        access_update = Some(identity.times.begin_access_update()?);
                    }
                    // A subsequent chmod, explicit timestamp or layout
                    // edit must see all earlier logical writes.
                    if let Some(stamp) = identity.times.pending() {
                        identity.publish_modified(stamp, &publishing).await?;
                    }
                }
                let unlink = namespace
                    .as_ref()
                    .and_then(|change| change.affected.as_ref())
                    .map(|(inode, _)| inode.as_ref());
                let (out, _) = engine
                    .run_request(
                        op.as_ref().map(Into::into),
                        &publishing,
                        RequestContext {
                            unlink,
                            ..Default::default()
                        },
                    )
                    .await
                    .map_err(vfs_error)?;
                if let Some(update) = access_update {
                    update.commit();
                }
                if let Some(barrier) = barrier {
                    engine.journal.state.lock().wb.flushed(barrier);
                }
                Ok(out)
            })
        })
        .await
    }

    async fn query(self: &Arc<Self>, op: &Operation) -> VfsResult<(Output, Observations)> {
        self.query_retained(op, None).await
    }

    // Metadata and data misses share the read's physical lifetime. Cached
    // answers do not acquire device ownership.
    async fn query_retained(
        self: &Arc<Self>,
        op: &Operation,
        hold: Option<&IoHold>,
    ) -> VfsResult<(Output, Observations)> {
        debug_assert!(op.is_query());
        if matches!(op, Operation::Stat { .. } | Operation::Map { .. })
            && let Some(result) = self.ready_query(op).map_err(vfs_error)?
        {
            return Ok(result);
        }
        Box::pin(self.run_request(
            Some(op.into()),
            &AtomicBool::new(false),
            RequestContext {
                hold,
                ..Default::default()
            },
        ))
        .await
        .map_err(vfs_error)
    }

    // A neighbouring inode can invalidate an attribute or mapping while the
    // new table block is already resident. Revalidate in the caller's
    // frame without allocating a future for device I/O and publication.
    // Only a read-only access plan can be granted this way.
    fn ready_query(&self, op: &Operation) -> ::kext4::Result<Option<(Output, Observations)>> {
        let mut submission = ::kext4::Submission::from(op);
        let mut request = self.prepare(Some(&mut submission), false)?;
        let mut observed = Observations::default();
        let Step::Access(plan) = self.advance(&mut request, Input::Run, &mut observed)? else {
            return Ok(None);
        };
        if !plan.exclusive.is_empty() {
            return Err(Error::Invalid);
        }
        let Ok(_grant) = observed.reserve(&plan, |block| self.versions.pin(block)) else {
            return Ok(None);
        };
        self.check_live().map_err(|_| Error::Io)?;
        if !matches!(request.advance(Input::Grant, BATCH)?, Step::Complete) {
            return Ok(None);
        }
        let output = request.try_take().ok_or(Error::Invalid)?.result?;
        Ok(Some((output, observed)))
    }

    // A caller holding its own ticket and admissions must keep the same
    // publication flag through the entire operation, including retries.
    pub(super) async fn run_owned(
        self: &Arc<Self>,
        op: &Operation,
        publishing: &AtomicBool,
    ) -> VfsResult<Output> {
        self.run_request(Some(op.into()), publishing, RequestContext::default())
            .await
            .map(|(out, _)| out)
            .map_err(vfs_error)
    }

    pub(super) async fn run_update(
        self: &Arc<Self>,
        step: ::kext4::Submission<'_>,
        publishing: &AtomicBool,
    ) -> VfsResult<Output> {
        self.run_request(Some(step), publishing, RequestContext::default())
            .await
            .map(|(output, _)| output)
            .map_err(vfs_error)
    }

    async fn run_request(
        self: &Arc<Self>,
        mut op: Option<::kext4::Submission<'_>>,
        publishing: &AtomicBool,
        context: RequestContext<'_>,
    ) -> ::kext4::Result<(Output, Observations)> {
        let mut continuing = false;
        loop {
            let result = match self.prepare(op.as_mut(), continuing) {
                Ok(request) => {
                    let request = if context.writeback {
                        request.preserve_inode_times()
                    } else {
                        request
                    };
                    self.drive(request, publishing, context).await
                }
                Err(error) => Err(error),
            };
            match result {
                Err(Error::Conflict) => continue,
                Ok((Output::Restart, _)) => {
                    // The previous prefix is visible. Even a cancelled caller
                    // must finish the orphan or shrink before releasing its lease.
                    publishing.store(true, Ordering::Release);
                    if let Err(error) = self.sync_volume().await {
                        self.abort_journal();
                        return Err(error);
                    }
                    continuing = true;
                }
                Err(error) if continuing => {
                    self.abort_journal();
                    return Err(error);
                }
                done => return done,
            }
        }
    }

    fn prepare<'a>(
        &'a self,
        op: Option<&'a mut ::kext4::Submission<'_>>,
        continuing: bool,
    ) -> ::kext4::Result<Request<'a>> {
        if self.aborted.load(Ordering::Acquire) {
            return Err(Error::Io);
        }
        let id = self.ticket()?;
        let request = match op {
            Some(operation) => operation.submit(&self.core, id)?,
            None => self.core.recover(id)?,
        };
        if request.is_query() {
            return Ok(request);
        }
        if self.is_readonly() {
            return Err(Error::ReadOnly);
        }
        let now = ax_block::os::time::wall_time();
        let request = request
            .restartable(continuing)
            .with_context(now.as_secs(), 0)
            .with_time_nanos(now.subsec_nanos());
        Ok(request.buffered(&self.journal.state.lock().wb))
    }

    fn ticket(&self) -> ::kext4::Result<u64> {
        self.tickets
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1)
            })
            .map_err(|_| Error::Overflow)
    }

    async fn drive(
        self: &Arc<Self>,
        mut request: Request<'_>,
        publishing: &AtomicBool,
        context: RequestContext<'_>,
    ) -> ::kext4::Result<(Output, Observations)> {
        let mut observed = Observations::default();
        let mut grant = None;
        let mut step = self.advance(&mut request, Input::Run, &mut observed)?;
        loop {
            step = match step {
                Step::SubmitIo(batch) => {
                    self.transfer(&mut request, &mut observed, batch, context.hold)
                        .await?
                }
                Step::Access(plan) => {
                    let lease = self.versions.reserve(&plan, &observed).await?;
                    if self.aborted.load(Ordering::Acquire) {
                        return Err(Error::Io);
                    }
                    self.volume.check_lease().map_err(|_| Error::Io)?;
                    if !plan.exclusive.is_empty() {
                        let joined = {
                            let mut journal = self.journal.state.lock();
                            if self.aborted.load(Ordering::Acquire) {
                                return Err(Error::Io);
                            }
                            let result = request.join(&mut journal.wb);
                            self.journal
                                .dirty
                                .store(journal.wb.has_images(), Ordering::Release);
                            result
                        };
                        if matches!(joined, Err(Error::Busy)) {
                            drop(lease);
                            self.sync_volume().await?;
                            return Err(Error::Conflict);
                        }
                        joined?;
                        publishing.store(true, Ordering::Release);
                    }
                    grant = Some(lease);
                    request.advance(Input::Grant, BATCH)?
                }
                Step::Complete => {
                    if let Some(lease) = grant.as_mut().and_then(|g| g.lease.as_mut()) {
                        lease.complete(&request, &observed);
                    }
                    let removed = request.committed_zero_link();
                    let outcome = request.try_take().ok_or(Error::Invalid)?;
                    if outcome.effect == Effect::Indeterminate {
                        // Do not allow a retry over a log of unknown durability.
                        self.abort_journal();
                    }
                    drop(grant);
                    if outcome.result.is_ok()
                        && let Some(identity) = context.unlink
                        && removed == Some(identity.ino)
                    {
                        identity.mark_removed();
                    }
                    let output = outcome.result?;
                    if let Some(target) = outcome.required_commit {
                        // The grant is gone and a publishing ticket owns this
                        // work even when the waiting task has been cancelled.
                        self.commit_through(target, false).await?;
                    }
                    return Ok((output, observed));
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
                    self.advance(&mut request, Input::Run, &mut observed)?
                }
                Step::Wait => return Err(Error::Invalid),
            };
        }
    }

    fn advance(
        &self,
        request: &mut Request<'_>,
        input: Input,
        observed: &mut Observations,
    ) -> ::kext4::Result<Step> {
        request.advance_cached(input, ::kext4::Budget::new(BATCH), &mut |block| {
            self.observed_image(block, observed)
        })
    }

    // Pin before checking the overlay. Access admission or the final
    // cached-stat version check rejects a concurrent publication.
    fn observed_image(
        &self,
        block: u64,
        observed: &mut Observations,
    ) -> Option<Arc<::kext4::BlockImage>> {
        // A resident query may run where the host cannot park. A busy
        // shard or journal defers the lookup to regular request admission.
        let mut shard = self.versions.shard(block).try_lock()?;
        observed.observe(shard.pin(block)).ok()?;
        if !self.journal.dirty.load(Ordering::Acquire) {
            return shard.cached(observed, block);
        }
        drop(shard);
        let staged = self.journal.state.try_lock()?.wb.lookup(block);
        staged.or_else(|| {
            self.versions
                .shard(block)
                .try_lock()?
                .cached(observed, block)
        })
    }

    fn cached_block(
        &self,
        observed: &Observations,
        block: u64,
        metadata: bool,
    ) -> Option<Arc<::kext4::BlockImage>> {
        if self.journal.dirty.load(Ordering::Acquire) {
            let staged = self.journal.state.lock().wb.lookup(block);
            if staged.is_some() {
                return staged;
            }
        }
        if metadata {
            return self.versions.shard(block).lock().cached(observed, block);
        }
        None
    }

    async fn transfer(
        &self,
        request: &mut Request<'_>,
        observed: &mut Observations,
        batch: Vec<::kext4::io::IoRequest>,
        hold: Option<&IoHold>,
    ) -> ::kext4::Result<Step> {
        let mut next = Step::Wait;
        let mut misses = Vec::with_capacity(batch.len());
        for io in batch {
            if let ::kext4::io::IoOperation::Read { block, .. } = io.operation {
                if let Err(conflict) = observed.observe(self.versions.pin(block)) {
                    self.versions.wait_changed(conflict).await;
                    return Err(Error::Conflict);
                }
                if let Some(bytes) =
                    self.cached_block(observed, block, request.metadata_read(io.id).is_some())
                {
                    let done = ::kext4::io::IoCompletion {
                        id: io.id,
                        result: Ok(bytes.to_vec()),
                    };
                    next = self.advance(request, Input::Completion(done), observed)?;
                    continue;
                }
            }
            misses.push(io);
        }
        if misses.is_empty() {
            return Ok(next);
        }
        self.device_batch(request, Some(observed), misses, hold)
            .await
    }

    async fn device_batch(
        &self,
        request: &mut Request<'_>,
        mut observed: Option<&mut Observations>,
        mut misses: Vec<::kext4::io::IoRequest>,
        hold: Option<&IoHold>,
    ) -> ::kext4::Result<Step> {
        let mut next = Step::Wait;
        let geometry = request.geometry();
        // A barrier is a standalone batch. Keep its completion ID and the
        // normal lease and cache checks without constructing a polling queue.
        if misses.len() == 1 {
            let io = misses.pop().ok_or(Error::Invalid)?;
            let done = self.volume.submit_one(io, geometry, hold.cloned()).await;
            return self.complete_io(request, observed, done);
        }
        let mut runs = geometry.coalesce(misses, RUN_BYTES).peekable();
        while let Some(first) = runs.next() {
            // Never poll a barrier alongside the transfers it orders.
            let barrier = first.is_flush();
            let mut pending = vec![Box::pin(self.volume.submit(first, geometry, hold.cloned()))];
            if !barrier {
                while let Some(run) = runs.next_if(|run| !run.is_flush()) {
                    pending.push(Box::pin(self.volume.submit(run, geometry, hold.cloned())));
                }
            }
            while !pending.is_empty() {
                let completed = poll_fn(|cx| {
                    for i in 0..pending.len() {
                        if let Poll::Ready(done) = pending[i].as_mut().poll(cx) {
                            drop(pending.swap_remove(i));
                            return Poll::Ready(done);
                        }
                    }
                    Poll::Pending
                })
                .await;
                for done in completed {
                    next = self.complete_io(request, observed.as_deref_mut(), done)?;
                }
            }
        }
        Ok(next)
    }

    fn complete_io(
        &self,
        request: &mut Request<'_>,
        observed: Option<&mut Observations>,
        done: ::kext4::io::IoCompletion,
    ) -> ::kext4::Result<Step> {
        let Some(observed) = observed else {
            return request.advance(Input::Completion(done), BATCH);
        };
        if let Some((block, image)) = request.metadata_image(observed, &done) {
            self.versions
                .shard(block)
                .lock()
                .remember(image, CACHE_PER_SHARD);
        }
        self.advance(request, Input::Completion(done), observed)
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
                Err(Error::Conflict)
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
