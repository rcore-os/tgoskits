//! Wait for namespace publication without keeping the namespace locked.
//! Each operation has a distinct queue. A cancelled waiter unregisters only
//! from its own queue, even if another operation already owns the directory.
use alloc::sync::Arc;
use core::{
    future::poll_fn,
    task::{Poll, Waker},
};

use slab::Slab;

use super::{DirNode, RawSpinLock, VfsResult};
use crate::NamespaceWrite;

struct WaitQueue(RawSpinLock<Option<Slab<Waker>>>);

struct Registration<'a> {
    queue: &'a WaitQueue,
    key: Option<usize>,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key {
            let retired = self.queue.0.lock().as_mut().map(|list| list.remove(key));
            drop(retired);
        }
    }
}

impl WaitQueue {
    async fn wait(&self) {
        let mut registration = Registration {
            queue: self,
            key: None,
        };
        poll_fn(|cx| {
            let next = cx.waker().clone();
            let mut queue = self.0.lock();
            let Some(list) = queue.as_mut() else {
                return Poll::Ready(());
            };
            if let Some(key) = registration.key {
                let old = core::mem::replace(&mut list[key], next);
                drop(queue);
                drop(old);
            } else {
                registration.key = Some(list.insert(next));
            }
            Poll::Pending
        })
        .await
    }

    fn notify(&self) {
        let waiters = self.0.lock().take();
        if let Some(list) = waiters {
            for (_, waker) in list {
                waker.wake();
            }
        }
    }
}

#[derive(Clone)]
enum Pending {
    Publishing(Arc<WaitQueue>),
    // An abandoned backend operation can still reach disk. A distinct token
    // prevents an old flush from clearing a newer recovery requirement.
    Recovering(Arc<()>),
}

pub(super) struct PendingDirectory(RawSpinLock<Option<Pending>>);

impl PendingDirectory {
    pub(super) fn new() -> Self {
        Self(RawSpinLock::new_initialized(None))
    }

    pub(super) fn active(&self) -> bool {
        self.0.lock().is_some()
    }

    pub(super) fn begin(&self) {
        let queue = Arc::new(WaitQueue(RawSpinLock::new_initialized(Some(Slab::new()))));
        *self.0.lock() = Some(Pending::Publishing(queue));
    }

    pub(super) fn release(&self, txn: &mut NamespaceWrite<'_>, cancelled: bool) {
        let next = cancelled.then(|| Pending::Recovering(Arc::new(())));
        let prev = core::mem::replace(&mut *self.0.lock(), next);
        if let Some(Pending::Publishing(queue)) = prev {
            txn.defer(move || queue.notify());
        }
    }
}

impl DirNode {
    pub(super) async fn wait_available(&self) -> VfsResult<()> {
        loop {
            let pending = self.pending.0.lock().clone();
            match pending {
                None => return Ok(()),
                Some(Pending::Publishing(queue)) => queue.wait().await,
                Some(Pending::Recovering(token)) => {
                    self.filesystem().flush_async().await?;
                    let mut state = self.pending.0.lock();
                    if matches!(&*state,Some(Pending::Recovering(now)) if Arc::ptr_eq(now,&token)) {
                        *state = None;
                    }
                }
            }
        }
    }
}
