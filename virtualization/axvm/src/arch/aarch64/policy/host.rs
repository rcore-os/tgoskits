//! Host IRQ exclusion around VGIC and CPU machine-state transfer.

use core::marker::PhantomData;

/// Retains the previous IRQ mask through one non-blocking pinned host scope.
#[must_use = "dropping this guard restores the previous IRQ mask"]
pub struct ArmHostIrqGuard {
    restore_unmasked: bool,
    _not_send_sync: PhantomData<*mut ()>,
}

impl ArmHostIrqGuard {
    /// Borrows the actual scheduler pin and the IRQ mask for one guest run.
    pub(in crate::arch::aarch64) fn with_cpu<T>(
        operation: impl FnOnce(&Self, &arm_vgic::LocalCpuContext<'_>) -> axvm_types::VmBackendResult<T>,
    ) -> axvm_types::VmBackendResult<T> {
        let _preempt = ax_std::os::arceos::guard::PreemptGuard::new();
        let irq = Self::mask();
        // SAFETY: the preemption and IRQ guards remain live across the
        // callback and no other context can access this CPU's VGIC bank.
        unsafe {
            ax_std::os::arceos::percpu::with_cpu_pin(|pin| {
                let scope = (&irq, pin);
                let cpu = arm_vgic::LocalCpuContext::from_pinned_irq_scope(
                    pin.area().cpu_index().as_usize(),
                    &scope,
                );
                operation(&irq, &cpu)
            })
        }
        .map_err(|_| axvm_types::VmBackendError::InvalidState)?
    }

    /// Masks local IRQs. The enclosing vCPU scope retains CPU pinning.
    fn mask() -> Self {
        let restore_unmasked = ax_cpu::interrupt::irqs_enabled();
        ax_cpu::interrupt::disable_irqs();
        Self {
            restore_unmasked,
            _not_send_sync: PhantomData,
        }
    }
}

impl Drop for ArmHostIrqGuard {
    fn drop(&mut self) {
        if self.restore_unmasked {
            ax_cpu::interrupt::enable_irqs();
        }
    }
}
