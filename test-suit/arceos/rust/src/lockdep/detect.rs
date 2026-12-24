use ax_std::os::arceos::{
    modules::{ax_hal::cpu::interrupt::irqs_enabled, ax_runtime::emergency_console},
    sync::{Mutex, RawSpinLock, RawSpinRwLock},
};

pub fn run() -> crate::TestResult {
    failed_attempts_preserve_the_owner();
    spin_single_task_abba();
    panic!("lockdep did not report an expected lock order inversion");
}

fn failed_attempts_preserve_the_owner() {
    let spin = RawSpinLock::new(());
    let irqs_before = irqs_enabled();
    {
        let _owner = spin.lock_irqsave();
        assert!(spin.try_lock_irqsave().is_none());
        assert!(!irqs_enabled());
    }
    assert_eq!(irqs_enabled(), irqs_before);
    assert!(spin.try_lock_irqsave().is_some());

    let mutex = Mutex::new(());
    let _owner = mutex.lock();
    assert!(mutex.try_lock().is_none());

    let rw = RawSpinRwLock::new(());
    let _writer = rw.write();
    assert!(rw.try_write().is_none());
}

fn spin_single_task_abba() {
    // Both the ax-sync bridge and native locks must use the same graph.
    let lock_a = ax_sync::RawSpinLock::new(());
    let lock_b = RawSpinLock::new(());

    {
        // A successful try cannot create B -> A.
        let _guard_b = lock_b.lock();
        let _guard_a = lock_a.try_lock().unwrap();
    }
    {
        // A is held, so the blocking acquisition must record A -> B.
        let _guard_a = lock_a.try_lock().unwrap();
        let _guard_b = lock_b.lock();
    }

    let _guard_b = lock_b.lock();
    // The same try must still succeed despite the established reverse order.
    assert!(lock_a.try_lock().is_some());

    // Synchronous output is required immediately before the terminal check.
    emergency_console::write_fmt(format_args!("LOCKDEP_TRYLOCK_OK\n"));
    let _guard_a = lock_a.lock();
}
