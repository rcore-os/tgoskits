//! Bare-metal RISC-V 32-bit M-mode no-MMU RTOS test & `mcycle` latency benchmark.

#![no_std]
#![no_main]

mod arch;
mod platform;
mod sched;

use core::{
    panic::PanicInfo,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};

use sched::{EventGroup, PiMutex, RtQueue};

static PI_MUTEX: PiMutex = PiMutex::new();
static PI_LOW_HELD: AtomicBool = AtomicBool::new(false);
static PI_RELEASE_LOW: AtomicBool = AtomicBool::new(false);
static PI_BOOST_OBSERVED: AtomicBool = AtomicBool::new(false);
static PI_SEQ_IDX: AtomicU32 = AtomicU32::new(0);
static PI_SEQ: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];

static ISR_QUEUE: RtQueue<8> = RtQueue::new();
static ISR_SAMPLES_SENT: AtomicU32 = AtomicU32::new(0);
static ISR_LATENCY_MIN: AtomicU32 = AtomicU32::new(u32::MAX);
static ISR_LATENCY_MAX: AtomicU32 = AtomicU32::new(0);
static ISR_LATENCY_SUM: AtomicU32 = AtomicU32::new(0);
static ISR_SAMPLES_DONE: AtomicU32 = AtomicU32::new(0);

static EVENT_GROUP: EventGroup = EventGroup::new();
static EG_HIGH_OBS: AtomicU32 = AtomicU32::new(0);

static YIELD_DONE: AtomicBool = AtomicBool::new(false);
static YIELD_CYCLES_TOTAL: AtomicU32 = AtomicU32::new(0);

fn record_pi_step(code: u32) {
    let idx = PI_SEQ_IDX.fetch_add(1, Ordering::AcqRel) as usize;
    if idx < PI_SEQ.len() {
        PI_SEQ[idx].store(code, Ordering::Release);
    }
}

fn pi_low_task(_arg: usize) {
    PI_MUTEX.lock();
    PI_LOW_HELD.store(true, Ordering::Release);
    while !PI_RELEASE_LOW.load(Ordering::Acquire) {
        sched::sleep_ticks(1);
    }
    if sched::current_effective_priority() == 25 {
        PI_BOOST_OBSERVED.store(true, Ordering::Release);
    }
    record_pi_step(1); // L-release
    PI_MUTEX.unlock();
}

fn pi_high_task(_arg: usize) {
    PI_MUTEX.lock();
    record_pi_step(2); // H-done
    PI_MUTEX.unlock();
}

fn pi_med_task(_arg: usize) {
    // Busy spin across multiple ticks so boosted L (prio 25) is guaranteed to
    // wake, preempt M (prio 15), and hand the mutex to H (prio 25) before M ends.
    let start = sched::ticks();
    while sched::ticks().wrapping_sub(start) < 4 {
        core::hint::spin_loop();
    }
    record_pi_step(3); // M-done
}

fn timer_isr_producer(tick: u32) {
    let sent = ISR_SAMPLES_SENT.load(Ordering::Relaxed);
    if sent < 16 && tick.is_multiple_of(2) && ISR_QUEUE.try_send_from_isr(sent + 1).is_ok() {
        ISR_SAMPLES_SENT.store(sent + 1, Ordering::Release);
    }
}

fn isr_consumer_task(_arg: usize) {
    for expected in 1u32..=16 {
        let val = ISR_QUEUE.recv();
        let wake_cycle = arch::read_mcycle();
        let irq_cycle = sched::last_irq_mcycle();
        let lat = wake_cycle.saturating_sub(irq_cycle) as u32;
        assert_eq!(val, expected);
        ISR_LATENCY_MIN.fetch_min(lat, Ordering::Relaxed);
        ISR_LATENCY_MAX.fetch_max(lat, Ordering::Relaxed);
        ISR_LATENCY_SUM.fetch_add(lat, Ordering::Relaxed);
        ISR_SAMPLES_DONE.fetch_add(1, Ordering::Release);
    }
}

fn eg_high_task(_arg: usize) {
    let bits = EVENT_GROUP.wait_bits(0b11, true, true);
    EG_HIGH_OBS.store(bits, Ordering::Release);
}

fn yield_peer_task(iters: usize) {
    for _ in 0..iters {
        sched::yield_now();
    }
    YIELD_DONE.store(true, Ordering::Release);
}

fn yield_driver_task(iters: usize) {
    let t0 = arch::read_mcycle();
    for _ in 0..iters {
        sched::yield_now();
    }
    let dt = arch::read_mcycle().saturating_sub(t0) as u32;
    YIELD_CYCLES_TOTAL.store(dt, Ordering::Release);
}

