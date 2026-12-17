use alloc::{collections::BTreeMap, sync::Arc};
use core::{
    cell::UnsafeCell,
    hint::spin_loop,
    pin::Pin,
    sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
    task::{Context, Poll},
};

use futures::task::AtomicWaker;

use crate::BusAddr;

static FINISHED_QUEUE_LOG_BUDGET: AtomicUsize = AtomicUsize::new(128);

fn take_queue_log_budget() -> bool {
    FINISHED_QUEUE_LOG_BUDGET
        .try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
            left.checked_sub(1)
        })
        .is_ok()
}

pub struct Finished<C> {
    inner: Arc<FinishedInner<C>>,
}

impl<C> Clone for Finished<C> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

pub struct FinishedInner<C> {
    data: BTreeMap<BusAddr, Arc<FinishedData<C>>>,
}

const SLOT_EMPTY: u8 = 0;
const SLOT_WRITING: u8 = 1;
const SLOT_READY: u8 = 2;
const SLOT_READING: u8 = 3;

pub struct FinishedData<C> {
    taken: AtomicBool,
    abandoned: AtomicBool,
    state: AtomicU8,
    waker: AtomicWaker,
    data: UnsafeCell<Option<C>>,
}

impl<C> FinishedData<C> {
    fn new() -> Self {
        Self {
            state: AtomicU8::new(SLOT_EMPTY),
            taken: AtomicBool::new(false),
            abandoned: AtomicBool::new(false),
            waker: AtomicWaker::new(),
            data: UnsafeCell::new(None),
        }
    }
}

unsafe impl<C: Send> Send for FinishedData<C> {}
unsafe impl<C: Send> Sync for FinishedData<C> {}

unsafe impl<C: Send> Send for FinishedInner<C> {}
unsafe impl<C: Send> Sync for FinishedInner<C> {}

impl<C> FinishedInner<C> {
    fn clear_finished(&self, addr: BusAddr) {
        if let Some(data) = self.data.get(&addr) {
            data.clear();
        }
    }
}

impl<C> Finished<C> {
    pub fn new(addrs: impl Iterator<Item = BusAddr>) -> Self {
        let mut data = BTreeMap::new();

        for addr in addrs {
            data.insert(addr, Arc::new(FinishedData::new()));
        }
        Self {
            inner: Arc::new(FinishedInner { data }),
        }
    }

    pub fn clear_finished(&self, addr: BusAddr) {
        self.inner.clear_finished(addr);
    }

    pub(crate) fn same_queue(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn set_finished(&self, addr: BusAddr, value: C) {
        if !self.try_set_finished(addr, value) && take_queue_log_budget() {
            warn!(
                "usb queue: completion address {:#x} is not registered",
                addr.raw()
            );
        }
    }

    pub fn try_set_finished(&self, addr: BusAddr, value: C) -> bool {
        if let Some(slot) = self.inner.data.get(&addr) {
            slot.set_finished(value);
            true
        } else {
            false
        }
    }

    pub fn get_finished(&self, addr: BusAddr) -> Option<C> {
        self.waiter(addr).get_finished()
    }

    fn waiter(&self, addr: BusAddr) -> &FinishedData<C> {
        let slot = self.inner.data.get(&addr).unwrap();
        if slot.taken.load(Ordering::Acquire) {
            panic!("waiter called after take_waiter");
        }

        slot
    }

    pub fn register_cx(&self, addr: BusAddr, cx: &mut core::task::Context<'_>) {
        self.waiter(addr).register(cx.waker());
    }

    pub fn take_waiter(&self, addr: BusAddr) -> TWaiter<C> {
        let data = self.inner.data.get(&addr).unwrap();
        if data.taken.swap(true, Ordering::AcqRel) {
            panic!("take_waiter called multiple times for the same addr");
        }
        data.abandoned.store(false, Ordering::Release);
        TWaiter {
            finished: data.clone(),
            completed: false,
        }
    }
}

pub struct TWaiter<C> {
    finished: Arc<FinishedData<C>>,
    completed: bool,
}

impl<C> Drop for TWaiter<C> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        self.finished.waker.take();
        self.finished.abandoned.store(true, Ordering::SeqCst);
        if self.finished.get_finished().is_some() {
            self.finished.abandoned.store(false, Ordering::Release);
            self.finished.taken.store(false, Ordering::Release);
        }
    }
}

impl<C> Future for TWaiter<C> {
    type Output = C;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Some(res) = this.finished.get_finished() {
            this.completed = true;
            this.finished.taken.store(false, Ordering::Release);
            return Poll::Ready(res);
        }
        this.finished.register(cx.waker());
        match this.finished.get_finished() {
            Some(res) => {
                this.completed = true;
                this.finished.taken.store(false, Ordering::Release);
                Poll::Ready(res)
            }
            None => Poll::Pending,
        }
    }
}

impl<C> FinishedData<C> {
    pub fn register(&self, waker: &core::task::Waker) {
        self.waker.register(waker);
    }

