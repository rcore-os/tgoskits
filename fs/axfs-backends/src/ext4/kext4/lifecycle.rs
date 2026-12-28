//! Snapshot a prefix for sync. Later operations may proceed while it drains.
use alloc::{
    collections::BTreeSet,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{future::poll_fn, task::Poll};

use atomic_waker::AtomicWaker;
use ax_block::os::sync::Mutex;
use axfs_ng_vfs::{VfsError, VfsResult};

#[derive(Default)]
struct State {
    closing: bool,
    next: u64,
    live: BTreeSet<u64>,
    waiters: Vec<Weak<AtomicWaker>>,
}

pub(super) struct Lifecycle(Mutex<State>);

impl Lifecycle {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new_initialized(State::default())))
    }

    pub(super) fn enter(self: &Arc<Self>) -> VfsResult<Admission> {
        let mut state = self.0.lock();
        if state.closing {
            return Err(VfsError::BadState);
        }
        let id = state.next;
        state.next = state.next.checked_add(1).ok_or(VfsError::ValueOverflow)?;
        state.live.insert(id);
        Ok(Admission {
            owner: self.clone(),
            id,
        })
    }

    pub(super) async fn drain(&self, shutdown: bool) {
        let limit = {
            let mut state = self.0.lock();
            state.closing |= shutdown;
            state.next
        };
        self.wait_before(limit).await;
    }

    async fn wait_before(&self, limit: u64) {
        let signal = Arc::new(AtomicWaker::new());
        poll_fn(|cx| {
            signal.register(cx.waker());
            let mut state = self.0.lock();
            if state.live.first().is_none_or(|first| *first >= limit) {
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
}

impl Admission {
    pub(super) async fn drain_earlier(&self) {
        self.owner.wait_before(self.id).await;
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        let waiters = {
            let mut state = self.owner.0.lock();
            state.live.remove(&self.id);
            core::mem::take(&mut state.waiters)
        };
        for wake in waiters.into_iter().filter_map(|weak| weak.upgrade()) {
            wake.wake();
        }
    }
}
