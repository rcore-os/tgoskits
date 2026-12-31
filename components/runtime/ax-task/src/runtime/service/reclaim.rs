use alloc::string::String;
use core::pin::Pin;

use crate::{
    executor::CoroutineHeader,
    runtime::{
        TaskSystem,
        context::{runtime_task_system, validate_task_context},
        delivery::inbox::PublishResult,
        switch::dispatch::yield_current_cpu,
        task_runtime,
    },
    sync::irq::{IrqWaitToken, cell::RetryPass},
    thread::{TaskError, ThreadBuilder, current::current_thread_handle},
};

#[cfg(feature = "fault-injection")]
static TASK_WORK_THREAD: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Returns the shutdown-lifetime worker identity for isolated runtime probes.
///
/// Tests which exercise the final CPU-offline transaction must first move
/// background workers out of the target CPU through normal affinity completion.
/// This observer does not change worker placement or retain a management lease.
#[cfg(feature = "fault-injection")]
pub fn deferred_task_work_service_thread() -> Result<crate::thread::ThreadId, TaskError> {
    let raw = TASK_WORK_THREAD.load(core::sync::atomic::Ordering::Acquire);
    if raw == 0 {
        return Err(TaskError::NotInitialized);
    }
    Ok(crate::thread::ThreadId::from_parts(
        raw as u32,
        (raw >> 32) as u32,
    ))
}

pub(crate) fn publish_deferred_coroutine_reclaim(header: Pin<&'static CoroutineHeader>) {
    let system = runtime_task_system().unwrap_or_else(|_| {
        task_runtime::fatal_invariant(0x4558_0008, header.address());
    });
    match system.publish_deferred_coroutine_reclaim(header) {
        PublishResult::Published => {}
        PublishResult::AlreadyPending | PublishResult::WrongKind => {
            task_runtime::fatal_invariant(0x4558_0004, header.address());
        }
    }
}

/// Notifies the resource reaper after a runtime drops the last active-mm lease.
///
/// This allocation-free publication is valid from the IRQ-off switch tail and
/// carries no OS callback or address-space pointer.
pub fn notify_address_space_reclaim() {
    if let Ok(system) = runtime_task_system() {
        system.publish_resource_release_ready();
    }
}

/// Creates the shutdown-lifetime service thread for callbacks and reclamation.
///
/// A runtime must call this once after publishing its primary scheduler CPU and
/// before allowing ordinary application threads to exit. The service is the
/// only consumer of deferred Deadline, exit, and destruction work.
pub fn start_deferred_task_work_service() -> Result<(), TaskError> {
    let system = runtime_task_system()?;
    system.begin_task_work_worker_install()?;
    let worker = match ThreadBuilder::new(String::from("ax-task-reaper"))
        .affinity(system.housekeeping_cpu_span().clone())
        .spawn(task_work_service_entry)
    {
        Ok(worker) => worker,
        Err(error) => {
            system.cancel_task_work_worker_install();
            return Err(error);
        }
    };
    #[cfg(feature = "fault-injection")]
    TASK_WORK_THREAD.store(worker.id().as_u64(), core::sync::atomic::Ordering::Release);
    worker.detach();
    Ok(())
}

fn task_work_service_entry() {
    if task_work_service_loop().is_err() {
        task_runtime::fatal_invariant(0x4558_0030, 0);
    }
}

fn task_work_service_loop() -> Result<(), TaskError> {
    const BATCH_LIMIT: usize = 64;

    let system = runtime_task_system()?;
    let doorbell = system.task_work_doorbell();
    let wake_owner = current_thread_handle()?.wake_handle();
    let waiter = crate::sync::irq::worker::IrqWorkerWaiter::new(wake_owner);
    system.finish_task_work_worker_install();

    loop {
        if let Some(claim) = doorbell.claim_pending() {
            debug_assert_ne!(claim.epoch(), 0);
        }
        let retries = system.irq_wake_retries.drain(system, BATCH_LIMIT);
        if system.retired_waiters.drain(BATCH_LIMIT) || matches!(retries, RetryPass::More) {
            doorbell.reassert_pending();
        }
        let batch = service_task_work_pass(system, &doorbell, BATCH_LIMIT)?;
        let pending_after_pass = doorbell.claim_pending().is_some();
        match task_work_service_action(batch, pending_after_pass, BATCH_LIMIT) {
            TaskWorkServiceAction::Yield => {
                yield_current_cpu()?;
                continue;
            }
            TaskWorkServiceAction::Wait if matches!(retries, RetryPass::Unavailable) => {
                // Only an actual failed delivery needs a retry timer. A new
                // publication can still interrupt the backoff immediately.
                match waiter.wait_timeout(doorbell.event(), core::time::Duration::from_millis(1)) {
                    Ok(_) => {}
                    Err(TaskError::TimerCapacity) => yield_current_cpu()?,
                    Err(error) => return Err(error),
                }
            }
            TaskWorkServiceAction::Wait => {
                waiter.wait(doorbell.event())?;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TaskWorkServiceAction {
    Yield,
    Wait,
}

pub(crate) fn task_work_service_action(
    batch: Option<crate::runtime::service::DeferredTaskWorkBatch>,
    pending_after_pass: bool,
    limit: usize,
) -> TaskWorkServiceAction {
    let action = match batch {
        None => TaskWorkServiceAction::Yield,
        Some(batch) if batch.saturated(limit) || pending_after_pass => TaskWorkServiceAction::Yield,
        Some(_) => TaskWorkServiceAction::Wait,
    };
    #[cfg(feature = "qperf-metrics")]
    match action {
        TaskWorkServiceAction::Yield => {
            crate::diagnostics::counters::record_task_work_worker_yield()
        }
        TaskWorkServiceAction::Wait => crate::diagnostics::counters::record_task_work_worker_wait(),
    }
    action
}

pub(crate) fn service_task_work_pass(
    system: &TaskSystem,
    doorbell: &crate::runtime::delivery::work::TaskWorkDoorbell,
    limit: usize,
) -> Result<Option<crate::runtime::service::DeferredTaskWorkBatch>, TaskError> {
    match system.service_deferred_task_work(limit) {
        Ok(batch) => {
            #[cfg(feature = "qperf-metrics")]
            crate::diagnostics::counters::record_task_work_worker_pass(batch.processed());
            Ok(Some(batch))
        }
        Err(TaskError::ThreadBusy) => {
            doorbell.reassert_pending();
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Detaches one IRQ waiter and waits out any in-flight notification claim.
///
/// Linux PREEMPT_RT owns hard irq-work completion through the BUSY claim: the
/// executor clears it as its final access, and `irq_work_sync()` on the hard
/// path busy-waits for that clear. The IRQ cell follows the same rule: the
/// notifier's `Notifying` claim covers every access to the registration and
/// its wake payload and publishes `Notified` last. This quiesce step observes
/// that publication before releasing the pin and allowing storage reuse.
///
/// Callers must invoke this in task context before reusing or releasing
/// storage reachable through the matching [`IrqWaitRegistration`]. Hard-IRQ
/// teardown must instead move the token to a task-context worker.
pub fn quiesce_irq_wait(token: IrqWaitToken<'_>) -> Result<(), TaskError> {
    validate_task_context()?;
    token.detach().finish();
    Ok(())
}