    fn clear(&self) {
        if self.taken.load(Ordering::Acquire) {
            return;
        }
        loop {
            match self.state.load(Ordering::Acquire) {
                SLOT_EMPTY => return,
                SLOT_READY => {
                    if self
                        .state
                        .compare_exchange(
                            SLOT_READY,
                            SLOT_READING,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        unsafe {
                            (*self.data.get()).take();
                        }
                        self.state.store(SLOT_EMPTY, Ordering::Release);
                        return;
                    }
                }
                SLOT_WRITING | SLOT_READING => spin_loop(),
                _ => {
                    self.state.store(SLOT_EMPTY, Ordering::Release);
                    return;
                }
            }
        }
    }

    pub fn set_finished(&self, value: C) {
        if self
            .state
            .compare_exchange(
                SLOT_EMPTY,
                SLOT_WRITING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            if take_queue_log_budget() {
                warn!("usb queue: dropping duplicate completion for busy slot");
            }
            return;
        }

        unsafe {
            *self.data.get() = Some(value);
        }
        self.state.store(SLOT_READY, Ordering::SeqCst);
        if self.abandoned.load(Ordering::SeqCst) {
            if self.get_finished().is_some() {
                self.abandoned.store(false, Ordering::Release);
                self.taken.store(false, Ordering::Release);
            }
            return;
        }
        self.waker.wake();
    }

    pub fn get_finished(&self) -> Option<C> {
        if self
            .state
            .compare_exchange(
                SLOT_READY,
                SLOT_READING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return None;
        }
        let value = unsafe { (*self.data.get()).take() };
        self.state.store(SLOT_EMPTY, Ordering::Release);
        value
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::{
        future::Future,
        pin::Pin,
        ptr,
        task::{Context, Poll, RawWaker, RawWakerVTable, Waker},
    };
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use super::*;

    fn noop_waker() -> Waker {
        fn clone(_: *const ()) -> RawWaker {
            RawWaker::new(ptr::null(), &VTABLE)
        }
        fn noop(_: *const ()) {}
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
        // SAFETY: VTABLE functions are stateless no-ops.
        unsafe { Waker::from_raw(RawWaker::new(ptr::null(), &VTABLE)) }
    }

    #[test]
    fn waiter_releases_slot_after_completion_for_address_reuse() {
        let addr = BusAddr::from(0x1000u64);
        let finished = Finished::<u32>::new([addr].into_iter());
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        let mut waiter = finished.take_waiter(addr);
        assert_eq!(Pin::new(&mut waiter).poll(&mut cx), Poll::Pending);

        finished.set_finished(addr, 1);
        assert_eq!(Pin::new(&mut waiter).poll(&mut cx), Poll::Ready(1));
        drop(waiter);

        let mut reused = finished.take_waiter(addr);
        assert_eq!(Pin::new(&mut reused).poll(&mut cx), Poll::Pending);
        finished.set_finished(addr, 2);
        assert_eq!(Pin::new(&mut reused).poll(&mut cx), Poll::Ready(2));
    }

    #[test]
    fn cancelled_pending_waiter_blocks_reuse_until_delayed_completion() {
        let addr = BusAddr::from(0x2000u64);
        let finished = Finished::<u32>::new([addr].into_iter());
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        let mut waiter = finished.take_waiter(addr);
        assert_eq!(Pin::new(&mut waiter).poll(&mut cx), Poll::Pending);
        drop(waiter);

        // Even if the ring calls clear_finished() before take_waiter(), the slot
        // must remain occupied until hardware finishes the abandoned command.
        finished.clear_finished(addr);
        let reuse_before_completion = catch_unwind(AssertUnwindSafe(|| {
            let _ = finished.take_waiter(addr);
        }));
        assert!(reuse_before_completion.is_err());

        // Delayed completion drains the stale event and releases the slot.
        finished.set_finished(addr, 100);
        finished.clear_finished(addr);

        // Subsequent reuse must not observe the stale completion.
        let mut next = finished.take_waiter(addr);
        assert_eq!(Pin::new(&mut next).poll(&mut cx), Poll::Pending);
        finished.set_finished(addr, 200);
        assert_eq!(Pin::new(&mut next).poll(&mut cx), Poll::Ready(200));
    }

    #[test]
    fn cancelled_waiter_after_completion_already_arrived_releases_slot() {
        let addr = BusAddr::from(0x3000u64);
        let finished = Finished::<u32>::new([addr].into_iter());
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        let waiter = finished.take_waiter(addr);
        finished.set_finished(addr, 42);
        // Drop without polling: stale completion should be drained and slot released.
        drop(waiter);

        let mut next = finished.take_waiter(addr);
        assert_eq!(Pin::new(&mut next).poll(&mut cx), Poll::Pending);
        finished.set_finished(addr, 99);
        assert_eq!(Pin::new(&mut next).poll(&mut cx), Poll::Ready(99));
    }
}
