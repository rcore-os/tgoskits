use alloc::{collections::VecDeque, sync::Arc};

#[cfg(any(test, axtest, feature = "cache"))]
use super::waiters::AsyncWaiter;
use super::waiters::{AsyncWaiters, CapacityWaiters};
use crate::{
    BlockError,
    os::{BlockNotification, runtime_ops, sync::RawSpinLock},
};

pub(super) enum SendError<T> {
    Full(T),
    Closed(T),
}

pub(super) struct BoundedChannel<T> {
    state: RawSpinLock<ChannelState<T>>,
    capacity: usize,
    item_ready: Arc<dyn BlockNotification>,
    space_waiters: CapacityWaiters,
    space_async_waiters: AsyncWaiters,
    #[cfg(test)]
    space_wait_hook: RawSpinLock<Option<alloc::boxed::Box<dyn FnOnce() + Send>>>,
}

struct ChannelState<T> {
    queue: VecDeque<T>,
    closed: bool,
}

impl<T> BoundedChannel<T> {
    pub(super) fn with_item_notification(
        capacity: usize,
        item_ready: Arc<dyn BlockNotification>,
    ) -> Result<Self, BlockError> {
        if capacity == 0 {
            return Err(BlockError::InvalidRequest);
        }
        Ok(Self::new(capacity, item_ready))
    }

    fn new(capacity: usize, item_ready: Arc<dyn BlockNotification>) -> Self {
        Self {
            state: RawSpinLock::new_initialized(ChannelState {
                queue: VecDeque::with_capacity(capacity),
                closed: false,
            }),
            capacity,
            item_ready,
            space_waiters: CapacityWaiters::new(),
            space_async_waiters: AsyncWaiters::new(),
            #[cfg(test)]
            space_wait_hook: RawSpinLock::new_initialized(None),
        }
    }

    #[cfg(any(test, axtest, feature = "cache"))]
    pub(super) fn try_enqueue_no_notify(&self, value: T) -> Result<usize, SendError<T>> {
        self.enqueue_no_notify(value, true)
    }

    #[cfg(any(test, axtest, feature = "cache"))]
    pub(super) fn try_enqueue_no_notify_nowait(&self, value: T) -> Result<usize, SendError<T>> {
        self.enqueue_no_notify(value, false)
    }

    fn enqueue_no_notify(&self, value: T, may_wait_for_lock: bool) -> Result<usize, SendError<T>> {
        let mut state = if may_wait_for_lock {
            self.state.lock_irqsave()
        } else {
            let Some(state) = self.state.try_lock_irqsave() else {
                return Err(SendError::Full(value));
            };
            state
        };
        if state.closed {
            return Err(SendError::Closed(value));
        }
        if state.queue.len() >= self.capacity {
            return Err(SendError::Full(value));
        }
        state.queue.push_back(value);
        Ok(self.capacity - state.queue.len())
    }

    pub(super) fn notify_enqueued(&self, available: usize) {
        self.item_ready.notify();
        self.space_waiters.notify_available(available);
    }

    #[cfg(any(test, axtest, feature = "cache"))]
    pub(super) fn listen_for_space(&self) -> AsyncWaiter {
        self.space_async_waiters.listen()
    }

    #[cfg(test)]
    pub(super) fn set_space_wait_hook(&self, hook: impl FnOnce() + Send + 'static) {
        let previous = self
            .space_wait_hook
            .lock_irqsave()
            .replace(alloc::boxed::Box::new(hook));
        assert!(
            previous.is_none(),
            "channel space wait hook already installed"
        );
    }

