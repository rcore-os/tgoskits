//! Ordering of priority changes on a shared, pinned RT runqueue.

use std::sync::{
    Arc, Barrier,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use ax_std::os::arceos::{guard::PreemptGuard, task::thread::ThreadState, thread::builder};

use super::{RtPriority, SchedulePolicy, current_thread_handle, single_cpu};

fn policy(rr: bool, priority: u8) -> SchedulePolicy {
    let priority = RtPriority::new(priority).unwrap();
    if rr {
        SchedulePolicy::round_robin_with_quantum(priority, 500_000_000).unwrap()
    } else {
        SchedulePolicy::fifo(priority)
    }
}

pub(super) fn run(cpu_count: usize) {
    let controller = current_thread_handle().unwrap();
    super::set_current_thread_affinity(single_cpu(cpu_count, 0)).unwrap();
    let saved = controller.base_policy();
    // Queue FIFO 80 on this CPU before lowering FIFO 90. No wake or yield
    // after the change may mask a missing reschedule at the first safe point.
    controller.set_policy(policy(false, 90)).unwrap();
    let ran = Arc::new(AtomicBool::new(false));
    let peer_ran = Arc::clone(&ran);
    let ready = builder("rt-ready".into())
        .policy(policy(false, 80))
        .affinity(single_cpu(cpu_count, 0))
        .spawn(move || peer_ran.store(true, Ordering::Release))
        .unwrap();
    assert_eq!(ready.state(), ThreadState::Running);
    let guard = PreemptGuard::new();
    ax_std::thread::set_current_priority(10).unwrap();
    assert!(!ran.load(Ordering::Acquire));
    drop(guard);
    assert!(
        ran.load(Ordering::Acquire),
        "ready FIFO 80 missed the first safe point"
    );
    ready.join().unwrap();

    for rr in [false, true] {
        for (old, expected) in [(80, [1, 0, 2]), (20, [0, 2, 1]), (50, [0, 1, 2])] {
            controller.set_policy(policy(rr, 90)).unwrap();
            let order = Arc::new(AtomicUsize::new(0));
            let workers = [50, old, 50].map(|priority| {
                let order = Arc::clone(&order);
                let slot = Arc::new(AtomicUsize::new(usize::MAX));
                let result = Arc::clone(&slot);
                let worker = builder("rt-order".into())
                    .policy(policy(rr, priority))
                    .affinity(single_cpu(cpu_count, 0))
                    .spawn(move || {
                        result.store(order.fetch_add(1, Ordering::Relaxed), Ordering::Release);
                    })
                    .unwrap();
                (worker, slot)
            });
            workers[1].0.set_priority(50).unwrap();
            if old == 50 {
                // A real parameter change at the same RT level must also
                // preserve the middle link, not insert at either end.
                workers[1].0.set_policy(policy(!rr, 50)).unwrap();
            }
            controller.set_priority(10).unwrap();
            let actual = workers.map(|(worker, slot)| {
                worker.join().unwrap();
                slot.load(Ordering::Acquire)
            });
            assert_eq!(actual, expected, "queued rr={rr} old={old}");
        }

        // A running demotion retains the head. Defer the next selection
        // across a drop and raise to exercise insertion behind a ready peer.
        controller.set_policy(policy(rr, 90)).unwrap();
        let ran = Arc::new(AtomicBool::new(false));
        let peer_ran = Arc::clone(&ran);
        let peer = builder("rt-running-peer".into())
            .policy(policy(rr, 50))
            .affinity(single_cpu(cpu_count, 0))
            .spawn(move || {
                peer_ran.store(true, Ordering::Release);
            })
            .unwrap();
        controller.set_priority(50).unwrap();
        controller.set_priority(50).unwrap();
        assert!(!ran.load(Ordering::Acquire));
        let guard = PreemptGuard::new();
        controller.set_priority(40).unwrap();
        controller.set_priority(50).unwrap();
        drop(guard);
        assert!(ran.load(Ordering::Acquire));
        peer.join().unwrap();
    }
    controller.set_policy(saved).unwrap();
    concurrent_replacement(cpu_count);
}

fn concurrent_replacement(cpu_count: usize) {
    let current = current_thread_handle().unwrap();
    let saved = current.base_policy();
    current.set_policy(policy(true, 40)).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let other = Arc::clone(&barrier);
    let target = current_thread_handle().unwrap();
    let writer = builder("rt-policy-writer".into())
        .affinity(single_cpu(cpu_count, 1))
        .spawn(move || {
            other.wait();
            target
                .set_policy(
                    SchedulePolicy::round_robin_with_quantum(
                        RtPriority::new(60).unwrap(),
                        13_000_000,
                    )
                    .unwrap(),
                )
                .unwrap();
        })
        .unwrap();
    barrier.wait();
    ax_std::thread::set_current_priority(70).unwrap();
    writer.join().unwrap();
    // Both serialization orders must retain the other writer's quantum.
    assert!(matches!(current.base_policy(), SchedulePolicy::RoundRobin {
        priority, quantum_ns: 13_000_000
    } if matches!(priority.get(), 60 | 70)));
    assert_eq!(current.affinity().unwrap(), single_cpu(cpu_count, 0));
    current.set_policy(saved).unwrap();
}
