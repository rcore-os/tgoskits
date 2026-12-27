use ax_std::os::arceos::{
    modules::{ax_hal::cpu::interrupt::irqs_enabled, ax_runtime::emergency_console},
    sync::{Mutex, RawSpinLock, RawSpinRwLock, RwSemaphore},
};

pub fn run() -> crate::TestResult {
    failed_attempts_preserve_the_owner();
    mutex_initialization_sites_are_distinct();
    rwsem_lifetime();
    third_party_classes();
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

fn mutex_initialization_sites_are_distinct() {
    fn repeat_order(outer: Mutex<()>, inner: Mutex<()>) {
        // The first pair records the dependency. If both sites collapsed
        // into one class, the second acquisition would see a reverse edge.
        for _ in 0..2 {
            let _outer = outer.lock_interruptible(|| false).unwrap();
            let _inner = inner.lock();
        }
    }

    repeat_order(Mutex::new(()), Mutex::new(()));
    repeat_order(Mutex::default(), Mutex::default());
    repeat_order(Mutex::from(()), Mutex::from(()));
}

fn spin_single_task_abba() {
    // Both the ax-sync bridge and native locks must use the same graph.
    let lock_a = ax_sync::RawSpinLock::new_initialized(());
    let lock_b = RawSpinLock::new(());
    let shared = RawSpinRwLock::new(());
    let other = ax_sync::RawSpinRwLock::new_initialized(());
    // Recursive raw readers can pass each other in either order.
    {
        let _one = shared.read();
        let _two = other.read();
        let _again = shared.read();
    }
    {
        let _one = other.read();
        let _two = shared.read();
    }

    {
        // A successful try cannot create B -> A.
        let _guard_b = lock_b.lock();
        let _guard_a = lock_a.try_lock().unwrap();
    }
    {
        // A successful try is a holder. The writer can wait for readers.
        let _guard_a = lock_a.try_lock().unwrap();
        let _writer = shared.write();
    }
    {
        // A -> shared -> B requires the reader to remain visible until drop.
        let _reader = shared.read();
        let _guard_b = lock_b.lock();
    }

    let _guard_b = lock_b.lock();
    // The same try must still succeed despite the established reverse order.
    assert!(lock_a.try_lock().is_some());

    // Synchronous output is required immediately before the terminal check.
    emergency_console::write_fmt(format_args!("LOCKDEP_TRYLOCK_OK\n"));
    let _guard_a = lock_a.lock();
}

fn rwsem_lifetime() {
    let a = RwSemaphore::new(());
    let b = RwSemaphore::new(());
    for _ in 0..2 {
        let _outer = a.write();
        let _inner = b.write();
    }
    let _reader = a.read();
    assert!(a.try_write().is_none());
}

fn third_party_classes() {
    use core::panic::Location;

    use ax_sync::lock_api::{Mutex, MutexClass, SleepingMutexClass};

    enum Queue {}
    enum Device {}
    impl MutexClass for Queue {
        const SITE: &'static Location<'static> = Location::caller();
    }
    impl MutexClass for Device {
        const SITE: &'static Location<'static> = Location::caller();
    }

    // SAFETY: The test runtime binds the native sleeping PI mutex provider.
    unsafe impl SleepingMutexClass for Queue {}
    // SAFETY: The test runtime binds the native sleeping PI mutex provider.
    unsafe impl SleepingMutexClass for Device {}

    let queue = Mutex::<Queue, _>::new(());
    let device = Mutex::<Device, _>::new(());
    for _ in 0..2 {
        let _queue = queue.lock();
        let _device = device.lock();
        assert!(queue.try_lock().is_none());
    }
    assert!(queue.try_lock().is_some());
}