    #[cfg(test)]
    pub(super) fn run_space_wait_hook(&self) {
        let hook = self.space_wait_hook.lock_irqsave().take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(super) fn set_capacity_registration_hook(&self, hook: impl FnOnce() + Send + 'static) {
        self.space_waiters.set_registration_hook(hook);
    }

    #[cfg(test)]
    pub(super) fn state_is_unlocked(&self) -> bool {
        self.state.try_lock_irqsave().is_some()
    }

    #[cfg(test)]
    pub(super) fn with_state_lock_held<R>(&self, f: impl FnOnce() -> R) -> R {
        let _state = self.state.lock_irqsave();
        f()
    }

    pub(super) fn send(&self, mut value: T, nowait: bool) -> Result<(), SendError<T>> {
        loop {
            let can_block = runtime_ops().is_ok_and(|ops| ops.can_block());
            match self.enqueue_no_notify(value, !nowait && can_block) {
                Ok(available) => {
                    self.notify_enqueued(available);
                    return Ok(());
                }
                Err(SendError::Closed(value)) => return Err(SendError::Closed(value)),
                Err(SendError::Full(next)) => {
                    value = next;
                }
            }

            if nowait || !can_block {
                return Err(SendError::Full(value));
            }
            if self
                .space_waiters
                .wait_for(1, || {
                    let state = self.state.lock_irqsave();
                    if state.closed {
                        self.capacity
                    } else {
                        self.capacity - state.queue.len()
                    }
                })
                .is_err()
            {
                return Err(SendError::Full(value));
            }
        }
    }

    pub(super) fn send_many(
        &self,
        mut values: VecDeque<T>,
        nowait: bool,
    ) -> Result<(), SendError<VecDeque<T>>> {
        if values.is_empty() {
            return Ok(());
        }
        if values.len() > self.capacity {
            return Err(SendError::Full(values));
        }
        loop {
            let can_block = runtime_ops().is_ok_and(|ops| ops.can_block());
            let available = {
                let mut state = if nowait || !can_block {
                    let Some(state) = self.state.try_lock_irqsave() else {
                        return Err(SendError::Full(values));
                    };
                    state
                } else {
                    self.state.lock_irqsave()
                };
                if state.closed {
                    return Err(SendError::Closed(values));
                }
                if self.capacity - state.queue.len() >= values.len() {
                    state.queue.append(&mut values);
                    Some(self.capacity - state.queue.len())
                } else {
                    None
                }
            };
            if let Some(available) = available {
                self.notify_enqueued(available);
                return Ok(());
            }

            if nowait || !can_block {
                return Err(SendError::Full(values));
            }
            if self
                .space_waiters
                .wait_for(values.len(), || {
                    let state = self.state.lock_irqsave();
                    if state.closed {
                        self.capacity
                    } else {
                        self.capacity - state.queue.len()
                    }
                })
                .is_err()
            {
                return Err(SendError::Full(values));
            }
        }
    }

    pub(super) fn try_recv(&self) -> Option<T> {
        let (value, available) = {
            let mut state = self.state.lock_irqsave();
            let value = state.queue.pop_front();
            let available = self.capacity - state.queue.len();
            (value, available)
        };
        if value.is_some() {
            self.space_waiters.notify_available(available);
            self.space_async_waiters.notify_all();
        }
        value
    }

    pub(super) fn try_recv_many(&self, values: &mut VecDeque<T>, limit: usize) -> usize {
        if limit == 0 {
            return 0;
        }
        let (received, available) = {
            let mut state = self.state.lock_irqsave();
            let received = limit.min(state.queue.len());
            values.extend(state.queue.drain(..received));
            (received, self.capacity - state.queue.len())
        };
        if received != 0 {
            self.space_waiters.notify_available(available);
            self.space_async_waiters.notify_all();
        }
        received
    }

    #[cfg(test)]
    pub(super) fn recv(&self) -> Option<T> {
        loop {
            let received = {
                let mut state = self.state.lock_irqsave();
                if let Some(value) = state.queue.pop_front() {
                    Some((value, self.capacity - state.queue.len()))
                } else {
                    if state.closed {
                        return None;
                    }
                    None
                }
            };
            if let Some((value, available)) = received {
                self.space_waiters.notify_available(available);
                self.space_async_waiters.notify_all();
                return Some(value);
            }
            self.item_ready.wait();
        }
    }

    pub(super) fn close(&self) {
        {
            self.state.lock_irqsave().closed = true;
        }
        self.item_ready.notify();
        self.space_waiters.notify_all();
        self.space_async_waiters.notify_all();
    }

    pub(super) fn is_closed(&self) -> bool {
        #[cfg(test)]
        assert!(
            !crate::os::sync::current_thread_holds_irq_mutex(),
            "channel state must be inspected without an outer runtime lock"
        );
        self.state.lock_irqsave().closed
    }

    pub(super) fn is_closed_and_empty(&self) -> bool {
        #[cfg(test)]
        assert!(
            !crate::os::sync::current_thread_holds_irq_mutex(),
            "channel state must be inspected without an outer runtime lock"
        );
        let state = self.state.lock_irqsave();
        state.closed && state.queue.is_empty()
    }

    #[cfg(test)]
    fn blocked_sender_count(&self) -> usize {
        self.space_waiters.len()
    }

    #[cfg(test)]
    pub(super) fn queued_len(&self) -> usize {
        self.state.lock_irqsave().queue.len()
    }
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;
    use core::time::Duration;
    use std::{
        sync::{Condvar, Mutex, mpsc},
        thread,
    };

    use super::*;

    struct WindowNotification {
        pending: Mutex<bool>,
        ready: Condvar,
        entered_wait: Mutex<usize>,
        entered_ready: Condvar,
    }

    impl WindowNotification {
        fn new() -> Self {
            Self {
                pending: Mutex::new(false),
                ready: Condvar::new(),
                entered_wait: Mutex::new(0),
                entered_ready: Condvar::new(),
            }
        }

        fn wait_until_waiter_count(&self, count: usize) {
            let mut entered = self.entered_wait.lock().unwrap();
            while *entered < count {
                entered = self.entered_ready.wait(entered).unwrap();
            }
        }

        fn publish(&self) {
            *self.pending.lock().unwrap() = true;
            self.ready.notify_one();
        }
    }

    impl BlockNotification for WindowNotification {
        fn notify(&self) {
            self.publish();
        }

        #[track_caller]
        fn wait(&self) {
            *self.entered_wait.lock().unwrap() += 1;
            self.entered_ready.notify_one();
            let mut pending = self.pending.lock().unwrap();
            while !*pending {
                pending = self.ready.wait(pending).unwrap();
            }
            *pending = false;
        }

        #[track_caller]
        fn wait_timeout(&self, duration: Duration) -> bool {
            let mut pending = self.pending.lock().unwrap();
            if !*pending {
                let (next, timeout) = self.ready.wait_timeout(pending, duration).unwrap();
                pending = next;
                if timeout.timed_out() && !*pending {
                    return true;
                }
            }
            *pending = false;
            false
        }
    }

    fn wait_for_sender(waiting: &mpsc::Receiver<()>) {
        waiting
            .recv_timeout(Duration::from_secs(2))
            .expect("sender did not reach the capacity wait");
    }

    #[test]
    fn notification_between_empty_check_and_sleep_is_not_lost() {
        crate::os::task::install_test_runtime_ops();
        let notification = Arc::new(WindowNotification::new());
        let channel =
            Arc::new(BoundedChannel::with_item_notification(1, notification.clone()).unwrap());
        let receiver = Arc::clone(&channel);
        let join = thread::spawn(move || receiver.recv());

        notification.wait_until_waiter_count(1);
        assert!(channel.send(17, false).is_ok());
        assert_eq!(join.join().unwrap(), Some(17));
    }

    #[test]
    fn full_channel_rejects_nowait_and_blocks_regular_sender() {
        crate::os::task::install_test_runtime_ops();
        let notification = Arc::new(WindowNotification::new());
        let channel = Arc::new(BoundedChannel::with_item_notification(1, notification).unwrap());
        assert!(channel.send(1, false).is_ok());

        match channel.send(2, true) {
            Err(SendError::Full(2)) => {}
            _ => panic!("NOWAIT submission did not report a full channel"),
        }

        let sender = Arc::clone(&channel);
        let (waiting_tx, waiting_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let join = thread::spawn(move || {
            crate::os::task::observe_next_wait(waiting_tx);
            let result = sender.send(3, false);
            done_tx.send(result.is_ok()).unwrap();
        });
        wait_for_sender(&waiting_rx);
        assert_eq!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        assert_eq!(channel.recv(), Some(1));
        assert!(done_rx.recv_timeout(Duration::from_secs(1)).unwrap());
        assert_eq!(channel.recv(), Some(3));
        join.join().unwrap();
    }

    #[test]
    fn nowait_sender_never_sleeps_on_channel_owner() {
        crate::os::task::install_test_runtime_ops();
        let notification = Arc::new(WindowNotification::new());
        let channel = BoundedChannel::with_item_notification(1, notification).unwrap();
        let owner = channel.state.lock_irqsave();

        assert!(matches!(channel.send(1, true), Err(SendError::Full(1))));
        drop(owner);
        assert!(channel.send(1, true).is_ok());
    }

    #[test]
    fn nonblocking_sender_never_waits_on_channel_owner() {
        crate::os::task::install_test_runtime_ops();
        let notification = Arc::new(WindowNotification::new());
        let channel = Arc::new(BoundedChannel::with_item_notification(1, notification).unwrap());
        let owner_channel = Arc::clone(&channel);
        let (locked_tx, locked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let owner = thread::spawn(move || {
            owner_channel.with_state_lock_held(|| {
                locked_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
        });
        locked_rx.recv().unwrap();

        let contender_channel = Arc::clone(&channel);
        let (result_tx, result_rx) = mpsc::channel();
        let contender = thread::spawn(move || {
            let _can_block = crate::os::task::test_can_block(false);
            let returned_full = matches!(contender_channel.send(1, false), Err(SendError::Full(1)));
            result_tx.send(returned_full).unwrap();
        });

        let result_while_locked = result_rx.recv_timeout(Duration::from_secs(1));
        release_tx.send(()).unwrap();
        owner.join().unwrap();
        contender.join().unwrap();

        assert_eq!(result_while_locked, Ok(true));
    }

    #[test]
    fn batch_receive_releases_channel_capacity() {
        let item_ready: Arc<dyn BlockNotification> = Arc::new(WindowNotification::new());
        let channel = BoundedChannel::new(4, item_ready);
        assert!(
            channel
                .send_many(VecDeque::from([1, 2, 3, 4]), true)
                .is_ok()
        );

        let mut received = VecDeque::with_capacity(4);
        assert_eq!(channel.try_recv_many(&mut received, 4), 4);

        assert_eq!(received, VecDeque::from([1, 2, 3, 4]));
        assert_eq!(channel.blocked_sender_count(), 0);
    }

    #[test]
    fn batch_receive_wakes_every_blocked_sender() {
        crate::os::task::install_test_runtime_ops();
        let item_ready: Arc<dyn BlockNotification> = Arc::new(WindowNotification::new());
        let channel = Arc::new(BoundedChannel::new(4, item_ready));
        assert!(
            channel
                .send_many(VecDeque::from([0, 1, 2, 3]), true)
                .is_ok()
        );

        let (done_tx, done_rx) = mpsc::channel();
        let mut joins = Vec::new();
        let (waiting_tx, waiting_rx) = mpsc::channel();
        for value in 4..8 {
            let waiting = waiting_tx.clone();
            let sender = Arc::clone(&channel);
            let done_tx = done_tx.clone();
            joins.push(thread::spawn(move || {
                crate::os::task::observe_next_wait(waiting);
                assert!(sender.send(value, false).is_ok());
                done_tx.send(()).unwrap();
            }));
        }
        drop(done_tx);
        for _ in 0..4 {
            wait_for_sender(&waiting_rx);
        }
        assert_eq!(channel.blocked_sender_count(), 4);

        let mut received = VecDeque::new();
        assert_eq!(channel.try_recv_many(&mut received, 4), 4);
        for _ in 0..4 {
            done_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        }
        for join in joins {
            join.join().unwrap();
        }
    }

    #[test]
    fn one_released_slot_wakes_only_one_blocked_sender() {
        crate::os::task::install_test_runtime_ops();
        let item_ready: Arc<dyn BlockNotification> = Arc::new(WindowNotification::new());
        let channel = Arc::new(BoundedChannel::new(4, item_ready));
        assert!(
            channel
                .send_many(VecDeque::from([0, 1, 2, 3]), true)
                .is_ok()
        );

        let (done_tx, done_rx) = mpsc::channel();
        let mut joins = Vec::new();
        let (waiting_tx, waiting_rx) = mpsc::channel();
        for value in 4..8 {
            let waiting = waiting_tx.clone();
            let sender = Arc::clone(&channel);
            let done_tx = done_tx.clone();
            joins.push(thread::spawn(move || {
                crate::os::task::observe_next_wait(waiting);
                assert!(sender.send(value, false).is_ok());
                done_tx.send(()).unwrap();
            }));
        }
        drop(done_tx);
        for _ in 0..4 {
            wait_for_sender(&waiting_rx);
        }
        assert_eq!(channel.blocked_sender_count(), 4);

        assert!(channel.try_recv().is_some());
        done_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(channel.blocked_sender_count(), 3);
        assert_eq!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty));

        let mut received = VecDeque::new();
        assert_eq!(channel.try_recv_many(&mut received, 4), 4);
        for _ in 0..3 {
            done_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        }
        for join in joins {
            join.join().unwrap();
        }
    }

    #[test]
    fn released_capacity_skips_a_batch_that_cannot_fit() {
        crate::os::task::install_test_runtime_ops();
        let item_ready: Arc<dyn BlockNotification> = Arc::new(WindowNotification::new());
        let channel = Arc::new(BoundedChannel::new(4, item_ready));
        assert!(
            channel
                .send_many(VecDeque::from([0, 1, 2, 3]), true)
                .is_ok()
        );

        let (waiting_tx, waiting_rx) = mpsc::channel();
        let batch_wait = waiting_tx.clone();
        let batch_sender = Arc::clone(&channel);
        let (batch_tx, batch_rx) = mpsc::channel();
        let batch_join = thread::spawn(move || {
            crate::os::task::observe_next_wait(batch_wait);
            assert!(
                batch_sender
                    .send_many(VecDeque::from([4, 5, 6, 7]), false)
                    .is_ok()
            );
            batch_tx.send(()).unwrap();
        });
        wait_for_sender(&waiting_rx);
        assert_eq!(channel.blocked_sender_count(), 1);

        let single_sender = Arc::clone(&channel);
        let (single_tx, single_rx) = mpsc::channel();
        let single_join = thread::spawn(move || {
            crate::os::task::observe_next_wait(waiting_tx);
            assert!(single_sender.send(8, false).is_ok());
            single_tx.send(()).unwrap();
        });
        wait_for_sender(&waiting_rx);
        assert_eq!(channel.blocked_sender_count(), 2);

        assert!(channel.try_recv().is_some());
        single_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(batch_rx.try_recv(), Err(mpsc::TryRecvError::Empty));

        let mut received = VecDeque::new();
        assert_eq!(channel.try_recv_many(&mut received, 4), 4);
        batch_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        single_join.join().unwrap();
        batch_join.join().unwrap();
    }
}
