use ax_sync::lock_api::{MutexClass, SleepingMutexAdapter, SleepingMutexClass};

pub fn use_runtime_sleeping_mutex<C: SleepingMutexClass>(
    lock: &lock_api::Mutex<SleepingMutexAdapter<C>, usize>,
) -> usize {
    *lock.lock()
}

pub fn require_class_metadata<C: MutexClass>() -> &'static core::panic::Location<'static> {
    C::SITE
}
