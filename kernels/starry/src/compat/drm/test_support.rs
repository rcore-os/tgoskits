// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../drm/LICENSE-MIT.
//! Host-side fixtures for DRM object lifecycle and helper behavior.

use std::{
    boxed::Box,
    sync::{
        Condvar, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::compat::drm::{
    display::mode_config::{drm_mode_config_cleanup, drmm_mode_config_init},
    runtime::list::init_list_head,
    session::{device_types::DrmDevice, drv_types::DrmDriver},
};

static HOST_CLOCK_ORIGIN: OnceLock<Instant> = OnceLock::new();
static NEXT_HOST_TASK_ID: AtomicU64 = AtomicU64::new(1);

std::thread_local! {
    static LOGICAL_NS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    static WAIT_ENTERED: std::cell::RefCell<Option<std::sync::mpsc::Sender<()>>> = const { std::cell::RefCell::new(None) };
    static HOST_TASK_ID: u64 = NEXT_HOST_TASK_ID.fetch_add(1, Ordering::Relaxed);
    static HOST_ADMIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static HOST_SIGNAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn with_task_policy<T>(admin: bool, signal: bool, run: impl FnOnce() -> T) -> T {
    struct Restore(bool, bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            HOST_ADMIN.set(self.0);
            HOST_SIGNAL.set(self.1);
        }
    }
    let _restore = Restore(HOST_ADMIN.replace(admin), HOST_SIGNAL.replace(signal));
    run()
}

static HOST_WAIT_STATE: (Mutex<u64>, Condvar) = (Mutex::new(0), Condvar::new());

/// Only this caller advances directly to its requested timeout.
pub(crate) fn advance_on_timeout() -> impl Drop {
    struct Restore(Option<u64>);
    impl Drop for Restore {
        fn drop(&mut self) {
            LOGICAL_NS.set(self.0);
        }
    }
    Restore(LOGICAL_NS.replace(Some(0)))
}

/// Signal once the wait has observed a false predicate under its wake generation.
pub(crate) fn observe_next_wait() -> std::sync::mpsc::Receiver<()> {
    let (entered, observed) = std::sync::mpsc::channel();
    assert!(WAIT_ENTERED.replace(Some(entered)).is_none());
    observed
}

pub(crate) fn host_now_ns() -> u64 {
    if let Some(now) = LOGICAL_NS.get() {
        return now;
    }
    HOST_CLOCK_ORIGIN
        .get_or_init(Instant::now)
        .elapsed()
        .as_nanos()
        .try_into()
        .unwrap_or(u64::MAX)
}

pub(crate) fn host_relax() {
    std::thread::yield_now();
}

pub(crate) fn host_current_task_id() -> Option<u64> {
    HOST_TASK_ID.with(|id| Some(*id))
}

pub(crate) fn host_can_block() -> bool {
    true
}

pub(crate) fn host_sleep_ns(nanos: u64) -> Result<(), i32> {
    std::thread::sleep(Duration::from_nanos(nanos));
    Ok(())
}

pub(crate) fn host_spawn(
    name: std::string::String,

    entry: crate::compat::drm::runtime::worker::TaskEntry,
) -> Result<(), i32> {
    std::thread::Builder::new()
        .name(name)
        .spawn(move || entry())
        .map(|_| ())
        .map_err(|_| -crate::compat::drm::runtime::config::ENOMEM)
}

pub(crate) fn host_preempt_disable() {}

pub(crate) fn host_preempt_enable() {}

pub(crate) fn host_irq_save_disable() -> core::ffi::c_ulong {
    0
}

/// # Safety
///
/// In this host mock, IRQ manipulation is a no-op; caller must provide valid flags.
pub(crate) unsafe fn host_irq_restore(_flags: core::ffi::c_ulong) {}

pub(crate) fn host_irq_disable() {}

pub(crate) fn host_irq_enable() {}

/// # Safety
///
/// `buf` must point to a writable, non-null buffer with capacity of at least 16 bytes (`TASK_COMM_LEN`).
pub(crate) unsafe extern "C" fn host_copy_current_comm(buf: *mut core::ffi::c_char) {
    assert!(!buf.is_null());
    let current = std::thread::current();
    let name = current.name().unwrap_or("drm-test").as_bytes();
    let len = name.len().min(15);
    // SAFETY: the TaskOps contract requires a writable 16-byte TASK_COMM_LEN
    // buffer; the final byte remains NUL due to the zero fill.
    unsafe {
        core::ptr::write_bytes(buf, 0, 16);
        core::ptr::copy_nonoverlapping(name.as_ptr(), buf.cast::<u8>(), len);
    }
}

/// # Safety
///
/// No caller-side invariants required; safe to call in any context.
pub(crate) unsafe extern "C" fn host_capable(capability: core::ffi::c_int) -> bool {
    capability == crate::compat::drm::runtime::config::CAP_SYS_ADMIN && HOST_ADMIN.get()
}

/// # Safety
///
/// No caller-side invariants required; safe to call in any context.
fn lock_host_wait_state() -> std::sync::MutexGuard<'static, u64> {
    HOST_WAIT_STATE
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn host_wait_timeout_until(timeout_ns: Option<u64>, ready: &dyn Fn() -> bool) -> bool {
    let deadline = timeout_ns.and_then(|timeout| host_now_ns().checked_add(timeout));
    loop {
        // Checking fence completion can itself wake this provider.
        // Evaluate the predicate outside the wait-state lock.
        let observed = *lock_host_wait_state();
        if ready() {
            return false;
        }
        if deadline.is_some_and(|end| host_now_ns() >= end) {
            return true;
        }

        let generation = lock_host_wait_state();
        // A wake after the generation sample but before this lock means the
        // condition may have changed. Recheck the predicate before sleeping.
        if *generation != observed {
            drop(generation);
            continue;
        }

        if let Some(entered) = WAIT_ENTERED.take() {
            entered.send(()).unwrap();
        }
        if let Some(deadline) = deadline {
            if LOGICAL_NS.get().is_some() {
                LOGICAL_NS.set(Some(deadline));
                drop(generation);
                continue;
            }
            let remaining = Duration::from_nanos(deadline.saturating_sub(host_now_ns()));
            if remaining.is_zero() {
                drop(generation);
                continue;
            }
            let (next, _) = HOST_WAIT_STATE
                .1
                .wait_timeout(generation, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            drop(next);
        } else {
            let next = HOST_WAIT_STATE
                .1
                .wait(generation)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            drop(next);
        }
    }
}

pub(crate) fn host_wake_all() {
    let mut generation = lock_host_wait_state();
    *generation = generation.wrapping_add(1);
    HOST_WAIT_STATE.1.notify_all();
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use std::cell::Cell;

    use super::{host_wait_timeout_until, host_wake_all};

    #[test]
    fn wait_predicate_may_reenter_wake_without_losing_it() {
        let calls = Cell::new(0);
        let timed_out = host_wait_timeout_until(Some(100_000_000), &|| {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                // Exercise a wake in the sample/check/relock interval. It
                // must neither reenter a held provider mutex nor be lost.
                host_wake_all();
                false
            } else {
                true
            }
        });

        assert!(!timed_out);
        assert_eq!(calls.get(), 2);
    }
}

/// # Safety
///
/// In this host mock, signals are never pending; the task pointer is unused and requires no preconditions.
pub(crate) unsafe extern "C" fn no_pending_host_signal(
    _state: i32,
    _task: *mut core::ffi::c_void,
) -> bool {
    HOST_SIGNAL.get()
}

/// Install the real host monotonic clock used by host-only DRM tests.
pub struct TestDrm {
    pub dev: Box<DrmDevice>,
    _driver: Box<DrmDriver>,
}

impl TestDrm {
    /// A device whose driver advertises `driver_features` (`DRIVER_*` bits).
    pub fn new(driver_features: u32) -> Self {
        crate::compat::drm::runtime::workqueue::init_workqueue_executor().unwrap();
        // SAFETY: `DrmDriver` consists solely of primitive integers, flags, and nullable function/data pointers.
        // All-zero bytes represent a valid uninitialized driver struct as allocated by kernel `kzalloc()`.
        let mut driver: Box<DrmDriver> = Box::new(unsafe { core::mem::zeroed() });
        driver.driver_features = driver_features;

        // SAFETY: `DrmDevice` consists of primitives, lists, locks, and nullable pointers.
        // An all-zero byte pattern represents valid initial state for these C-compatible fields before explicit initialization.
        let mut dev: Box<DrmDevice> = Box::new(unsafe { core::mem::zeroed() });
        dev.driver = &mut *driver;
        dev.driver_features = driver_features;
        // drm_dev_init(): the managed-resource list starts empty and dev starts with refcount 1.
        // SAFETY: `dev` is a valid, uniquely owned heap allocation. `addr_of_mut!` generates valid
        // pointers to internal fields that match the expectations of list, lock, and kref initializers.
        unsafe {
            init_list_head(core::ptr::addr_of_mut!(dev.managed.resources));
            core::ptr::addr_of_mut!(dev.event_lock)
                .write(crate::compat::drm::runtime::types::RawLock::new());
            core::ptr::addr_of_mut!(dev.vbl_lock)
                .write(crate::compat::drm::runtime::types::RawLock::new());
            core::ptr::addr_of_mut!(dev.vblank_time_lock)
                .write(crate::compat::drm::runtime::types::RawLock::new());
            core::ptr::addr_of_mut!(dev.managed.lock)
                .write(crate::compat::drm::runtime::types::TaskSpinLock::new());
            crate::compat::drm::runtime::memory::kref_init(core::ptr::addr_of_mut!(dev.r#ref));
        }
        Self {
            dev,
            _driver: driver,
        }
    }

    /// The raw device pointer handed to the C-ABI ports.
    pub fn ptr(&mut self) -> *mut DrmDevice {
        &mut *self.dev
    }

    /// The object-registry part of `drmm_mode_config_init()` only: the object
    /// id registry, the property and blob lists, and their mutexes. Used by
    /// tests that need ids and properties without the standard property set.
    pub fn init_registry(&mut self) {
        let ptr = self.ptr();
        // SAFETY: `ptr` is the live device owned by `self`; each call below
        // initialises one field of the device's mode_config in place.
        unsafe {
            let mc = core::ptr::addr_of_mut!((*ptr).mode_config);
            crate::compat::drm::runtime::mutex::mutex_init(core::ptr::addr_of_mut!(
                (*mc).registry_mutex
            ));
            crate::compat::drm::runtime::mutex::mutex_init(core::ptr::addr_of_mut!(
                (*mc).blob_lock
            ));

            init_list_head(core::ptr::addr_of_mut!((*mc).property_list));
            init_list_head(core::ptr::addr_of_mut!((*mc).property_blob_list));
        }
    }

    /// `drmm_mode_config_init()`: standard properties, id registries and lists.
    pub fn init_mode_config(&mut self) -> i32 {
        let ptr = self.ptr();
        // SAFETY: `ptr` is the live device owned by `self` and initialized in `TestDrm::new`.
        unsafe { drmm_mode_config_init(ptr) }
    }

    /// `drm_mode_config_cleanup()`: the explicit teardown the tests call.
    pub fn cleanup_mode_config(&mut self) {
        let ptr = self.ptr();
        // SAFETY: `ptr` is the live device owned by `self` whose mode_config was initialized earlier.
        unsafe { drm_mode_config_cleanup(ptr) }
    }
}
