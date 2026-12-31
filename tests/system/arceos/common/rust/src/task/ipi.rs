use core::{
    cmp::min,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use std::{boxed::Box, println, sync::Arc, thread, time::Duration, vec::Vec};

use ax_irq as irq;
use ax_irq::{CpuId, IpiTarget, ipi::IpiNotification};
use ax_percpu as percpu;
use ax_percpu::this_cpu_id;
use ax_std::os::arceos::{
    api::{
        task::{AxCpuMask, ax_set_current_affinity},
        time::ax_monotonic_time,
    },
    task::{
        sync::WaitQueue,
        time::{MonotonicDeadline, timer::register_kernel_timer},
    },
};

const MAX_SENDER_CPUS: usize = 3;
const LOCAL_TIMER_DELAY: Duration = Duration::from_millis(20);
const POST_IPI_WAITER_COUNT: usize = 16;
const POST_IPI_SHARED_DEADLINE: Duration = Duration::from_millis(500);
const POST_IPI_PROGRESS_TIMEOUT: Duration = Duration::from_secs(3);
const STALL_POLLS: usize = 200;
const POLL_INTERVAL_MS: u64 = 1;

static TARGET_CPU: AtomicUsize = AtomicUsize::new(0);
static EXECUTED_HARD_CALLS: AtomicUsize = AtomicUsize::new(0);
static IDLE_TARGET_MASKED: AtomicBool = AtomicBool::new(false);
static IDLE_IPI_ARMED: AtomicBool = AtomicBool::new(false);
static IDLE_IPI_ACKNOWLEDGED: AtomicBool = AtomicBool::new(false);
static POST_IPI_WAITERS: WaitQueue = WaitQueue::new();
static POST_IPI_PROGRESS: WaitQueue = WaitQueue::new();
static POST_IPI_READY_COUNT: AtomicUsize = AtomicUsize::new(0);
static POST_IPI_STARTED_COUNT: AtomicUsize = AtomicUsize::new(0);
static POST_IPI_COMPLETED_COUNT: AtomicUsize = AtomicUsize::new(0);
static POST_IPI_START: AtomicBool = AtomicBool::new(false);

fn pin_current_to_cpu(cpu_id: usize) {
    assert!(
        ax_set_current_affinity(AxCpuMask::one_shot(cpu_id)).is_ok(),
        "failed to pin current task to CPU {cpu_id}"
    );
    for _ in 0..256 {
        if this_cpu_id() == cpu_id {
            return;
        }
        thread::yield_now();
    }
    assert_eq!(
        this_cpu_id(),
        cpu_id,
        "task did not migrate to CPU {cpu_id}"
    );
}

fn verify_local_timer(cpu_id: usize) {
    pin_current_to_cpu(cpu_id);
    let callbacks = Arc::new(AtomicUsize::new(0));
    let completed = Arc::clone(&callbacks);
    let deadline = MonotonicDeadline::from_duration(ax_monotonic_time() + LOCAL_TIMER_DELAY);
    register_kernel_timer(
        deadline,
        Box::new(move |_| {
            assert_eq!(this_cpu_id(), cpu_id, "timer ran on the wrong CPU");
            completed.store(1, Ordering::Release);
        }),
    )
    .expect("failed to register local timer");
    assert!(
        wait_for_counter_or_stall(&callbacks, 1),
        "local timer callback did not run on CPU {cpu_id}"
    );
}

struct HardCallReceipt {
    target: usize,
    calls: AtomicUsize,
}

fn send_hard_call(target: usize) -> usize {
    let receipt = HardCallReceipt {
        target,
        calls: AtomicUsize::new(0),
    };
    // SAFETY: each synchronous sender keeps its own receipt alive until
    // the bounded hard-IRQ callback returns. Only the counter is mutated.
    unsafe {
        irq::ipi::call_on_cpu(
            CpuId(target),
            counting_hard_call,
            core::ptr::from_ref(&receipt).cast_mut().cast(),
        )
    }
    .expect("IPI hard call failed");
    receipt.calls.load(Ordering::Acquire)
}

unsafe fn counting_hard_call(argument: *mut ()) {
    // SAFETY: send_hard_call lends one initialized receipt for this call.
    let receipt = unsafe { &*argument.cast::<HardCallReceipt>() };
    assert!(!ax_cpu::interrupt::irqs_enabled());
    // SAFETY: this remote hard call is executing on the IRQ stack with
    // migration excluded for the entire CPU and context observation.
    let (cpu, active) = unsafe {
        percpu::with_cpu_pin(|pin| {
            (
                percpu::this_cpu_id_pinned(pin),
                irq::in_irq_context_pinned(pin),
            )
        })
    }
    .unwrap();
    assert_eq!(cpu, receipt.target, "IPI hard call ran on the wrong CPU");
    assert!(active && irq::in_irq_context());
    assert!(!ax_cpu::interrupt::irqs_enabled());
    receipt.calls.fetch_add(1, Ordering::Release);
    EXECUTED_HARD_CALLS.fetch_add(1, Ordering::Release);
}

unsafe fn idle_wake_callback(_argument: *mut ()) {
    let target_cpu = TARGET_CPU.load(Ordering::Relaxed);
    assert_eq!(
        this_cpu_id(),
        target_cpu,
        "idle-wake IPI callback ran on the wrong CPU"
    );
    assert!(
        IDLE_IPI_ARMED.load(Ordering::Acquire),
        "idle-wake callback must observe the published handshake"
    );
    IDLE_IPI_ACKNOWLEDGED.store(true, Ordering::Release);
}

#[cfg(target_arch = "loongarch64")]
fn set_idle_test_timer_irq_enabled(enabled: bool) {
    ax_cpu::interrupt::set_timer_irq_enabled(enabled);
}

#[cfg(not(target_arch = "loongarch64"))]
fn set_idle_test_timer_irq_enabled(_enabled: bool) {}

fn exercise_irq_masked_idle_wake(target_cpu: usize, sender_cpu: usize) {
    IDLE_TARGET_MASKED.store(false, Ordering::Release);
    IDLE_IPI_ARMED.store(false, Ordering::Release);
    IDLE_IPI_ACKNOWLEDGED.store(false, Ordering::Release);

    let target = thread::spawn(move || {
        pin_current_to_cpu(target_cpu);
        ax_cpu::interrupt::disable_irqs();
        // LoongArch has a separate local timer line. Mask it for this narrow
        // window so a later scheduler tick cannot hide a bad return into IDLE
        // after the already-consumed IPI.
        set_idle_test_timer_irq_enabled(false);
        assert!(
            !ax_cpu::interrupt::irqs_enabled(),
            "idle-wake target must publish readiness with IRQs masked"
        );
        IDLE_TARGET_MASKED.store(true, Ordering::Release);

        loop {
            // Only the target CPU's IPI callback sets the acknowledgement.
            // Keep IRQs masked between checking it and entering the wait.
            if IDLE_IPI_ACKNOWLEDGED.load(Ordering::Acquire) {
                break;
            }
            ax_cpu::interrupt::wait_for_irqs_disabled();
            // Contract under test: the masked wait returns with IRQs enabled.
            assert!(
                ax_cpu::interrupt::irqs_enabled(),
                "IRQ-masked idle wait must return with IRQ delivery enabled"
            );
            ax_cpu::interrupt::disable_irqs();
        }

        // Restore the timer line before unmasking local IRQ delivery.
        set_idle_test_timer_irq_enabled(true);
        ax_cpu::interrupt::enable_irqs();
    });

    let sender = thread::spawn(move || {
        pin_current_to_cpu(sender_cpu);
        while !IDLE_TARGET_MASKED.load(Ordering::Acquire) {
            thread::yield_now();
        }
        IDLE_IPI_ARMED.store(true, Ordering::Release);
        // Publish one logical wake. A second notification could coalesce
        // and would leave the source of the acknowledgement ambiguous.
        // SAFETY: the bounded callback only accesses static atomics.
        unsafe {
            ax_irq::ipi::call_on_cpu(CpuId(target_cpu), idle_wake_callback, core::ptr::null_mut())
        }
        .expect("idle-wake hard call failed");
        assert!(
            IDLE_IPI_ACKNOWLEDGED.load(Ordering::Acquire),
            "idle-wake hard call must complete before the sender returns"
        );
    });

    sender.join().expect("idle-wake sender must exit");
    target.join().expect("idle-wake target must exit");
}

fn verify_wait_queue_deadlines_during_ipi(target_cpu: usize) {
    POST_IPI_READY_COUNT.store(0, Ordering::Release);
    POST_IPI_STARTED_COUNT.store(0, Ordering::Release);
    POST_IPI_COMPLETED_COUNT.store(0, Ordering::Release);
    POST_IPI_START.store(false, Ordering::Release);

    let shared_deadline_ns = Arc::new(AtomicU64::new(0));
    let mut waiters = Vec::with_capacity(POST_IPI_WAITER_COUNT);
    for _ in 0..POST_IPI_WAITER_COUNT {
        let shared_deadline_ns = Arc::clone(&shared_deadline_ns);
        waiters.push(thread::spawn(move || {
            pin_current_to_cpu(target_cpu);
            POST_IPI_READY_COUNT.fetch_add(1, Ordering::Release);
            POST_IPI_PROGRESS.notify_one();
            POST_IPI_WAITERS.wait_until(|| POST_IPI_START.load(Ordering::Acquire));

            POST_IPI_STARTED_COUNT.fetch_add(1, Ordering::Release);
            POST_IPI_PROGRESS.notify_one();
            let deadline =
                MonotonicDeadline::from_nanos(shared_deadline_ns.load(Ordering::Acquire))
                    .expect("shared deadline must fit the monotonic clock domain");
            assert!(
                POST_IPI_WAITERS.wait_until_deadline(deadline, || false),
                "post-IPI waiter must complete through its deadline"
            );
            POST_IPI_COMPLETED_COUNT.fetch_add(1, Ordering::Release);
            POST_IPI_PROGRESS.notify_one();
        }));
    }

    assert!(
        !POST_IPI_PROGRESS.wait_timeout_until(POST_IPI_PROGRESS_TIMEOUT, || {
            POST_IPI_READY_COUNT.load(Ordering::Acquire) == POST_IPI_WAITER_COUNT
        }),
        "deadline waiters did not become ready"
    );
    let deadline = MonotonicDeadline::from_duration(
        ax_monotonic_time()
            .checked_add(POST_IPI_SHARED_DEADLINE)
            .expect("shared deadline must not overflow"),
    );
    shared_deadline_ns.store(deadline.as_nanos(), Ordering::Release);
    POST_IPI_START.store(true, Ordering::Release);
    POST_IPI_WAITERS.notify_all();

    assert!(
        !POST_IPI_PROGRESS.wait_timeout_until(POST_IPI_PROGRESS_TIMEOUT, || {
            POST_IPI_STARTED_COUNT.load(Ordering::Acquire) == POST_IPI_WAITER_COUNT
        }),
        "deadline waiters did not enter their timed waits"
    );

    assert_eq!(
        send_hard_call(target_cpu),
        1,
        "hard call must complete while deadline waiters are active"
    );

    assert!(
        !POST_IPI_PROGRESS.wait_timeout_until(POST_IPI_PROGRESS_TIMEOUT, || {
            POST_IPI_COMPLETED_COUNT.load(Ordering::Acquire) == POST_IPI_WAITER_COUNT
        }),
        "co-due deadline waiters did not make bounded progress"
    );
    for waiter in waiters {
        waiter.join().expect("deadline waiter must exit cleanly");
    }
}

fn wait_for_counter_or_stall(counter: &AtomicUsize, expected: usize) -> bool {
    let mut last_executed = counter.load(Ordering::Acquire);
    let mut stalled_polls = 0;

    loop {
        let executed = counter.load(Ordering::Acquire);
        if executed == expected {
            return true;
        }

        if executed == last_executed {
            stalled_polls += 1;
            if stalled_polls >= STALL_POLLS {
                return false;
            }
        } else {
            last_executed = executed;
            stalled_polls = 0;
        }

        thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
    }
}

fn wait_for_fresh_self_ipi(cpu_id: usize) -> bool {
    for _ in 0..STALL_POLLS {
        match ax_irq::ipi::notify_cpu(CpuId(cpu_id)).expect("failed to send self IPI") {
            IpiNotification::Sent => return true,
            IpiNotification::Coalesced => {
                thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
            }
        }
    }
    false
}

fn verify_self_ipi_delivery(cpu_id: usize) {
    pin_current_to_cpu(cpu_id);
    assert!(
        wait_for_fresh_self_ipi(cpu_id),
        "could not send a fresh self IPI to CPU {cpu_id}"
    );
    assert!(
        wait_for_fresh_self_ipi(cpu_id),
        "self IPI was not claimed on CPU {cpu_id}"
    );
}

fn run_concurrent_hard_calls(target_cpu: usize, sender_cpus: &[usize]) {
    EXECUTED_HARD_CALLS.store(0, Ordering::Relaxed);

    let ready = Arc::new(AtomicUsize::new(0));
    let start = Arc::new(AtomicBool::new(false));
    let mut senders = Vec::with_capacity(sender_cpus.len());

    for &sender_cpu in sender_cpus {
        let ready = Arc::clone(&ready);
        let start = Arc::clone(&start);
        senders.push(thread::spawn(move || {
            pin_current_to_cpu(sender_cpu);
            ready.fetch_add(1, Ordering::Release);

            while !start.load(Ordering::Acquire) {
                thread::yield_now();
            }

            (sender_cpu, send_hard_call(target_cpu))
        }));
    }

    while ready.load(Ordering::Acquire) != sender_cpus.len() {
        thread::yield_now();
    }
    start.store(true, Ordering::Release);

    assert!(
        wait_for_counter_or_stall(&EXECUTED_HARD_CALLS, sender_cpus.len()),
        "IPI hard calls stalled at {}/{}",
        EXECUTED_HARD_CALLS.load(Ordering::Acquire),
        sender_cpus.len()
    );

    let receipts = senders
        .into_iter()
        .map(|sender| sender.join().expect("hard-call sender must exit cleanly"))
        .collect::<Vec<_>>();
    for (sender, calls) in receipts {
        assert_eq!(
            calls, 1,
            "wrong acknowledgement count for sender CPU {sender}"
        );
    }
    assert_eq!(
        EXECUTED_HARD_CALLS.load(Ordering::Acquire),
        sender_cpus.len()
    );
}

fn local_preemption_depth() -> u32 {
    let _irq = ax_std::os::arceos::guard::IrqSaveGuard::new();
    // SAFETY: the local IRQ guard pins this CPU during the snapshot.
    unsafe { percpu::with_cpu_pin(|pin| percpu::preemption_snapshot(pin).unwrap().depth()) }
        .unwrap()
}

fn verify_fixed_ipi_preserves_local_irq_state(sender_cpu: usize, target_cpu: usize) {
    pin_current_to_cpu(target_cpu);
    let mut selected_target = None;
    ax_irq::ipi::send_ipi_with_before_send_for_test(CpuId(target_cpu), |target| {
        let before_cpu = this_cpu_id();
        // Keep the real controller send after migration: a fixed logical CPU
        // must not become relative to the sender's new execution context.
        pin_current_to_cpu(sender_cpu);
        let claims = irq::ipi::delivery_count_for_test(CpuId(target_cpu)).unwrap();
        selected_target = Some((target, before_cpu, claims));
    })
    .expect("migration-overlap physical IPI send failed");
    let (selected_target, before_cpu, claims) =
        selected_target.expect("migration-overlap probe did not execute");
    let after_cpu = this_cpu_id();
    assert_eq!(before_cpu, target_cpu);
    assert_eq!(after_cpu, sender_cpu);
    assert_ne!(before_cpu, after_cpu);
    assert_eq!(selected_target, IpiTarget::Cpu(CpuId(target_cpu)));
    // Sample a new physical claim before any follow-up hard call can wake
    // the target. A claim identifies the receiver, not a unique IPI payload.
    let deadline = ax_monotonic_time() + POST_IPI_PROGRESS_TIMEOUT;
    while irq::ipi::delivery_count_for_test(CpuId(target_cpu)).unwrap() == claims {
        assert!(
            ax_monotonic_time() < deadline,
            "no physical IPI claim on CPU {target_cpu}"
        );
        core::hint::spin_loop();
    }
    println!(
        "task_ipi: selected={selected_target:?} before_cpu={before_cpu} after_cpu={after_cpu} new \
         claim on CPU {target_cpu}"
    );
    assert!(!irq::in_irq_context());
    assert!(ax_cpu::interrupt::irqs_enabled());
    unsafe fn sample_local_depth(arg: *mut ()) {
        // SAFETY: the synchronous caller lends this stack slot exclusively.
        unsafe { *arg.cast::<u32>() = local_preemption_depth() };
    }
    let before = local_preemption_depth();
    let mut during = 0u32;
    // SAFETY: the callback only samples CPU-local state and writes the
    // borrowed result before returning to this task on the sender CPU.
    unsafe {
        irq::run_on_cpu_sync(
            CpuId(sender_cpu),
            sample_local_depth,
            core::ptr::from_mut(&mut during).cast(),
        )
    }
    .unwrap();
    println!("task_ipi: local preemption depth before={before}, during={during}");
    assert!(during > before, "local IRQ operation was not pinned");
    assert_eq!(local_preemption_depth(), before);

    assert_eq!(send_hard_call(target_cpu), 1);
    assert!(ax_cpu::interrupt::irqs_enabled());

    ax_cpu::interrupt::disable_irqs();
    assert!(!ax_cpu::interrupt::irqs_enabled());
    let received = send_hard_call(target_cpu);
    assert!(!irq::in_irq_context());
    assert!(!ax_cpu::interrupt::irqs_enabled());
    ax_cpu::interrupt::enable_irqs();
    assert_eq!(received, 1);
}

pub fn run() -> crate::TestResult {
    let cpu_num = ax_std::os::arceos::task::sched::cpu_topology_len().unwrap();
    assert!(cpu_num >= 2, "IPI contract requires SMP >= 2");

    // The pinned workers exercise each CPU's clockevent and timer service
    // before testing remote hard-IRQ callbacks independently.
    let workers = (0..cpu_num)
        .map(|cpu| thread::spawn(move || verify_local_timer(cpu)))
        .collect::<Vec<_>>();
    for worker in workers {
        worker
            .join()
            .expect("every online CPU must service a local timer");
    }
    pin_current_to_cpu(0);
    for destination in 1..cpu_num {
        assert_eq!(
            send_hard_call(destination),
            1,
            "missing call on CPU {destination}"
        );
    }
    println!(
        "task_ipi: verified local timer callbacks and hard calls across {cpu_num} online CPUs"
    );
    let target_cpu = cpu_num - 1;
    let sender_cpus = (0..target_cpu)
        .take(min(MAX_SENDER_CPUS, cpu_num - 1))
        .collect::<Vec<_>>();
    assert!(!sender_cpus.is_empty(), "need at least one sender CPU");

    TARGET_CPU.store(target_cpu, Ordering::Relaxed);
    pin_current_to_cpu(sender_cpus[0]);
    exercise_irq_masked_idle_wake(target_cpu, sender_cpus[0]);
    verify_fixed_ipi_preserves_local_irq_state(sender_cpus[0], target_cpu);
    verify_self_ipi_delivery(sender_cpus[0]);
    run_concurrent_hard_calls(target_cpu, &sender_cpus);

    pin_current_to_cpu(sender_cpus[0]);
    assert_eq!(send_hard_call(target_cpu), 1);
    verify_wait_queue_deadlines_during_ipi(target_cpu);

    println!(
        "task_ipi: passed self-claim on CPU {} and {} concurrent hard calls on CPU {target_cpu}",
        sender_cpus[0],
        sender_cpus.len()
    );

    Ok(())
}
