//! IRQ state bridge for Linux-shaped DRM spin-lock entry points.

use ax_task::runtime::{cpu::LocalIrqState, task_runtime};

pub(super) use ax_hal::cpu::interrupt::{disable_irqs as irq_disable, enable_irqs as irq_enable};

pub(super) fn irq_save_disable() -> core::ffi::c_ulong {
    task_runtime::local_irq_save_and_disable().into_raw() as core::ffi::c_ulong
}

/// Restore a raw state produced by `irq_save_disable` on the current CPU.
///
/// # Safety
/// `flags` must come from the matching save operation on this CPU.
pub(super) unsafe fn irq_restore(flags: core::ffi::c_ulong) {
    // SAFETY: the caller preserves the matching CPU-local IRQ scope.
    unsafe { task_runtime::local_irq_restore(LocalIrqState::from_raw(flags as usize)) };
}
