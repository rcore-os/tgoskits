use std::{
    cell::Cell,
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use ax_std::{
    os::arceos::task::{
        sched::{RtPriority, SchedulePolicy},
        thread::current,
    },
    sync::{MessageQueue, TryReserveError, WaitOrder},
    thread,
};
use ax_task::{
    sync::{Mutex, PiWaitError},
    thread::ThreadState,
};

use super::rt_support::{cpu_mask, pin_current_to_cpu, wait_blocked, wait_until};

const MESSAGES: usize = 128;

pub fn run() -> crate::TestResult {
    let owner = current::current_thread_handle().unwrap();
    let original_policy = owner.base_policy();
    let original_affinity = owner.affinity().unwrap();

    full_and_empty_waits_transfer_ownership();
    zst_and_repeated_fill_drain_respect_logical_capacity();
    producer_consumer_preserves_fifo();
    bidirectional_wait_order_and_rekey(&owner, original_policy);
    external_pi_mutex_donation_reorders_queue_waiter();
    reserved_permit_cannot_be_stolen(&owner, original_policy);
    transfer_guard_rollback_and_drop_cleanup();
    multiple_peers_deliver_each_message_once();

    owner.set_policy(original_policy).unwrap();
    current::set_current_thread_affinity(original_affinity).unwrap();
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

#[derive(Debug, Eq, PartialEq)]
struct ZeroSized;

const _: () = assert!(core::mem::size_of::<ZeroSized>() == 0);

fn full_and_empty_waits_transfer_ownership() {
    let overflow: Result<MessageQueue<u16>, TryReserveError> =
        MessageQueue::<u16>::new(NonZeroUsize::MAX);
    assert!(overflow.is_err());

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

fn zst_and_repeated_fill_drain_respect_logical_capacity() {
    let zst_cap = NonZeroUsize::new(4).unwrap();
    let zst_queue = MessageQueue::new(zst_cap).unwrap();
    for _ in 0..3 {
        for _ in 0..zst_cap.get() {
            assert_eq!(zst_queue.try_send(ZeroSized), Ok(()));
        }
        assert_eq!(zst_queue.try_send(ZeroSized), Err(ZeroSized));
        for _ in 0..zst_cap.get() {
            assert_eq!(zst_queue.try_recv(), Some(ZeroSized));
        }
        assert_eq!(zst_queue.try_recv(), None);
    }

    let drops = Arc::new(AtomicUsize::new(0));
    let n = 3;
    let queue =
        MessageQueue::with_order(NonZeroUsize::new(n).unwrap(), WaitOrder::Priority).unwrap();
    for round in 0..3 {
        for idx in 0..n {
            assert!(
                queue
                    .try_send(Message::new(round * n + idx, &drops))
                    .is_ok()
            );
        }
        let overflow = queue.try_send(Message::new(999, &drops)).unwrap_err();
        assert_eq!(overflow.value.get(), 999);
        drop(overflow);
        for idx in 0..n {
            assert_eq!(queue.try_recv().unwrap().value.get(), round * n + idx);
        }
        assert!(queue.try_recv().is_none());
    }
    assert_eq!(drops.load(Ordering::Acquire), 3 * (n + 1));
    println!("MESSAGE_QUEUE_ZST_CAPACITY_OK capacity=4");
}

fn producer_consumer_preserves_fifo() {
    let queue = Arc::new(MessageQueue::new(NonZeroUsize::new(3).unwrap()).unwrap());
    let producer_done = Arc::new(AtomicBool::new(false));
    let consumer_done = Arc::new(AtomicBool::new(false));

    let producer_queue = Arc::clone(&queue);
    let producer_flag = Arc::clone(&producer_done);
    let producer = thread::spawn(move || {
        for value in 0..MESSAGES {
            producer_queue.send(format!("message-{value}"));
        }
        producer_flag.store(true, Ordering::Release);
    });

    let consumer_queue = Arc::clone(&queue);
    let consumer_flag = Arc::clone(&consumer_done);
    let consumer = thread::spawn(move || {
        let mut received = Vec::with_capacity(MESSAGES);
        for _ in 0..MESSAGES {
            received.push(consumer_queue.recv());
        }
        consumer_flag.store(true, Ordering::Release);
        received
    });

    wait_until(
        || producer_done.load(Ordering::Acquire),
        "FIFO producer did not finish",
    );
    wait_until(
        || consumer_done.load(Ordering::Acquire),
        "FIFO consumer did not finish",
    );
    producer.join().unwrap();
    let received = consumer.join().unwrap();
    assert_eq!(received.len(), MESSAGES);
    for (value, item) in received.into_iter().enumerate() {
        assert_eq!(item, format!("message-{value}"));
    }
    assert!(queue.try_recv().is_none());
    println!("MESSAGE_QUEUE_FIFO_OK messages={MESSAGES} capacity=3");
}

fn bidirectional_wait_order_and_rekey(
    owner: &ax_std::os::arceos::task::thread::ThreadHandle,
    original_policy: SchedulePolicy,
) {
    pin_current_to_cpu(0);
    let cases: [(WaitOrder, &[u8], usize); 5] = [
        (WaitOrder::Fifo, &[], 0),
        (WaitOrder::Priority, &[], 1),
        (WaitOrder::Priority, &[80], 0),
        // After lowering from 90 back to 60 (matching worker 1's RR 60),
        // the original arrival sequence must break the tie in favor of worker 0.
        (WaitOrder::Priority, &[90, 60], 0),
        (WaitOrder::Priority, &[90, 20], 1),
    ];

    // Direction 1: empty-queue receivers.
    for (case_idx, &(order, rekey_steps, expected_winner)) in cases.iter().enumerate() {
        let queue =
            Arc::new(MessageQueue::with_order(NonZeroUsize::new(1).unwrap(), order).unwrap());
        let spawn_receiver = |policy| {
            let queue = Arc::clone(&queue);
            let received = Arc::new(AtomicUsize::new(usize::MAX));
            let received_clone = Arc::clone(&received);
            let task = ax_std::os::arceos::thread::builder("mq-order-recv".into())
                .affinity(cpu_mask(0))
                .policy(policy)
                .spawn(move || {
                    let id = queue.recv();
                    received_clone.store(id, Ordering::Release);
                })
                .unwrap();
            wait_until(
                || task.state() == ThreadState::Blocked,
                "receiver did not block",
            );
            (task, received)
        };

        let (first, first_got) = spawn_receiver(SchedulePolicy::default());
        let (second, second_got) =
            spawn_receiver(SchedulePolicy::round_robin(RtPriority::new(60).unwrap()));

        for &prio in rekey_steps {
            first
                .set_policy(SchedulePolicy::fifo(RtPriority::new(prio).unwrap()))
                .unwrap();
        }

        let first_id = case_idx * 10 + 1;
        let second_id = case_idx * 10 + 2;
        assert!(queue.try_send(first_id).is_ok());
        wait_until(
            || {
                first_got.load(Ordering::Acquire) != usize::MAX
                    || second_got.load(Ordering::Acquire) != usize::MAX
            },
            "first receiver did not wake with granted item",
        );
        let winner_got = if expected_winner == 0 {
            &first_got
        } else {
            &second_got
        };
        assert_eq!(winner_got.load(Ordering::Acquire), first_id);

        assert!(queue.try_send(second_id).is_ok());
        wait_until(
            || {
                first_got.load(Ordering::Acquire) != usize::MAX
                    && second_got.load(Ordering::Acquire) != usize::MAX
            },
            "second receiver did not finish",
        );
        let loser_got = if expected_winner == 0 {
            &second_got
        } else {
            &first_got
        };
        assert_eq!(loser_got.load(Ordering::Acquire), second_id);
        assert_eq!(first.join().unwrap(), 0);
        assert_eq!(second.join().unwrap(), 0);
    }

    // Direction 2: full-queue senders.
    for (case_idx, &(order, rekey_steps, expected_winner)) in cases.iter().enumerate() {
        let queue =
            Arc::new(MessageQueue::with_order(NonZeroUsize::new(1).unwrap(), order).unwrap());
        let sentinel = 900 + case_idx;
        queue.try_send(sentinel).unwrap();

        let id0 = 1000 + case_idx * 10;
        let id1 = 1000 + case_idx * 10 + 1;
        let spawn_sender = |msg_id, policy| {
            let queue = Arc::clone(&queue);
            let sent = Arc::new(AtomicBool::new(false));
            let sent_clone = Arc::clone(&sent);
            let task = ax_std::os::arceos::thread::builder("mq-order-send".into())
                .affinity(cpu_mask(0))
                .policy(policy)
                .spawn(move || {
                    queue.send(msg_id);
                    sent_clone.store(true, Ordering::Release);
                })
                .unwrap();
            wait_until(
                || task.state() == ThreadState::Blocked,
                "sender did not block",
            );
            (task, sent)
        };

        let (first, first_sent) = spawn_sender(id0, SchedulePolicy::default());
        let (second, second_sent) = spawn_sender(
            id1,
            SchedulePolicy::round_robin(RtPriority::new(60).unwrap()),
        );

        for &prio in rekey_steps {
            first
                .set_policy(SchedulePolicy::fifo(RtPriority::new(prio).unwrap()))
                .unwrap();
        }

        assert_eq!(queue.try_recv(), Some(sentinel));
        let (expected_first_id, expected_second_id, winner_sent, loser_sent) =
            if expected_winner == 0 {
                (id0, id1, &first_sent, &second_sent)
            } else {
                (id1, id0, &second_sent, &first_sent)
            };
        wait_until(
            || winner_sent.load(Ordering::Acquire),
            "expected full-queue winner sender did not finish",
        );
        assert!(
            !loser_sent.load(Ordering::Acquire),
            "losing full-queue sender unblocked before second slot was released"
        );
        assert_eq!(queue.try_recv(), Some(expected_first_id));

        wait_until(
            || loser_sent.load(Ordering::Acquire),
            "remaining full-queue sender did not finish",
        );
        assert_eq!(queue.try_recv(), Some(expected_second_id));
        assert_eq!(first.join().unwrap(), 0);
        assert_eq!(second.join().unwrap(), 0);
    }

    owner.set_policy(original_policy).unwrap();
    println!("MESSAGE_QUEUE_ORDER_OK cases=10");
}

fn external_pi_mutex_donation_reorders_queue_waiter() {
    pin_current_to_cpu(0);
    let donor_cpu = u32::from(ax_percpu::cpu_num() > 1);
    for revoke in [false, true] {
        let lock = Arc::new(Mutex::new(()));
        let queue = Arc::new(
            MessageQueue::with_order(NonZeroUsize::new(1).unwrap(), WaitOrder::Priority).unwrap(),
        );
        let spawn_waiter = |holds_mutex: bool, policy| {
            let queue = Arc::clone(&queue);
            let lock = Arc::clone(&lock);
            let received = Arc::new(AtomicUsize::new(0));
            let received_clone = Arc::clone(&received);
            let task = ax_std::os::arceos::thread::builder("mq-pi-waiter".into())
                .affinity(cpu_mask(0))
                .policy(policy)
                .spawn(move || {
                    let _held = holds_mutex.then(|| lock.lock());
                    let msg = queue.recv();
                    received_clone.store(msg, Ordering::Release);
                })
                .unwrap();
            wait_until(
                || task.state() == ThreadState::Blocked,
                "PI queue waiter did not block",
            );
            (task, received)
        };

        let (owner_task, owner_got) = spawn_waiter(true, SchedulePolicy::default());
        let (peer_task, peer_got) =
            spawn_waiter(false, SchedulePolicy::fifo(RtPriority::new(50).unwrap()));

        let cancel = Arc::new(AtomicBool::new(false));
        let interrupted = Arc::clone(&cancel);
        let donor_done = Arc::new(AtomicBool::new(false));
        let donor_done_flag = Arc::clone(&donor_done);
        let donor_lock = Arc::clone(&lock);
        let donor = ax_std::os::arceos::thread::builder("mq-pi-donor".into())
            .affinity(cpu_mask(donor_cpu))
            .policy(SchedulePolicy::fifo(RtPriority::new(80).unwrap()))
            .spawn(move || {
                let result = donor_lock.lock_interruptible(|| interrupted.load(Ordering::Acquire));
                assert_eq!(result.err(), revoke.then_some(PiWaitError::Interrupted));
                donor_done_flag.store(true, Ordering::Release);
            })
            .unwrap();
        wait_until(
            || donor.state() == ThreadState::Blocked,
            "PI donor did not park on external mutex",
        );

        if revoke {
            cancel.store(true, Ordering::Release);
            donor.wake_handle().wake();
            wait_until(
                || donor_done.load(Ordering::Acquire),
                "revoked PI donor did not finish",
            );
            assert_eq!(donor.wait().unwrap(), 0);
        }

        let first_id = 701 + usize::from(revoke) * 10;
        let second_id = first_id + 1;
        assert!(queue.try_send(first_id).is_ok());
        wait_until(
            || owner_got.load(Ordering::Acquire) != 0 || peer_got.load(Ordering::Acquire) != 0,
            "PI-reordered waiter did not receive first item",
        );
        let expected_first = if revoke {
            peer_got.load(Ordering::Acquire)
        } else {
            owner_got.load(Ordering::Acquire)
        };
        assert_eq!(expected_first, first_id);

        assert!(queue.try_send(second_id).is_ok());
        wait_until(
            || owner_got.load(Ordering::Acquire) != 0 && peer_got.load(Ordering::Acquire) != 0,
            "remaining queue waiter did not receive second item",
        );
        let expected_second = if revoke {
            owner_got.load(Ordering::Acquire)
        } else {
            peer_got.load(Ordering::Acquire)
        };
        assert_eq!(expected_second, second_id);

        assert_eq!(owner_task.join().unwrap(), 0);
        assert_eq!(peer_task.join().unwrap(), 0);
        wait_until(
            || donor_done.load(Ordering::Acquire),
            "PI donor did not finish",
        );
        assert_eq!(donor.join().unwrap(), 0);
    }
    println!("MESSAGE_QUEUE_PI_REORDER_OK");
}

fn reserved_permit_cannot_be_stolen(
    owner: &ax_std::os::arceos::task::thread::ThreadHandle,
    original_policy: SchedulePolicy,
) {
    pin_current_to_cpu(0);
    let high = SchedulePolicy::fifo(RtPriority::new(80).unwrap());

    // Direction 1: empty waiter woken by `send` keeps the single item against `try_recv`.
    let queue = Arc::new(MessageQueue::new(NonZeroUsize::new(1).unwrap()).unwrap());
    let ready = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let received = Arc::new(AtomicUsize::new(0));
    let waiter = {
        let queue = Arc::clone(&queue);
        let ready = Arc::clone(&ready);
        let done = Arc::clone(&done);
        let received = Arc::clone(&received);
        ax_std::os::arceos::thread::builder("mq-reserve-recv".into())
            .affinity(cpu_mask(0))
            .policy(SchedulePolicy::default())
            .spawn(move || {
                ready.store(true, Ordering::Release);
                let val = queue.recv();
                received.store(val, Ordering::Release);
                done.store(true, Ordering::Release);
            })
            .unwrap()
    };
    wait_until(|| ready.load(Ordering::Acquire), "recv waiter handshake");
    wait_until(
        || waiter.state() == ThreadState::Blocked,
        "recv waiter must block before reservation check",
    );

    owner.set_policy(high).unwrap();
    queue.send(42);
    assert!(
        !done.load(Ordering::Acquire),
        "granted waiter ran prematurely"
    );
    assert_eq!(
        queue.try_recv(),
        None,
        "try_recv stole a reserved capacity-1 item permit"
    );
    owner.set_policy(original_policy).unwrap();
    wait_until(
        || done.load(Ordering::Acquire),
        "reserved recv did not finish",
    );
    assert_eq!(waiter.join().unwrap(), 0);
    assert_eq!(received.load(Ordering::Acquire), 42);
    assert_eq!(queue.try_recv(), None);

    // Direction 2: full waiter woken by `recv` keeps the single slot against `try_send`.
    queue.try_send(10).unwrap();
    ready.store(false, Ordering::Release);
    done.store(false, Ordering::Release);
    let sender = {
        let queue = Arc::clone(&queue);
        let ready = Arc::clone(&ready);
        let done = Arc::clone(&done);
        ax_std::os::arceos::thread::builder("mq-reserve-send".into())
            .affinity(cpu_mask(0))
            .policy(SchedulePolicy::default())
            .spawn(move || {
                ready.store(true, Ordering::Release);
                queue.send(20);
                done.store(true, Ordering::Release);
            })
            .unwrap()
    };
    wait_until(|| ready.load(Ordering::Acquire), "send waiter handshake");
    wait_until(
        || sender.state() == ThreadState::Blocked,
        "send waiter must block before reservation check",
    );

    owner.set_policy(high).unwrap();
    assert_eq!(queue.recv(), 10);
    assert!(
        !done.load(Ordering::Acquire),
        "granted sender ran prematurely"
    );
    assert_eq!(
        queue.try_send(30),
        Err(30),
        "try_send stole a reserved capacity-1 slot permit"
    );
    owner.set_policy(original_policy).unwrap();
    wait_until(
        || done.load(Ordering::Acquire),
        "reserved send did not finish",
    );
    assert_eq!(sender.join().unwrap(), 0);
    assert_eq!(queue.try_recv(), Some(20));
    assert_eq!(queue.try_recv(), None);
    println!("MESSAGE_QUEUE_RESERVATION_OK");
}

fn transfer_guard_rollback_and_drop_cleanup() {
    let drops = Arc::new(AtomicUsize::new(0));

    // 1. Early return before move in both directions restores source permit and does not touch peer.
    let q1 = MessageQueue::new(NonZeroUsize::new(1).unwrap()).unwrap();
    let returned = q1.fault_try_send_abort_before_move(Message::new(11, &drops));
    assert_eq!(returned.value.get(), 11);
    assert_eq!(drops.load(Ordering::Acquire), 0);
    assert!(q1.try_recv().is_none());
    q1.try_send(returned).unwrap();
    assert_eq!(
        q1.try_send(Message::new(12, &drops))
            .unwrap_err()
            .value
            .get(),
        12
    );

    q1.fault_try_recv_abort_before_move();
    assert_eq!(
        q1.try_send(Message::new(13, &drops))
            .unwrap_err()
            .value
            .get(),
        13
    );
    assert_eq!(q1.try_recv().unwrap().value.get(), 11);
    assert!(q1.try_recv().is_none());

    // 2. Dropping `Transfer` after move (skipping `finish()`) publishes to peer exactly once.
    let q2 = MessageQueue::new(NonZeroUsize::new(2).unwrap()).unwrap();
    q2.fault_try_send_drop_after_move(Message::new(21, &drops))
        .unwrap();
    q2.fault_try_send_drop_after_move(Message::new(22, &drops))
        .unwrap();
    let full = q2.try_send(Message::new(23, &drops)).unwrap_err();
    assert_eq!(full.value.get(), 23);
    drop(full);
    assert_eq!(q2.fault_try_recv_drop_after_move().unwrap().value.get(), 21);
    assert_eq!(q2.try_recv().unwrap().value.get(), 22);
    assert!(q2.try_recv().is_none());

    // 3. Full fill/drain round verifies no leak and no permit count overflow.
    q2.try_send(Message::new(31, &drops)).unwrap();
    q2.try_send(Message::new(32, &drops)).unwrap();
    assert!(q2.try_send(Message::new(33, &drops)).is_err());
    assert_eq!(q2.try_recv().unwrap().value.get(), 31);
    assert_eq!(q2.try_recv().unwrap().value.get(), 32);
    assert!(q2.try_recv().is_none());
    assert_eq!(drops.load(Ordering::Acquire), 9);
    println!("MESSAGE_QUEUE_ROLLBACK_OK");
}

fn multiple_peers_deliver_each_message_once() {
    let cpus = ax_percpu::cpu_num();
    let queue = Arc::new(MessageQueue::new(NonZeroUsize::new(2).unwrap()).unwrap());
    let finished = Arc::new(AtomicUsize::new(0));
    let mut producers = Vec::new();
    let mut consumers = Vec::new();
    for producer in 0..2 {
        let queue = Arc::clone(&queue);
        let finished = Arc::clone(&finished);
        producers.push(thread::spawn(move || {
            for value in 0..MESSAGES {
                queue.send(producer * MESSAGES + value);
            }
            finished.fetch_add(1, Ordering::Release);
        }));
    }
    for _ in 0..2 {
        let queue = Arc::clone(&queue);
        let finished = Arc::clone(&finished);
        consumers.push(thread::spawn(move || {
            let items = (0..MESSAGES).map(|_| queue.recv()).collect::<Vec<_>>();
            finished.fetch_add(1, Ordering::Release);
            items
        }));
    }
    wait_until(
        || finished.load(Ordering::Acquire) == 4,
        "MPMC workers did not finish",
    );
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
    queue.try_send(9001).unwrap();
    queue.try_send(9002).unwrap();
    assert_eq!(queue.try_send(9003), Err(9003));
    assert_eq!(queue.try_recv(), Some(9001));
    assert_eq!(queue.try_recv(), Some(9002));
    assert!(queue.try_recv().is_none());
    println!(
        "MESSAGE_QUEUE_MPMC_OK producers=2 consumers=2 messages={} cpus={cpus}",
        2 * MESSAGES
    );
}
