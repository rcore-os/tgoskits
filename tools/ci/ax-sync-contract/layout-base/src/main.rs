use core::mem::{align_of, size_of};

use ax_sync::{
    Mutex, MutexGuard, RawSpinLock, RawSpinLockGuard, RawSpinRwLock, RawSpinRwLockReadGuard,
    RawSpinRwLockWriteGuard,
};

fn main() {
    println!(
        "mutex={}@{} mutex_guard={}@{} spin={}@{} spin_guard={}@{} rwlock={}@{} read_guard={}@{} \
         write_guard={}@{}",
        size_of::<Mutex<()>>(),
        align_of::<Mutex<()>>(),
        size_of::<MutexGuard<'static, ()>>(),
        align_of::<MutexGuard<'static, ()>>(),
        size_of::<RawSpinLock<()>>(),
        align_of::<RawSpinLock<()>>(),
        size_of::<RawSpinLockGuard<'static, ()>>(),
        align_of::<RawSpinLockGuard<'static, ()>>(),
        size_of::<RawSpinRwLock<()>>(),
        align_of::<RawSpinRwLock<()>>(),
        size_of::<RawSpinRwLockReadGuard<'static, ()>>(),
        align_of::<RawSpinRwLockReadGuard<'static, ()>>(),
        size_of::<RawSpinRwLockWriteGuard<'static, ()>>(),
        align_of::<RawSpinRwLockWriteGuard<'static, ()>>(),
    );
}
