//! A sealed transaction owns its buffers through checkpoint. The state lock
//! covers publication and election only. No device operation holds this lock.

use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    future::poll_fn,
    sync::atomic::{AtomicBool, Ordering},
    task::Poll,
};

use ::kext4::{Commit, Error, Input, Request, Result, Step, Writeback};
use atomic_waker::AtomicWaker;
use ax_block::os::sync::Mutex;

use super::{BATCH, Engine};

pub(super) struct Journal {
    pub(super) state: Mutex<State>,
    pub(super) dirty: AtomicBool,
}

pub(super) struct State {
    pub(super) wb: Writeback,
    waiters: Vec<Weak<AtomicWaker>>,
}

impl ::kext4::JournalView for Journal {
    fn inspect<R>(&self, check: impl FnOnce(&Writeback) -> R) -> R {
        check(&self.state.lock().wb)
    }

    fn has_overlay(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }
}

impl Journal {
    pub(super) fn new() -> Self {
        Self {
            dirty: AtomicBool::new(false),
            state: Mutex::new_initialized(State {
                wb: Writeback::default(),
                waiters: Vec::new(),
            }),
        }
    }

    fn notify(&self) {
        let waiters = core::mem::take(&mut self.state.lock().waiters);
        for waker in waiters.into_iter().filter_map(|weak| weak.upgrade()) {
            waker.wake();
        }
    }
}

impl Engine {
    pub(in super::super) fn journal_due(&self) -> bool {
        let now = ax_block::os::time::wall_time().as_secs();
        self.journal.state.lock().wb.due(now)
    }

    pub(super) async fn sync_volume(self: &Arc<Self>) -> Result<()> {
        let target = self.journal.state.lock().wb.request_sync(None);
        self.commit_through(target, true).await
    }

    pub(super) async fn commit_through(
        self: &Arc<Self>,
        target: u64,
        checkpoint: bool,
    ) -> Result<()> {
        while let Some(commit) = self.elect(target, checkpoint).await? {
            self.publish(commit).await?;
        }
        Ok(())
    }

    // Once elected, the owner must either finish or hand the entire
    // publication to a worker before yielding to the caller. A ready device
    // needs neither a context switch nor a second completion notification.
    async fn publish(self: &Arc<Self>, commit: Commit) -> Result<()> {
        let engine = self.clone();
        let mut work = Box::pin(async move { engine.commit(&commit).await });
        match poll_fn(|cx| Poll::Ready(work.as_mut().poll(cx))).await {
            Poll::Ready(result) => result.inspect_err(|_| self.abort_journal()),
            Poll::Pending => {
                let engine = self.clone();
                self.publisher.enqueue(Box::new(move || {
                    let result =
                        super::super::wait(async { work.await.map_err(super::super::vfs_error) });
                    if let Err(error) = result {
                        engine.abort_journal();
                        log::error!("kext4 journal publication failed: {error}");
                    }
                }));
                Ok(())
            }
        }
    }

    async fn elect(&self, target: u64, checkpoint: bool) -> Result<Option<Commit>> {
        let wake = Arc::new(AtomicWaker::new());
        poll_fn(|cx| {
            wake.register(cx.waker());
            let mut state = self.journal.state.lock();
            if self.aborted.load(Ordering::Acquire) {
                return Poll::Ready(Err(Error::Io));
            }
            match state.wb.begin(target) {
                Err(Error::Busy) => {}
                Ok(None) if !state.wb.satisfied(target, checkpoint) => {}
                outcome => return Poll::Ready(outcome),
            }
            let waiter = Arc::downgrade(&wake);
            if !state.waiters.iter().any(|weak| weak.ptr_eq(&waiter)) {
                state.waiters.push(waiter);
            }
            Poll::Pending
        })
        .await
    }

    async fn commit(&self, commit: &Commit) -> Result<()> {
        self.write_journal(commit.publish(&self.core, self.ticket()?)?)
            .await?;
        self.journal.state.lock().wb.committed(commit)?;
        self.journal.notify();
        self.write_journal(commit.checkpoint(&self.core, self.ticket()?)?)
            .await?;
        for block in commit.table_blocks() {
            let pin = self.versions.pin(block);
            let image = self.journal.state.lock().wb.checkpoint_image(commit, pin);
            if let Some(image) = image {
                self.versions
                    .shard(block)
                    .lock()
                    .remember(image, super::CACHE_PER_SHARD);
            }
        }
        {
            let mut state = self.journal.state.lock();
            state.wb.finish(commit)?;
            self.journal
                .dirty
                .store(state.wb.has_images(), Ordering::Release);
        }
        self.journal.notify();
        Ok(())
    }

    async fn write_journal(&self, mut request: Request<'_>) -> Result<()> {
        let mut step = request.advance(Input::Run, BATCH)?;
        loop {
            step = match step {
                Step::SubmitIo(batch) => self.device_batch(&mut request, None, batch, None).await?,
                Step::Complete => {
                    return request.try_take().ok_or(Error::Invalid)?.result.map(|_| ());
                }
                Step::Yield => request.advance(Input::Run, BATCH)?,
                _ => return Err(Error::Invalid),
            };
        }
    }

    pub(in super::super) fn abort_journal(&self) {
        // Serialize the last successful join with the transition to failed.
        let state = self.journal.state.lock();
        self.aborted.store(true, Ordering::Release);
        drop(state);
        self.journal.notify();
    }
}
