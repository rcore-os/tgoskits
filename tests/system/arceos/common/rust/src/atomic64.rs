//! 64-bit atomic operations, including contention under timer preemption.
//!
//! The RISC-V 32-bit std build uses an S-mode interrupt-masked 64-bit backend.
//! This exercises the full `AtomicU64`/`AtomicI64` surface and verifies that
//! concurrent `fetch_add` calls do not lose updates while timer interrupts are
//! delivered.

use core::sync::atomic::Ordering;
use std::{
    sync::{Arc, Barrier},
    thread,
    time::Duration,
};

#[cfg(not(target_has_atomic = "64"))]
use ax_atomic::AtomicExt;
use ax_atomic::{AtomicI64, AtomicU64};

fn test_u64_operations() {
    let value = AtomicU64::new(5);
    assert_eq!(value.load(Ordering::Acquire), 5);
    value.store(10, Ordering::Release);
    assert_eq!(value.swap(11, Ordering::AcqRel), 10);
    assert_eq!(
        value.compare_exchange(11, 12, Ordering::AcqRel, Ordering::Acquire),
        Ok(11)
    );
    assert_eq!(
        value.compare_exchange(11, 13, Ordering::AcqRel, Ordering::Acquire),
        Err(12)
    );
    assert_eq!(value.load(Ordering::Acquire), 12);
    assert_eq!(
        value.compare_exchange_weak(12, 14, Ordering::AcqRel, Ordering::Acquire),
        Ok(12)
    );
    assert_eq!(value.fetch_add(6, Ordering::AcqRel), 14);
    assert_eq!(value.fetch_sub(4, Ordering::AcqRel), 20);
    assert_eq!(value.fetch_or(0x100, Ordering::AcqRel), 16);
    assert_eq!(value.fetch_and(0x0f, Ordering::AcqRel), 0x110);
    assert_eq!(value.fetch_xor(0x0a, Ordering::AcqRel), 0);
    assert_eq!(value.fetch_nand(0x03, Ordering::AcqRel), 0x0a);
    assert_eq!(
        value.fetch_max(0x55, Ordering::AcqRel),
        0xffff_ffff_ffff_fffd
    );
    assert_eq!(
        value.fetch_min(0x11, Ordering::AcqRel),
        0xffff_ffff_ffff_fffd
    );
    assert_eq!(value.load(Ordering::SeqCst), 0x11);

    let updated = value
        .try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
            (old == 0x11).then_some(0x22)
        })
        .unwrap();
    assert_eq!(updated, 0x11);
    assert_eq!(value.load(Ordering::Acquire), 0x22);
    assert!(
        value
            .try_update(Ordering::AcqRel, Ordering::Acquire, |_| None)
            .is_err()
    );
    assert_eq!(value.load(Ordering::Acquire), 0x22);
}

fn test_u64_carry_across_low_word() {
    let value = AtomicU64::new(u32::MAX as u64);
    assert_eq!(
        value.fetch_add(1, Ordering::AcqRel),
        u32::MAX as u64,
        "fetch_add must return the value before the low-word carry"
    );
    assert_eq!(value.load(Ordering::Acquire), 1u64 << 32);
    assert_eq!(value.fetch_sub(1, Ordering::AcqRel), 1u64 << 32);
    assert_eq!(value.load(Ordering::Acquire), u32::MAX as u64);
    assert_eq!(
        value.compare_exchange(
            u32::MAX as u64,
            1u64 << 32,
            Ordering::AcqRel,
            Ordering::Acquire
        ),
        Ok(u32::MAX as u64)
    );
    assert_eq!(value.load(Ordering::Acquire), 1u64 << 32);
}

