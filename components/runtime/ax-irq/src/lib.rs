//! Runtime interrupt actions and dispatch.

#![no_std]

#[cfg(any(feature = "ipi", target_arch = "riscv64", test))]
extern crate alloc;
#[cfg(test)]
extern crate std;

use ax_plat::{
    arch::trap::set_irq_handler,
    irq::{handle, prepare},
};

#[cfg(feature = "ipi")]
pub mod ipi;
mod registry;
#[cfg(test)]
mod test_sync;

pub use ax_percpu::CpuPin;
#[cfg(feature = "smp")]
pub use ax_plat::irq::init_secondary_boot_irqs;
#[cfg(feature = "ipi")]
pub use ax_plat::irq::{IpiTarget, ipi_irq, send_ipi};
pub use ax_plat::{
    arch::trap::{InterruptedContext, InterruptedPrivilege, TrapOrigin},
    irq::{
        CPU_LOCAL_IRQ_DOMAIN, LEGACY_IRQ_DOMAIN, X86_LAPIC_DOMAIN, init_boot_irqs, reachable_cpus,
        resolve_percpu as resolve_percpu_irq, resolve_source as resolve_irq_source, set_trigger,
    },
};
pub use irq_framework::{
    AcpiGsiController, AcpiGsiRoute, AcpiIrqPolarity, AcpiIrqTrigger, AutoEnable, BoxedIrqHandler,
    CpuId, CpuMask, DeferredActivation, HwIrq, IrqAffinity, IrqContext, IrqDomainId, IrqError,
    IrqExecution, IrqFault, IrqHandle, IrqId, IrqLineState, IrqOrigin, IrqOutcome, IrqPlacement,
    IrqRequest, IrqReturn, IrqScope, IrqSource, IrqStatus, IrqTrigger, ShareMode, ThreadedRoute,
    TrapVector,
};
#[cfg(all(
    target_arch = "riscv64",
    feature = "host-test",
    not(target_os = "none")
))]
pub use registry::host;
#[cfg(any(target_arch = "riscv64", test))]
pub use registry::riscv64_hv;
pub use registry::{
    PlatformIrqDispatch, RunOnCpuSync, close_global_irq_target, cpu_online, disable_irq,
    dispatch_ipi_irq_on, dispatch_irq, dispatch_irq_on, enable_irq, free_irq, in_irq_context,
    in_irq_context_on, in_irq_context_pinned, initialize_housekeeping_irqs, irq_affinity,
    irq_fault, irq_status, is_cpu_online, prepare_boot_irq_targets, publish_threaded_irq,
    reopen_global_irq_target, request_irq, request_percpu_irq, request_shared_irq, retire_irq,
    retry_irq_recovery, retry_retired_irqs, run_on_cpu_sync, set_affinity, set_run_on_cpu_sync,
    set_threaded_irq_hooks, synchronize_irq, take_threaded_irq,
};

/// Controls a CPU-local interrupt on the current processor. This is used
/// for local PPIs that must be armed from an owner-CPU hook without an IPI.
/// Global device lines may only be changed through their registration.
pub fn set_local_irq_enabled(irq: IrqId, enabled: bool) -> Result<(), IrqError> {
    ax_plat::irq::validate_percpu(irq)?;
    ax_plat::irq::set_enable(irq, enabled)
}

/// IRQ handler.
///
/// Normalizes both hardware-trap and hypervisor VM-exit callers to the same
/// local-IRQ-disabled entry contract. A hypervisor may restore the host IRQ
/// state before forwarding a deferred external interrupt.
///
/// # Warning
///
/// Make sure called in an interrupt context or hypervisor VM exit handler.
pub fn handle_irq(vector: usize, origin: TrapOrigin) -> bool {
    let origin = match origin {
        TrapOrigin::Kernel => IrqOrigin::Kernel,
        TrapOrigin::User => IrqOrigin::User,
    };
    with_irq_entry(
        || prepare(TrapVector(vector)),
        || handle(TrapVector(vector), origin).is_some(),
    )
}

/// Dispatches an IRQ that was acknowledged by an architecture backend and
/// completes its controller token before IRQ-return scheduling.
///
/// Hypervisors may consume the physical interrupt token while the guest is
/// running and dispatch the already-resolved action only after dropping guest
/// CPU ownership. This entry retains the same IRQ/preemption contract as a
/// hardware trap without acknowledging the controller a second time.
/// `complete` must finish the matching controller transaction without sleeping
/// or enabling local IRQs.
pub fn handle_acknowledged_irq(irq: IrqId, complete: impl FnOnce()) -> IrqOutcome {
    with_irq_entry_and_completion(|| {}, || dispatch_irq(irq, IrqOrigin::Kernel), complete)
}

/// Runs an already claimed top-half with the hardware acknowledgement retained
/// until the callback and the controller's completion operation both return.
pub fn run_hard_irq<E>(
    dispatch: PlatformIrqDispatch,
    complete: impl FnOnce() -> Result<(), E>,
) -> Result<IrqOutcome, (PlatformIrqDispatch, E)> {
    with_irq_entry(|| {}, || dispatch.run(complete))
}

