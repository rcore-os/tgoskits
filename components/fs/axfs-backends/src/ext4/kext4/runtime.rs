//! Sync callers park on the same notification that async callers poll.
//! Only detached commits and devices with a blocking-only API need workers.

use alloc::{boxed::Box, collections::VecDeque, sync::Arc, task::Wake};
use core::{
    future::{Future, poll_fn},
    pin::{Pin, pin},
    sync::atomic::{AtomicBool, Ordering},
    task::{Context, Poll, Waker},
};

use atomic_waker::AtomicWaker;
use ax_block::os::{BlockNotification, BlockRuntimeOps, BlockThread, runtime_ops, sync::Mutex};
use ax_fs_ng::block_error_to_vfs_error;
use axfs_ng_vfs::{VfsError, VfsResult};

pub(crate) fn wait<T>(future: impl Future<Output = VfsResult<T>>) -> VfsResult<T> {
    let runtime = runtime_ops().map_err(block_error_to_vfs_error)?;
    if !runtime.can_block() {
        return Err(VfsError::WouldBlock);
    }
    // Only a pending operation needs a parking primitive. Poll again
    // with the real waker before sleeping, including when completion
    // raced with the first poll.
    let mut future = pin!(future);
    if let Poll::Ready(result) = future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        return result;
    }
    let notice = runtime.notification();
    let waker = Waker::from(Arc::new(Notifier(notice.clone())));
    let mut context = Context::from_waker(&waker);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(result) => return result,
            Poll::Pending => notice.wait(),
        }
    }
}

struct Notifier(Arc<dyn BlockNotification>);

impl Wake for Notifier {
    fn wake(self: Arc<Self>) {
        self.0.notify();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.notify();
    }
}

type Work = Box<dyn FnOnce() + Send>;

struct Queue {
    pending: Mutex<VecDeque<Work>>,
    stop: AtomicBool,
    ready: Arc<dyn BlockNotification>,
}

/// A worker never owns its own join handle. Pending jobs drain before exit.
pub(super) struct Worker {
    runtime: &'static dyn BlockRuntimeOps,
    queue: Arc<Queue>,
    _thread: Box<dyn BlockThread>,
}

impl Worker {
    pub(super) fn start(name: &str) -> VfsResult<Self> {
        let runtime = runtime_ops().map_err(block_error_to_vfs_error)?;
        let queue = Arc::new(Queue {
            pending: Mutex::new_initialized(VecDeque::new()),
            stop: AtomicBool::new(false),
            ready: runtime.notification(),
        });
        let consumer = queue.clone();
        let thread = runtime
            .spawn_pinned(
                name.into(),
                runtime.current_cpu(),
                Box::new(move || consumer.run()),
            )
            .map_err(block_error_to_vfs_error)?;
        Ok(Self {
            runtime,
            queue,
            _thread: thread,
        })
    }

    pub(super) fn completion(&self) -> (Waker, Arc<dyn BlockNotification>) {
        let ready = self.runtime.notification();
        (Waker::from(Arc::new(Notifier(ready.clone()))), ready)
    }

    pub(super) fn enqueue(&self, job: Work) {
        self.queue.pending.lock().push_back(job);
        self.queue.ready.notify();
    }

    pub(super) async fn call<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let reply = Arc::new((Mutex::new_initialized(None), AtomicWaker::new()));
        let sender = reply.clone();
        self.enqueue(Box::new(move || {
            let output = job();
            *sender.0.lock() = Some(output);
            sender.1.wake();
        }));
        poll_fn(move |cx| {
            reply.1.register(cx.waker());
            reply.0.lock().take().map_or(Poll::Pending, Poll::Ready)
        })
        .await
    }
}

impl Queue {
    fn run(&self) {
        loop {
            let next = {
                let mut pending = self.pending.lock();
                if pending.is_empty() && self.stop.load(Ordering::Acquire) {
                    return;
                }
                pending.pop_front()
            };
            if let Some(job) = next {
                job();
            } else {
                self.ready.wait();
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // A detached operation can drop the last mount reference from the
        // worker itself. Do not self-join. The queue owns its remaining jobs.
        self.queue.stop.store(true, Ordering::Release);
        self.queue.ready.notify();
    }
}

type Running<T> = Pin<Box<dyn Future<Output = VfsResult<T>> + Send>>;

/// Only an operation past the publication boundary survives caller cancellation.
pub(super) struct Ticket<'a, T: Send + 'static> {
    work: Option<Running<T>>,
    publishing: Arc<AtomicBool>,
    cleanup: &'a Worker,
}

impl<'a, T: Send + 'static> Ticket<'a, T> {
    pub(super) fn new(
        cleanup: &'a Worker,
        start: impl FnOnce(Arc<AtomicBool>) -> Running<T>,
    ) -> Self {
        let publishing = Arc::new(AtomicBool::new(false));
        Self {
            work: Some(start(publishing.clone())),
            publishing,
            cleanup,
        }
    }
}

impl<T: Send + 'static> Future for Ticket<'_, T> {
    type Output = VfsResult<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Some(work) = self.work.as_mut() else {
            return Poll::Ready(Err(VfsError::BadState));
        };
        let progress = work.as_mut().poll(cx);
        if progress.is_ready() {
            self.work = None;
        }
        progress
    }
}

impl<T: Send + 'static> Drop for Ticket<'_, T> {
    fn drop(&mut self) {
        if self.publishing.load(Ordering::Acquire)
            && let Some(future) = self.work.take()
        {
            self.cleanup.enqueue(Box::new(move || {
                if let Err(error) = wait(future) {
                    log::error!("kext4 detached commit failed: {error}");
                }
            }));
        }
    }
}

/// Periodic work holds only a weak engine between checks. In particular,
/// releasing the last mount never has to join its own maintenance thread.
pub(super) struct JournalTimer {
    stop: Arc<dyn BlockNotification>,
    _thread: Box<dyn BlockThread>,
}

impl JournalTimer {
    pub(super) fn start(engine: &Arc<super::Engine>) -> VfsResult<Self> {
        let runtime = runtime_ops().map_err(block_error_to_vfs_error)?;
        let stop = runtime.notification();
        let signal = stop.clone();
        let weak = Arc::downgrade(engine);
        let thread = runtime
            .spawn_pinned(
                "ext4-journal".into(),
                runtime.current_cpu(),
                Box::new(move || {
                    while signal.wait_timeout(core::time::Duration::from_secs(1)) {
                        let Some(engine) = weak.upgrade() else { break };
                        if engine.journal_due()
                            && let Err(error) = wait(engine.flush_due())
                        {
                            if error != VfsError::BadState {
                                log::error!("kext4 periodic writeback failed: {error}");
                            }
                            break;
                        }
                    }
                }),
            )
            .map_err(block_error_to_vfs_error)?;
        Ok(Self {
            stop,
            _thread: thread,
        })
    }
}

impl Drop for JournalTimer {
    fn drop(&mut self) {
        self.stop.notify();
    }
}
