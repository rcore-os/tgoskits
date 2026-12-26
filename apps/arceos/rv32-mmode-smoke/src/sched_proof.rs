//! QEMU RV32 scheduler proof for the P4 bring-up sequence.

#[cfg(not(target_arch = "riscv32"))]
use core::sync::atomic::AtomicU64;
use core::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};

use ax_std::{
    os::arceos::{
        api::task::{AxWaitQueueHandle, ax_wait_queue_wait_until, ax_wait_queue_wake},
        task::{
            sched::{FairMode, Nice, RtPriority, SchedulePolicy},
            thread::{ThreadHandle, current::current_thread_id},
        },
    },
    thread,
    time::Instant,
};
#[cfg(target_arch = "riscv32")]
use ax_sync::atomic::AtomicU64;

static TASK_A: AtomicUsize = AtomicUsize::new(0);
static TASK_B: AtomicUsize = AtomicUsize::new(0);

static FIFO_WAIT: AxWaitQueueHandle = AxWaitQueueHandle::new();
static FIFO_READY: AtomicBool = AtomicBool::new(false);
static FIFO_GO: AtomicBool = AtomicBool::new(false);
static FIFO_RAN: AtomicBool = AtomicBool::new(false);

static RR_WAIT: AxWaitQueueHandle = AxWaitQueueHandle::new();
static RR_READY: AtomicUsize = AtomicUsize::new(0);
static RR_GO: AtomicBool = AtomicBool::new(false);
static RR_START_NS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static RR_END_NS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static RR_COUNT: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];

fn monotonic_ns() -> u64 {
    ax_std::os::arceos::api::time::ax_monotonic_time().as_nanos() as u64
}

fn two_tasks() {
    let a = thread::Builder::new()
        .name(alloc::string::String::from("task-a"))
        .policy(SchedulePolicy::fifo(RtPriority::new(60).unwrap()))
        .spawn(|| {
            for _ in 0..2_000_000 {
                TASK_A.fetch_add(1, Ordering::Relaxed);
            }
            ax_std::println!(
                "ARCEOS_RV32_SCHED_TASK_RAN task=a count={}",
                TASK_A.load(Ordering::Relaxed)
            );
        })
        .expect("spawn task a");
    let b = thread::Builder::new()
        .name(alloc::string::String::from("task-b"))
        .policy(SchedulePolicy::fifo(RtPriority::new(60).unwrap()))
        .spawn(|| {
            for _ in 0..2_000_000 {
                TASK_B.fetch_add(1, Ordering::Relaxed);
            }
            ax_std::println!(
                "ARCEOS_RV32_SCHED_TASK_RAN task=b count={}",
                TASK_B.load(Ordering::Relaxed)
            );
        })
        .expect("spawn task b");
    a.join().expect("join task a");
    b.join().expect("join task b");
    assert_eq!(TASK_A.load(Ordering::Relaxed), 2_000_000);
    assert_eq!(TASK_B.load(Ordering::Relaxed), 2_000_000);
    ax_std::println!("ARCEOS_RV32_SCHED_TWO_TASKS_OK");
}

