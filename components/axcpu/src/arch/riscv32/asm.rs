//! RV32 machine-mode primitives.

use core::arch::asm;

#[cfg(kernel_tls)]
use crate::KernelTlsBase;

/// Enables machine interrupts on the calling hart.
#[inline]
pub fn enable_irqs() {
    // SAFETY: The kernel executes in M-mode and owns mstatus.MIE.
    unsafe { asm!("csrsi mstatus, 8", options(nostack)) };
}

/// Masks machine interrupts on the calling hart.
#[inline]
pub fn disable_irqs() {
    // SAFETY: The kernel executes in M-mode and owns mstatus.MIE.
    unsafe { asm!("csrci mstatus, 8", options(nostack)) };
}

/// Reports whether machine interrupts are globally enabled.
#[inline]
pub fn irqs_enabled() -> bool {
    let status: usize;
    // SAFETY: Read the current hart's machine status without changing it.
    unsafe { asm!("csrr {}, mstatus", out(reg) status, options(nomem, nostack)) };
    status & 8 != 0
}

/// Waits for a pending interrupt.
pub fn wait_for_irqs() {
    // SAFETY: WFI is available to M-mode and does not access Rust memory.
    unsafe { asm!("wfi", options(nostack)) };
}

/// Sleeps with MIE masked, then permits delivery of the pending interrupt.
pub fn wait_for_irqs_disabled() {
    debug_assert!(!irqs_enabled());
    wait_for_irqs();
    enable_irqs();
}

/// Parks the current hart with interrupts masked.
pub fn halt() -> ! {
    disable_irqs();
    loop {
        wait_for_irqs();
    }
}

/// Synchronizes instruction fetch with prior stores to executable SRAM.
pub fn flush_icache_all() {
    // SAFETY: Only the calling hart's instruction stream is affected.
    unsafe { asm!("fence.i", options(nostack)) };
}

/// Reads the kernel TLS register.
#[cfg(kernel_tls)]
pub fn read_thread_pointer() -> KernelTlsBase {
    KernelTlsBase::new(super::registers::read_tp())
}

/// Writes the current task's kernel thread pointer (`tp`).
///
/// The value is task-owned kernel TLS. CPU-local state is anchored by
/// `mscratch` and must not be installed through this API.
///
/// # Safety
///
/// The caller must ensure that `tls_base` belongs to the execution context
/// currently being installed and remains valid while that context can run.
#[inline]
#[cfg(kernel_tls)]
pub unsafe fn write_thread_pointer(tls_base: KernelTlsBase) {
    // SAFETY: this TLS boundary owns the raw register transition.
    unsafe { super::registers::write_tp(tls_base.as_usize()) }
}
