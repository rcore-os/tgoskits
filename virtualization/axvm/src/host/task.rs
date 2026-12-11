//! Host task type facade for AxVM's ArceOS-backed runtime.

use std::vec::Vec;

use super::arceos;

pub(crate) type ThreadHandle = arceos::ArceOsThreadHandle;
pub(crate) type ThreadWakeHandle = arceos::ArceOsThreadWakeHandle;
pub(crate) type IrqNotification = arceos::ArceOsIrqNotification;
pub(crate) type WaitQueueHandle = arceos::ArceOsWaitQueueHandle;
pub(crate) use arceos::{
    ArceOsCpuSet as CpuSet, ArceOsSchedulePolicy as SchedulePolicy,
    ArceOsSwitchReason as SwitchReason, ArceOsThreadExtension as ThreadExtension,
    ArceOsThreadExtensionOps as ThreadExtensionOps, ArceOsThreadId as ThreadId,
};

pub(crate) fn current_thread() -> ThreadHandle {
    arceos::current_thread()
}

pub(crate) use ax_std::os::arceos::{
    task::{
        runtime::{ExclusiveCpuLease, ExclusiveThreadPermit},
        sched::{CpuId, active_cpu_set, exclusive_cpu_pool, housekeeping_cpu_set},
        thread::StagedThread,
    },
    thread::builder,
};

pub(crate) fn reserve_exclusive_cpus(cpus: &[usize]) -> crate::AxVmResult<Vec<ExclusiveCpuLease>> {
    if cpus.is_empty() {
        return Ok(Vec::new());
    }
    let ids = cpus
        .iter()
        .map(|&cpu| {
            u32::try_from(cpu)
                .map(CpuId::new)
                .map_err(|_| crate::AxVmError::invalid_config("unrepresentable host CPU"))
        })
        .collect::<crate::AxVmResult<Vec<_>>>()?;
    ax_std::os::arceos::task::sched::lease_exclusive_cpus(&ids)
        .map_err(|error| crate::AxVmError::host("reserve exclusive vCPU CPUs", error))
}

pub(crate) fn yield_now() {
    arceos::yield_now();
}

pub(crate) fn cpu_set_from_raw_bits(bits: usize) -> CpuSet {
    arceos::cpu_set_from_raw_bits(bits)
}

pub(crate) fn current_cpu_id() -> usize {
    arceos::current_cpu_id()
}

pub(crate) fn run_on_cpu_sync(
    cpu_id: usize,
    operation: unsafe fn(*mut ()),
    argument: *mut (),
) -> Result<(), arceos::ArceOsIrqError> {
    arceos::run_on_cpu_sync(cpu_id, operation, argument)
}

pub(crate) fn wait_queue_wait_until(queue: &WaitQueueHandle, condition: impl Fn() -> bool) {
    arceos::wait_queue_wait_until(queue, condition);
}

pub(crate) fn wait_queue_wake(queue: &WaitQueueHandle, count: u32) {
    arceos::wait_queue_wake(queue, count);
}

pub(crate) fn send_ipi(cpu_id: usize) {
    arceos::send_ipi(cpu_id);
}