fn with_irq_entry<T>(prepare: impl FnOnce(), dispatch: impl FnOnce() -> T) -> T {
    with_irq_entry_and_completion(prepare, dispatch, || {})
}

fn with_irq_entry_and_completion<T>(
    prepare: impl FnOnce(),
    dispatch: impl FnOnce() -> T,
    complete: impl FnOnce(),
) -> T {
    let mut irq_guard = ax_sync::IrqSaveGuard::new();
    prepare();
    let preempt_guard = irq_guard.disable_preempt_for_irq_return();
    ax_sync::hardirq_enter();
    let result = dispatch();
    ax_sync::hardirq_exit();

    finish_irq_entry(|| drop(preempt_guard), complete);
    drop(irq_guard);
    result
}

fn finish_irq_entry(release_preempt: impl FnOnce(), complete: impl FnOnce()) {
    complete();
    release_preempt(); // Explicit IRQ-return scheduling keeps local IRQs disabled.
}

/// Installs the default IRQ dispatcher into the architecture's trap hook.
///
/// This is intended for runtimes that dispatch traps through
/// [`ax_plat::arch::trap::dispatch_irq`] instead of relying on the `#[irq_handler]`
/// link-time override path.
pub fn init_common_irq_handler() {
    let _ = set_irq_handler(handle_trap_irq);
}

#[ax_percpu::def_percpu]
static INTERRUPTED_CONTEXT: Option<InterruptedContext> = None;

/// Returns the by-value snapshot for the current IRQ dispatch scope.
pub fn interrupted_context() -> Option<InterruptedContext> {
    let _irq = ax_sync::IrqSaveGuard::new();
    // SAFETY: IRQ exclusion prevents migration and concurrent local mutation.
    unsafe { ax_percpu::with_cpu_pin(|pin| INTERRUPTED_CONTEXT.with_current(pin, |v| *v)) }
        .ok()
        .flatten()
}

fn replace_interrupted_context(next: Option<InterruptedContext>) -> Option<InterruptedContext> {
    // SAFETY: only the IRQ-dispatch closure and its guard call this function;
    // both run with local interrupts disabled on the same CPU.
    unsafe {
        ax_percpu::with_cpu_pin(|pin| {
            ax_percpu::with_exclusive_cpu(pin, |exclusive| {
                INTERRUPTED_CONTEXT.with_current_mut(exclusive, |v| core::mem::replace(v, next))
            })
        })
    }
    .expect("IRQ dispatch requires an installed CPU area")
}

fn handle_trap_irq(vector: usize, origin: TrapOrigin, context: Option<InterruptedContext>) -> bool {
    struct Snapshot(Option<InterruptedContext>);
    impl Drop for Snapshot {
        fn drop(&mut self) {
            replace_interrupted_context(self.0);
        }
    }
    let origin = match origin {
        TrapOrigin::Kernel => IrqOrigin::Kernel,
        TrapOrigin::User => IrqOrigin::User,
    };
    with_irq_entry(
        || prepare(TrapVector(vector)),
        || {
            let _snapshot = Snapshot(replace_interrupted_context(context));
            handle(TrapVector(vector), origin).is_some()
        },
    )
}

/// Creates a legacy IRQ id without truncating the raw IRQ number.
pub fn try_legacy_irq(raw: usize) -> Result<IrqId, IrqError> {
    let hwirq = u32::try_from(raw).map_err(|_| IrqError::InvalidIrq)?;
    Ok(IrqId::new(LEGACY_IRQ_DOMAIN, HwIrq(hwirq)))
}

/// Compatibility constructor for legacy numeric IRQ users.
pub fn legacy_irq(raw: usize) -> Result<IrqId, IrqError> {
    try_legacy_irq(raw)
}

/// Returns the legacy raw IRQ number when this id is in the legacy domain.
pub const fn legacy_irq_raw(irq: IrqId) -> Option<usize> {
    if irq.domain.0 == LEGACY_IRQ_DOMAIN.0 {
        Some(irq.hwirq.0 as usize)
    } else {
        None
    }
}

/// Legacy constructor kept only for upper-layer compatibility.
#[allow(non_snake_case)]
pub fn IrqNumber(raw: usize) -> Result<IrqId, IrqError> {
    legacy_irq(raw)
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, vec::Vec};

    use super::finish_irq_entry;

    #[test]
    fn acknowledged_irq_completion_precedes_preempt_release() {
        let events = RefCell::new(Vec::new());

        finish_irq_entry(
            || events.borrow_mut().push("preempt-release"),
            || events.borrow_mut().push("controller-complete"),
        );

        assert_eq!(
            *events.borrow(),
            ["controller-complete", "preempt-release"],
            "an acknowledged controller token must not remain active across IRQ-return scheduling",
        );
    }
}