#[unsafe(no_mangle)]
pub extern "C" fn rust_main() -> ! {
    platform::init();
    kprintln!("=== RV32 M-mode No-MMU RTOS Kernel ===");
    kprintln!("Board: {}", platform::BOARD_NAME);
    kprintln!("Timer: {} Hz | Tick: {} Hz", platform::TIMER_FREQ_HZ, platform::TICK_HZ);

    // Boot task runs at coordinator priority 30 while staging tests.
    sched::init(30);
    arch::irq_enable();
    kprintln!(
        "CSRs: mtvec={:#010x} mstatus={:#010x} mie={:#010x}",
        arch::read_mtvec(),
        arch::read_mstatus(),
        arch::read_mie()
    );

    // Test 1: Preemptive CLINT timer tick & sleep_ticks.
    kprintln!("[1/4] Testing M-mode CLINT timer tick & sleep_ticks...");
    let t0 = sched::ticks();
    sched::sleep_ticks(5);
    let t1 = sched::ticks();
    assert!(t1.wrapping_sub(t0) >= 5, "timer tick did not advance");
    kprintln!("  PASS: ticks advanced {} -> {}", t0, t1);

    // Test 2: Priority Inheritance Mutex (L=5, M=15, H=25).
    kprintln!("[2/4] Testing RV32 Priority Inheritance Mutex (L/M/H)...");
    let tid_l = sched::spawn(5, pi_low_task, 0);
    while !PI_LOW_HELD.load(Ordering::Acquire) {
        sched::sleep_ticks(1);
    }
    let tid_h = sched::spawn(25, pi_high_task, 0);
    sched::sleep_ticks(2);
    assert_eq!(sched::task_effective_priority(tid_l), 25);
    let tid_m = sched::spawn(15, pi_med_task, 0);
    PI_RELEASE_LOW.store(true, Ordering::Release);
    sched::join(tid_h);
    sched::join(tid_m);
    sched::join(tid_l);
    assert!(PI_BOOST_OBSERVED.load(Ordering::Acquire));
    assert_eq!(PI_SEQ[0].load(Ordering::Acquire), 1);
    assert_eq!(PI_SEQ[1].load(Ordering::Acquire), 2);
    assert_eq!(PI_SEQ[2].load(Ordering::Acquire), 3);
    kprintln!("  PASS: PI boost 5 -> 25 verified, order=[L-release, H-done, M-done]");

    // Test 3: Real CLINT Timer-IRQ `RtQueue::try_send_from_isr` -> High-Priority Consumer + mcycle latency!
    kprintln!("[3/4] Testing Timer-IRQ FromISR RtQueue & IRQ-to-task latency...");
    let tid_rx = sched::spawn(28, isr_consumer_task, 0);
    sched::set_timer_isr_hook(Some(timer_isr_producer));
    sched::join(tid_rx);
    sched::set_timer_isr_hook(None);
    assert_eq!(ISR_SAMPLES_DONE.load(Ordering::Acquire), 16);
    let avg_irq_cycles = ISR_LATENCY_SUM.load(Ordering::Relaxed) / 16;
    kprintln!(
        "  PASS: 16 ISR items received | BENCH rv32_irq_to_task_cycles min={} avg={} max={}",
        ISR_LATENCY_MIN.load(Ordering::Relaxed),
        avg_irq_cycles,
        ISR_LATENCY_MAX.load(Ordering::Relaxed)
    );

    // Test 4: EventGroup WaitAll + clear_on_exit + RV32 context switch `mcycle` benchmark.
    kprintln!("[4/4] Testing EventGroup & RV32 context-switch mcycle benchmark...");
    let tid_eg = sched::spawn(24, eg_high_task, 0);
    sched::sleep_ticks(1);
    EVENT_GROUP.set_bits(0b01);
    let rem = EVENT_GROUP.set_bits(0b10);
    sched::join(tid_eg);
    assert_eq!(EG_HIGH_OBS.load(Ordering::Acquire), 0b11);
    assert_eq!(rem, 0);

    const SWITCH_ITERS: usize = 500;
    let tid_a = sched::spawn(20, yield_driver_task, SWITCH_ITERS);
    let tid_b = sched::spawn(20, yield_peer_task, SWITCH_ITERS);
    sched::join(tid_a);
    sched::join(tid_b);
    assert!(YIELD_DONE.load(Ordering::Acquire));
    let total_cycles = YIELD_CYCLES_TOTAL.load(Ordering::Acquire);
    let cycles_per_switch = total_cycles / (2 * SWITCH_ITERS as u32);
    kprintln!(
        "  PASS: EventGroup verified | BENCH rv32_ctx_switch_cycles switches={} total={} cycles_per_switch={}",
        2 * SWITCH_ITERS,
        total_cycles,
        cycles_per_switch
    );

    kprintln!("RV32_MMODE_RTOS_PASSED");
    platform::shutdown(true);
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    kprintln!("PANIC: {}", info);
    platform::shutdown(false);
}
