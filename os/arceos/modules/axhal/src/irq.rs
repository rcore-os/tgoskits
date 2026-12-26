//! Interrupt management.

use ax_cpu::trap::set_irq_handler;
pub use ax_cpu::trap::{InterruptedContext, InterruptedPrivilege, TrapOrigin};
#[cfg(feature = "smp")]
pub use ax_plat::irq::init_secondary_boot_irqs;
pub use ax_plat::irq::{
    AARCH64_GIC_DOMAIN, AcpiGsiController, AcpiGsiRoute, AcpiIrqPolarity, AcpiIrqTrigger,
    AutoEnable, BoxedIrqHandler, CPU_LOCAL_IRQ_DOMAIN, CpuId, CpuMask, DeferredActivation, HwIrq,
    IrqAffinity, IrqContext, IrqDomainId, IrqError, IrqExecution, IrqHandle, IrqId, IrqNumber,
    IrqOrigin, IrqOutcome, IrqRequest, IrqReturn, IrqScope, IrqSource, IrqStatus, IrqTrigger,
    LEGACY_IRQ_DOMAIN, LOONGARCH_EIOINTC_DOMAIN, LOONGARCH_PCH_PIC_DOMAIN, PlatformIrqDispatch,
    RISCV_PLIC_DOMAIN, ShareMode, ThreadedRoute, TrapVector, X86_IOAPIC_DOMAIN, X86_LAPIC_DOMAIN,
    close_global_irq_target, cpu_online, disable_irq, dispatch_irq, enable_irq, free_irq,
    in_irq_context, init_boot_irqs, initialize_housekeeping_irqs, irq_status, is_cpu_online,
    legacy_irq, legacy_irq_raw, publish_threaded_irq, reopen_global_irq_target, request_irq,
    request_percpu_irq, request_shared_irq, resolve_irq_source, resolve_percpu_irq,
    run_on_cpu_sync, set_enable, set_run_on_cpu_sync, set_threaded_irq_wait, set_trigger,
    synchronize_irq, take_threaded_irq, try_legacy_irq,
};
#[cfg(feature = "ipi")]
pub use ax_plat::irq::{IpiTarget, send_ipi};
use ax_plat::irq::{handle, prepare_irq_context};
pub use cpu_local::CpuPin;

/// Returns the platform IRQ id used for inter-processor interrupts.
#[cfg(feature = "ipi")]
pub fn ipi_irq() -> IrqId {
    ax_plat::irq::ipi_irq()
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
        || prepare_irq_context(TrapVector(vector)),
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
    with_observed_irq_entry(prepare, dispatch, complete, || {})
}

fn with_observed_irq_entry<T>(
    prepare: impl FnOnce(),
    dispatch: impl FnOnce() -> T,
    complete: impl FnOnce(),
    after_preempt_release: impl FnOnce(),
) -> T {
    let mut irq_guard = ax_sync::IrqSaveGuard::new();
    prepare();
    let preempt_guard = irq_guard.disable_preempt_for_irq_return();
    ax_sync::hardirq_enter();
    let result = dispatch();
    ax_sync::hardirq_exit();

    finish_irq_entry(|| drop(preempt_guard), complete);
    after_preempt_release();
    drop(irq_guard);
    result
}

fn finish_irq_entry(release_preempt: impl FnOnce(), complete: impl FnOnce()) {
    complete();
    release_preempt(); // Explicit IRQ-return scheduling keeps local IRQs disabled.
}

/// Tests IRQ-action context for the explicitly pinned current CPU.
#[doc(hidden)]
#[inline(always)]
pub fn in_irq_context_pinned(pin: &CpuPin<'_>) -> bool {
    ax_plat::irq::in_irq_context_pinned(pin)
}

/// Installs the default ArceOS IRQ dispatcher into `ax-cpu`'s runtime hook.
///
/// This is intended for runtimes that dispatch traps through
/// [`ax_cpu::trap::dispatch_irq`] instead of relying on the `#[irq_handler]`
/// link-time override path.
pub fn init_common_irq_handler() {
    let _ = set_irq_handler(handle_trap_irq);
}

#[ax_percpu::def_percpu]
static INTERRUPTED_CONTEXT: Option<ax_cpu::trap::InterruptedContext> = None;

/// Returns the by-value snapshot for the current IRQ dispatch scope.
pub fn interrupted_context() -> Option<InterruptedContext> {
    let _irq = ax_sync::IrqSaveGuard::new();
    // SAFETY: IRQ exclusion prevents migration and concurrent local mutation.
    unsafe { crate::percpu::with_cpu_pin(|pin| INTERRUPTED_CONTEXT.with_current(pin, |v| *v)) }
        .ok()
        .flatten()
}

fn replace_interrupted_context(
    next: Option<ax_cpu::trap::InterruptedContext>,
) -> Option<ax_cpu::trap::InterruptedContext> {
    // SAFETY: only the IRQ-dispatch closure and its guard call this function;
    // both run with local interrupts disabled on the same CPU.
    unsafe {
        crate::percpu::with_cpu_pin(|pin| {
            crate::percpu::with_exclusive_cpu(pin, |exclusive| {
                INTERRUPTED_CONTEXT.with_current_mut(exclusive, |v| core::mem::replace(v, next))
            })
        })
    }
    .expect("IRQ dispatch requires an installed CPU area")
}

fn handle_trap_irq(
    vector: usize,
    origin: TrapOrigin,
    context: Option<ax_cpu::trap::InterruptedContext>,
) -> bool {
    struct Snapshot(Option<ax_cpu::trap::InterruptedContext>);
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
        || prepare_irq_context(TrapVector(vector)),
        || {
            let _snapshot = Snapshot(replace_interrupted_context(context));
            let handled = handle(TrapVector(vector), origin).is_some();
            ax_cpu::interrupt::restore_irq_level();
            handled
        },
    )
}

#[cfg(test)]
mod tests {
    extern crate std;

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