fn fifo_wake_preemption() {
    let worker = thread::Builder::new()
        .name(alloc::string::String::from("fifo-wakee"))
        .policy(SchedulePolicy::fifo(RtPriority::new(80).unwrap()))
        .spawn(|| {
            FIFO_READY.store(true, Ordering::Release);
            ax_wait_queue_wait_until(&FIFO_WAIT, || FIFO_GO.load(Ordering::Acquire), None);
            FIFO_RAN.store(true, Ordering::Release);
            ax_std::println!("ARCEOS_RV32_SCHED_FIFO_WAKE_RAN");
        })
        .expect("spawn FIFO wakee");

    while !FIFO_READY.load(Ordering::Acquire) {
        thread::yield_now();
    }
    // Make the waiter park once with its predicate false so the later wake
    // cannot be mistaken for a wake that raced ahead of the park.
    while ax_wait_queue_wake(&FIFO_WAIT, 1) == 0 {
        thread::yield_now();
    }
    while ax_wait_queue_wake(&FIFO_WAIT, 1) == 0 {
        thread::yield_now();
    }

    let current = current_thread_id().expect("current thread id");
    ThreadHandle::lookup(current)
        .expect("current handle")
        .set_policy(SchedulePolicy::fifo(RtPriority::new(10).unwrap()))
        .expect("set controller FIFO priority");

    FIFO_GO.store(true, Ordering::Release);
    assert_eq!(ax_wait_queue_wake(&FIFO_WAIT, 1), 1);
    let started = Instant::now();
    while !FIFO_RAN.load(Ordering::Acquire) && started.elapsed() < Duration::from_millis(200) {
        core::hint::spin_loop();
    }
    let preempted = FIFO_RAN.load(Ordering::Acquire);
    ThreadHandle::lookup(current)
        .expect("current handle")
        .set_policy(SchedulePolicy::fair(Nice::ZERO, FairMode::Normal))
        .expect("restore Fair policy");
    worker.join().expect("join FIFO wakee");
    assert!(
        preempted,
        "a woken FIFO(80) task did not preempt a running FIFO(10) task"
    );
    ax_std::println!("ARCEOS_RV32_SCHED_FIFO_PREEMPT_OK");
}

fn rr_timeslice() {
    let spawn_rr = |index: usize| {
        thread::Builder::new()
            .name(alloc::string::String::from(if index == 0 {
                "rr-a"
            } else {
                "rr-b"
            }))
            .policy(
                SchedulePolicy::round_robin_with_quantum(RtPriority::new(50).unwrap(), 10_000_000)
                    .expect("valid RR quantum"),
            )
            .spawn(move || {
                RR_READY.fetch_add(1, Ordering::Release);
                ax_wait_queue_wait_until(&RR_WAIT, || RR_GO.load(Ordering::Acquire), None);
                let start = Instant::now();
                let start_ns = monotonic_ns();
                while start.elapsed() < Duration::from_millis(100) {
                    RR_COUNT[index].fetch_add(1, Ordering::Relaxed);
                }
                let end_ns = monotonic_ns();
                RR_START_NS[index].store(start_ns, Ordering::Release);
                RR_END_NS[index].store(end_ns, Ordering::Release);
                ax_std::println!(
                    "ARCEOS_RV32_SCHED_RR_SLICE task={} count={}",
                    index,
                    RR_COUNT[index].load(Ordering::Relaxed)
                );
            })
            .expect("spawn RR task")
    };
    let a = spawn_rr(0);
    let b = spawn_rr(1);
    while RR_READY.load(Ordering::Acquire) != 2 {
        thread::yield_now();
    }
    // Keep the controller above both RR tasks while publishing the start so
    // both are runnable before either can consume the first time slice.
    let current = current_thread_id().expect("current thread id");
    ThreadHandle::lookup(current)
        .expect("current handle")
        .set_policy(SchedulePolicy::fifo(RtPriority::new(60).unwrap()))
        .expect("set RR controller FIFO priority");
    RR_GO.store(true, Ordering::Release);
    assert_eq!(ax_wait_queue_wake(&RR_WAIT, u32::MAX), 2);
    a.join().expect("join RR a");
    b.join().expect("join RR b");
    ThreadHandle::lookup(current)
        .expect("current handle")
        .set_policy(SchedulePolicy::fair(Nice::ZERO, FairMode::Normal))
        .expect("restore Fair policy");
    let start_a = RR_START_NS[0].load(Ordering::Acquire);
    let end_a = RR_END_NS[0].load(Ordering::Acquire);
    let start_b = RR_START_NS[1].load(Ordering::Acquire);
    let end_b = RR_END_NS[1].load(Ordering::Acquire);
    let overlap = start_a.max(start_b) < end_a.min(end_b);
    ax_std::println!(
        "ARCEOS_RV32_SCHED_RR_WINDOW a={}..{} b={}..{} overlap={}",
        start_a,
        end_a,
        start_b,
        end_b,
        overlap
    );
    assert!(overlap, "RR tasks did not overrun each other's time slices");
    ax_std::println!("ARCEOS_RV32_SCHED_RR_OK");
}

pub fn run() {
    two_tasks();
    fifo_wake_preemption();
    rr_timeslice();
}
