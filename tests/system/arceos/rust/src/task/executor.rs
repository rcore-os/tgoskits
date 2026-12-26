use core::{
    cell::Cell,
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
};
use std::{
    rc::{Rc, Weak},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use ax_std::os::arceos::task::{
    executor::{BlockOnError, DEFAULT_POLL_BATCH, LocalExecutor, block_on, block_on_timeout},
    thread::current::current_thread_handle,
};

struct PendingUntilCancelled(Arc<AtomicBool>);

impl Future for PendingUntilCancelled {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
        Poll::Pending
    }
}

impl Drop for PendingUntilCancelled {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

struct RemoteCompletion(Arc<Mutex<(bool, Option<Waker>)>>);

impl Future for RemoteCompletion {
    type Output = usize;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.0.lock().unwrap();
        if state.0 {
            Poll::Ready(42)
        } else {
            state.1 = Some(context.waker().clone());
            Poll::Pending
        }
    }
}

#[derive(Default)]
struct DeferredWakeState {
    polls: Cell<usize>,
    drops: Cell<usize>,
    can_resume: Cell<bool>,
}

struct DeferredWake {
    executor: Weak<LocalExecutor>,
    first_result: Poll<()>,
    state: Rc<DeferredWakeState>,
}

impl Future for DeferredWake {
    type Output = ();

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let polls = self.state.polls.get();
        self.state.polls.set(polls + 1);
        if polls != 0 {
            assert!(
                self.state.can_resume.get(),
                "the active coroutine must wait for the next outer batch"
            );
            assert_eq!(polls, 1, "the deferred wake must resume exactly once");
            return Poll::Ready(());
        }

        let executor = self.executor.upgrade().unwrap();
        context.waker().wake_by_ref();
        executor.spawn(async {});

        let nested = executor.run_ready_batch();
        assert_eq!(nested.polled(), 1, "only the peer may be polled");
        assert_eq!(nested.completed(), 1, "the peer must complete");
        assert_eq!(
            self.state.polls.get(),
            1,
            "the active poll must be deferred"
        );
        assert_eq!(self.state.drops.get(), 0);
        self.first_result
    }
}

impl Drop for DeferredWake {
    fn drop(&mut self) {
        self.state.drops.set(self.state.drops.get() + 1);
    }
}

fn spawn_deferred_wake(first_result: Poll<()>) -> (Rc<LocalExecutor>, Rc<DeferredWakeState>) {
    let owner = current_thread_handle().unwrap();
    let executor = Rc::new(LocalExecutor::new(owner.wake_handle()).unwrap());
    let state = Rc::new(DeferredWakeState::default());
    executor.spawn(DeferredWake {
        executor: Rc::downgrade(&executor),
        first_result,
        state: Rc::clone(&state),
    });
    (executor, state)
}

fn deferred_wake_is_discarded_on_completion() {
    let (executor, state) = spawn_deferred_wake(Poll::Ready(()));

    let outer = executor.run_ready_batch();
    assert_eq!(outer.polled(), 1);
    assert_eq!(outer.completed(), 1);
    assert_eq!(state.polls.get(), 1);
    assert_eq!(state.drops.get(), 1);
    assert!(!outer.has_more(), "completion must clear the deferred wake");
}

fn deferred_wake_resumes_pending_coroutine() {
    let (executor, state) = spawn_deferred_wake(Poll::Pending);

    let outer = executor.run_ready_batch();
    assert_eq!(outer.polled(), 1);
    assert_eq!(outer.completed(), 0);
    assert_eq!(state.polls.get(), 1);
    assert_eq!(state.drops.get(), 0);
    assert!(outer.has_more(), "the deferred wake must remain ready");

    state.can_resume.set(true);
    let next = executor.run_ready_batch();
    assert_eq!(next.polled(), 1);
    assert_eq!(next.completed(), 1);
    assert_eq!(state.polls.get(), 2);
    assert_eq!(state.drops.get(), 1);
    assert!(!next.has_more());
}

fn nested_batch_retains_unfinished_work() {
    let owner = current_thread_handle().unwrap();
    let executor = LocalExecutor::new(owner.wake_handle()).unwrap();
    let completed = Rc::new(Cell::new(0));

    executor.run(
        async {
            for _ in 0..=DEFAULT_POLL_BATCH {
                let completed = Rc::clone(&completed);
                executor.spawn(async move { completed.set(completed.get() + 1) });
            }

            let batch = executor.run_ready_batch();
            assert_eq!(batch.completed(), DEFAULT_POLL_BATCH);
            assert!(batch.has_more());
        },
        |_| unreachable!("the outer future completes without parking"),
    );

    assert_eq!(completed.get(), DEFAULT_POLL_BATCH);
    assert_eq!(
        executor.run_ready_batch().completed(),
        1,
        "the outer batch must preserve the nested batch's remaining work",
    );
    assert_eq!(completed.get(), DEFAULT_POLL_BATCH + 1);
    assert!(!executor.has_ready());
}

pub fn run() -> crate::TestResult {
    nested_batch_retains_unfinished_work();
    deferred_wake_is_discarded_on_completion();
    deferred_wake_resumes_pending_coroutine();

    // Completion wins when the first poll is ready at an elapsed deadline.
    assert_eq!(
        block_on_timeout(Duration::ZERO, core::future::ready(7)),
        Ok(7)
    );

    let dropped = Arc::new(AtomicBool::new(false));
    assert_eq!(
        block_on_timeout(
            Duration::from_millis(2),
            PendingUntilCancelled(Arc::clone(&dropped))
        ),
        Err(BlockOnError::TimedOut),
    );
    assert!(
        dropped.load(Ordering::Acquire),
        "timeout must destroy the scoped future"
    );

    let state = Arc::new(Mutex::new((false, None::<Waker>)));
    let producer_state = Arc::clone(&state);
    let producer = thread::spawn(move || {
        loop {
            let wake = {
                let mut state = producer_state.lock().unwrap();
                let wake = state.1.take();
                if wake.is_some() {
                    state.0 = true;
                }
                wake
            };
            if let Some(wake) = wake {
                wake.wake();
                break;
            }
            thread::yield_now();
        }
    });
    assert_eq!(block_on(RemoteCompletion(state)), 42);
    producer.join().unwrap();
    Ok(())
}
