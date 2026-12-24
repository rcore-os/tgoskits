use std::time::{Duration, Instant};

use ax_percpu::{cpu_num, this_cpu_id};
#[cfg(feature = "task-message-queue")]
use ax_std::os::arceos::task::thread::{ThreadHandle, ThreadId, ThreadState};
#[cfg(feature = "task-message-queue")]
use ax_std::thread::JoinHandle;
use ax_std::{
    os::arceos::{
        api::task::{AxCpuMask, ax_set_current_affinity},
        task::sched::{CpuId, CpuSet},
    },
    thread,
};

pub(super) const PROGRESS_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn cpu_mask(cpu: u32) -> CpuSet {
    let mut mask = CpuSet::empty(cpu_num());
    assert!(mask.insert(CpuId::new(cpu)), "invalid CPU id {cpu}");
    mask
}

pub(super) fn pin_current_to_cpu(cpu: usize) {
    assert!(
        ax_set_current_affinity(AxCpuMask::one_shot(cpu)).is_ok(),
        "failed to pin RT test task to CPU {cpu}"
    );
    wait_until(|| this_cpu_id() == cpu, "RT test task did not migrate");
}

pub(super) fn wait_until(mut condition: impl FnMut() -> bool, message: &str) {
    let started = Instant::now();
    while !condition() {
        assert!(started.elapsed() < PROGRESS_TIMEOUT, "{message}");
        thread::yield_now();
    }
}

#[cfg(feature = "task-message-queue")]
pub(super) fn wait_blocked<T>(worker: &JoinHandle<T>) {
    let raw = worker.thread().id().as_u64().get();
    let id = ThreadId::from_parts(raw as u32, (raw >> 32) as u32);
    let handle = ThreadHandle::lookup(id).expect("worker thread must exist");
    wait_until(
        || handle.state() == ThreadState::Blocked,
        "worker did not block",
    );
}
