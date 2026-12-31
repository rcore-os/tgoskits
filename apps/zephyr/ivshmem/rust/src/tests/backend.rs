//! Host-only link targets for the Zephyr C backend. Record endpoint access
//! without simulating interrupts, device memory or a scheduler.

use std::{
    cell::RefCell,
    ffi::c_int,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{
    ApiGuard, EBUSY, ENODEV, PlatformView, STATE, Session, tgos_ivshmem_close_peer_result,
};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Call {
    Ring(u16),
    Wait(i32),
    TakeEvents,
    DisableInterrupts,
    ResetEvent,
}

thread_local! {
    // All backend calls in these tests are synchronous on the calling thread.
    static CALLS: RefCell<Vec<Call>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn take_calls() -> Vec<Call> {
    CALLS.take()
}

pub(super) struct InstalledSession(u16);

pub(super) fn install(session: Session) -> InstalledSession {
    let peer = session.target_peer;
    let _guard = ApiGuard::lock().unwrap();
    // SAFETY: the same backend lock guards every access to STATE, including
    // calls through the production notification and close entry points.
    let slots = unsafe { &mut *STATE.0.get() };
    assert!(slots[usize::from(peer)].is_none());
    slots[usize::from(peer)] = Some(session);
    InstalledSession(peer)
}

impl Drop for InstalledSession {
    fn drop(&mut self) {
        let result = tgos_ivshmem_close_peer_result(self.0);
        // Discard the close events as well if the same test thread is reused.
        CALLS.take();
        assert_eq!(result, 0);
    }
}

// Only the holder may access STATE. Fail on unexpected contention instead
// of spinning in a test, and publish slot updates to the next holder.
static LOCKED: AtomicBool = AtomicBool::new(false);

#[unsafe(no_mangle)]
extern "C" fn tgos_ivshmem_backend_lock() -> c_int {
    if LOCKED.swap(true, Ordering::Acquire) {
        -EBUSY
    } else {
        0
    }
}

#[unsafe(no_mangle)]
extern "C" fn tgos_ivshmem_backend_unlock() {
    LOCKED.store(false, Ordering::Release);
}

#[unsafe(no_mangle)]
extern "C" fn tgos_ivshmem_backend_ring_peer(peer: u16) -> c_int {
    CALLS.with_borrow_mut(|calls| calls.push(Call::Ring(peer)));
    0
}

#[unsafe(no_mangle)]
extern "C" fn tgos_ivshmem_backend_wait_event(timeout_ms: i32) -> c_int {
    CALLS.with_borrow_mut(|calls| calls.push(Call::Wait(timeout_ms)));
    0
}

#[unsafe(no_mangle)]
extern "C" fn tgos_ivshmem_backend_now_ms() -> i64 {
    0
}

#[unsafe(no_mangle)]
extern "C" fn tgos_ivshmem_backend_take_events() {
    CALLS.with_borrow_mut(|calls| calls.push(Call::TakeEvents));
}

#[unsafe(no_mangle)]
extern "C" fn tgos_ivshmem_backend_disable_interrupts() {
    CALLS.with_borrow_mut(|calls| calls.push(Call::DisableInterrupts));
}

#[unsafe(no_mangle)]
extern "C" fn tgos_ivshmem_backend_reset_event() {
    CALLS.with_borrow_mut(|calls| calls.push(Call::ResetEvent));
}

// Host tests have no PCI mappings. Never report success with invalid outputs.
#[unsafe(no_mangle)]
extern "C" fn tgos_ivshmem_backend_device_info(_: *mut u16, _: *mut u16) -> c_int {
    -ENODEV
}

#[unsafe(no_mangle)]
extern "C" fn tgos_ivshmem_backend_prepare_peer(_: u16, _: *mut PlatformView) -> c_int {
    -ENODEV
}

#[unsafe(no_mangle)]
extern "C" fn tgos_ivshmem_backend_legacy_peer(_: *mut u16) -> c_int {
    -ENODEV
}

#[unsafe(no_mangle)]
extern "C" fn tgos_ivshmem_backend_enable_interrupts() -> c_int {
    -ENODEV
}

#[unsafe(no_mangle)]
extern "C" fn tgos_ivshmem_backend_epochs(_: u16, _: *mut u64, _: *mut u64) -> c_int {
    -ENODEV
}