fn test_i64_operations() {
    let value = AtomicI64::new(-5);
    assert_eq!(value.fetch_add(-3, Ordering::AcqRel), -5);
    assert_eq!(value.fetch_sub(2, Ordering::AcqRel), -8);
    assert_eq!(value.fetch_max(-4, Ordering::AcqRel), -10);
    assert_eq!(value.fetch_min(-9, Ordering::AcqRel), -4);
    assert_eq!(
        value.compare_exchange(-8, 7, Ordering::AcqRel, Ordering::Acquire),
        Err(-9)
    );
    assert_eq!(value.load(Ordering::Acquire), -9);
    assert_eq!(
        value.compare_exchange(-9, 7, Ordering::AcqRel, Ordering::Acquire),
        Ok(-9)
    );
    assert_eq!(value.swap(-1, Ordering::SeqCst), 7);
    assert_eq!(value.load(Ordering::SeqCst), -1);

    let boundary = AtomicI64::new(i64::MIN + 1);
    assert_eq!(boundary.fetch_sub(2, Ordering::AcqRel), i64::MIN + 1);
    assert_eq!(boundary.load(Ordering::Acquire), i64::MAX);
    assert_eq!(boundary.fetch_add(2, Ordering::AcqRel), i64::MAX);
    assert_eq!(boundary.load(Ordering::Acquire), i64::MIN + 1);
}

fn test_contention_under_timer_ticks() {
    const WORKERS: usize = 2;
    const ITERATIONS: usize = 100_000;

    let counter = Arc::new(AtomicU64::new(0));
    let barrier = Arc::new(Barrier::new(WORKERS + 1));
    let mut workers = Vec::with_capacity(WORKERS);
    for _ in 0..WORKERS {
        let counter = Arc::clone(&counter);
        let barrier = Arc::clone(&barrier);
        workers.push(thread::spawn(move || {
            barrier.wait();
            for _ in 0..ITERATIONS {
                counter.fetch_add(1, Ordering::AcqRel);
            }
        }));
    }

    // Keep the main task runnable long enough for timer interrupts to land
    // between the workers' atomic updates.
    barrier.wait();
    thread::sleep(Duration::from_millis(200));
    for worker in workers {
        worker.join().expect("atomic worker must finish");
    }
    assert_eq!(
        counter.load(Ordering::Acquire),
        (WORKERS * ITERATIONS) as u64,
        "concurrent 64-bit atomic increments must not be lost"
    );
}

#[cfg(target_arch = "riscv32")]
fn test_sie_restore() {
    use ax_cpu::interrupt::{disable_irqs, enable_irqs, irqs_enabled};

    fn exercise(value: &AtomicU64, negative: &AtomicI64) {
        let _ = value.load(Ordering::Acquire);
        value.store(1, Ordering::Release);
        let _ = value.compare_exchange(1, 2, Ordering::AcqRel, Ordering::Acquire);
        let _ = value.fetch_add(1u64 << 32, Ordering::AcqRel);
        let _ = AtomicExt::try_update(value, Ordering::AcqRel, Ordering::Acquire, |old| {
            Some(old.wrapping_add(1))
        });
        let _ = negative.fetch_sub(1, Ordering::AcqRel);
    }

    let value = AtomicU64::new(0);
    let negative = AtomicI64::new(-1);
    let restore = irqs_enabled();

    enable_irqs();
    assert!(irqs_enabled(), "SIE probe must start enabled");
    exercise(&value, &negative);
    assert!(
        irqs_enabled(),
        "64-bit atomics must restore an initially enabled SIE"
    );

    disable_irqs();
    assert!(!irqs_enabled(), "SIE probe must start disabled");
    exercise(&value, &negative);
    assert!(
        !irqs_enabled(),
        "64-bit atomics must keep an initially disabled SIE disabled"
    );

    if restore {
        enable_irqs();
    }
}

pub fn run() -> crate::TestResult {
    test_u64_operations();
    test_u64_carry_across_low_word();
    test_i64_operations();
    #[cfg(target_arch = "riscv32")]
    test_sie_restore();
    test_contention_under_timer_ticks();
    println!("atomic64: 64-bit atomic operations OK");
    Ok(())
}
