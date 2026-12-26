use std::{
    cell::Cell,
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use ax_std::{
    os::arceos::task::thread::{ThreadHandle, ThreadId, ThreadState},
    sync::MessageQueue,
    thread::{self, JoinHandle},
};

const MESSAGES: usize = 128;

pub fn run() -> crate::TestResult {
    full_and_empty_waits_transfer_ownership();
    producer_consumer_preserves_fifo();
    multiple_peers_deliver_each_message_once();
    Ok(())
}

// Non-Clone, non-Copy and non-Sync messages must still move between threads.
#[derive(Debug)]
struct Message {
    value: Cell<usize>,
    drops: Arc<AtomicUsize>,
}

impl Message {
    fn new(value: usize, drops: &Arc<AtomicUsize>) -> Self {
        Self {
            value: Cell::new(value),
            drops: Arc::clone(drops),
        }
    }
}

impl Drop for Message {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::Release);
    }
}

fn full_and_empty_waits_transfer_ownership() {
    assert!(MessageQueue::<u16>::new(NonZeroUsize::MAX).is_err());
    let drops = Arc::new(AtomicUsize::new(0));
    let queue = Arc::new(MessageQueue::new(NonZeroUsize::new(1).unwrap()).unwrap());
    assert!(queue.try_recv().is_none());
    queue.try_send(Message::new(1, &drops)).unwrap();
    let rejected = queue.try_send(Message::new(2, &drops)).unwrap_err();
    assert_eq!(rejected.value.get(), 2);
    assert_eq!(drops.load(Ordering::Acquire), 0);

    let completed = Arc::new(AtomicBool::new(false));
    let producer_queue = Arc::clone(&queue);
    let producer_completed = Arc::clone(&completed);
    let producer = thread::spawn(move || {
        producer_queue.send(rejected);
        producer_completed.store(true, Ordering::Release);
    });
    wait_blocked(&producer);
    assert!(!completed.load(Ordering::Acquire));
    assert_eq!(queue.recv().value.get(), 1);
    wait_until(|| completed.load(Ordering::Acquire), "full sender wake");
    producer.join().unwrap();
    assert_eq!(queue.try_recv().unwrap().value.get(), 2);
    assert!(queue.try_recv().is_none());
    println!("MESSAGE_QUEUE_FULL_WAKE_OK capacity=1");

    completed.store(false, Ordering::Release);
    let consumer_queue = Arc::clone(&queue);
    let consumer_completed = Arc::clone(&completed);
    let consumer = thread::spawn(move || {
        let message = consumer_queue.recv();
        consumer_completed.store(true, Ordering::Release);
        message
    });
    wait_blocked(&consumer);
    assert!(!completed.load(Ordering::Acquire));
    queue.try_send(Message::new(3, &drops)).unwrap();
    wait_until(|| completed.load(Ordering::Acquire), "empty receiver wake");
    assert_eq!(consumer.join().unwrap().value.get(), 3);
    assert!(queue.try_recv().is_none());
    println!("MESSAGE_QUEUE_EMPTY_WAKE_OK capacity=1");

    queue.send(Message::new(4, &drops));
    drop(queue);
    assert_eq!(drops.load(Ordering::Acquire), 4);
    println!("MESSAGE_QUEUE_OWNERSHIP_OK drops=4");
}

fn producer_consumer_preserves_fifo() {
    let queue = Arc::new(MessageQueue::new(NonZeroUsize::new(3).unwrap()).unwrap());
    let producer_queue = Arc::clone(&queue);
    let producer = thread::spawn(move || {
        for value in 0..MESSAGES {
            producer_queue.send(format!("message-{value}"));
        }
    });
    for value in 0..MESSAGES {
        assert_eq!(queue.recv(), format!("message-{value}"));
    }
    producer.join().unwrap();
    assert!(queue.try_recv().is_none());
    println!("MESSAGE_QUEUE_FIFO_OK messages={MESSAGES} capacity=3");
}

fn multiple_peers_deliver_each_message_once() {
    let queue = Arc::new(MessageQueue::new(NonZeroUsize::new(2).unwrap()).unwrap());
    let mut producers = Vec::new();
    let mut consumers = Vec::new();
    for producer in 0..2 {
        let queue = Arc::clone(&queue);
        producers.push(thread::spawn(move || {
            for value in 0..MESSAGES {
                queue.send(producer * MESSAGES + value);
            }
        }));
    }
    for _ in 0..2 {
        let queue = Arc::clone(&queue);
        consumers.push(thread::spawn(move || {
            (0..MESSAGES).map(|_| queue.recv()).collect::<Vec<_>>()
        }));
    }
    let mut received = Vec::new();
    for consumer in consumers {
        received.extend(consumer.join().unwrap());
    }
    for producer in producers {
        producer.join().unwrap();
    }
    received.sort_unstable();
    assert_eq!(received, (0..2 * MESSAGES).collect::<Vec<_>>());
    assert!(queue.try_recv().is_none());
    println!("MESSAGE_QUEUE_MPMC_OK producers=2 consumers=2 messages=256");
}

fn wait_blocked<T>(worker: &JoinHandle<T>) {
    let raw = worker.thread().id().as_u64().get();
    let id = ThreadId::from_parts(raw as u32, (raw >> 32) as u32);
    let handle = ThreadHandle::lookup(id).expect("queue worker must exist");
    wait_until(|| handle.state() == ThreadState::Blocked, "queue block");
}

fn wait_until(mut condition: impl FnMut() -> bool, phase: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "message queue stalled: {phase}");
        thread::yield_now();
    }
}
