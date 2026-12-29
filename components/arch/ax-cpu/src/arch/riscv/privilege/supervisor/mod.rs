//! Supervisor (S-mode) privilege operations.
//!
//! This module owns the supervisor trap CSRs, status and interrupt-control
//! registers, and address-translation control state. The shared RISC-V
//! backend calls these operations instead of naming S-mode CSRs directly.

use core::arch::asm;

pub(crate) mod capability;

#[cfg(all(target_pointer_width = "64", feature = "uspace"))]
pub(crate) use riscv::register::sstatus::XLEN;
#[cfg(feature = "uspace")]
pub use riscv::register::sstatus::{SPP, Sstatus};
use riscv::{
    asm as riscv_asm,
    register::{satp, scause, stval, stvec},
};
pub use riscv::{
    interrupt::{
        Trap,
        supervisor::{Exception, Interrupt},
    },
    register::{
        satp::{Mode as SatpMode, Satp},
        sstatus::{self, FS},
    },
};

/// Snapshot of the trap cause captured from the supervisor cause CSR.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TrapCause {
    bits: usize,
    cause: Trap<usize, usize>,
}

impl TrapCause {
    /// Reads the cause CSR once so its raw and decoded views agree.
    pub(crate) fn read() -> Self {
        let raw = scause::read();
        Self {
            bits: raw.bits(),
            cause: raw.cause(),
        }
    }

    /// Returns the raw interrupt/exception cause encoding.
    pub(crate) fn bits(self) -> usize {
        self.bits
    }

    /// Returns the architectural cause number and kind.
    pub(crate) fn cause(self) -> Trap<usize, usize> {
        self.cause
    }

    /// Decodes the cause into the supervisor interrupt and exception sets.
    pub(crate) fn decoded(self) -> Option<Trap<Interrupt, Exception>> {
        self.cause.try_into::<Interrupt, Exception>().ok()
    }
}

/// Reads the trap cause snapshot from the current privilege CSR.
pub(crate) fn read_trap_cause() -> TrapCause {
    TrapCause::read()
}

/// Reads the supervisor trap value register.
pub(crate) fn read_trap_value() -> usize {
    stval::read()
}

/// Reads the full supervisor status register.
#[cfg(feature = "fp-simd")]
pub(crate) fn read_status() -> sstatus::Sstatus {
    sstatus::read()
}

/// Reads the floating-point status field of the supervisor status register.
#[cfg(feature = "fp-simd")]
pub(crate) fn read_fs() -> FS {
    sstatus::read().fs()
}

/// Updates the floating-point status field of the supervisor status register.
///
/// # Safety
/// The caller must own the current hart's floating-point state transition.
#[cfg(feature = "fp-simd")]
pub(crate) unsafe fn set_fs(fs: FS) {
    // SAFETY: the caller owns the floating-point state transition.
    unsafe { sstatus::set_fs(fs) };
}

/// Enables supervisor access to user memory.
#[cfg(feature = "uspace")]
pub(crate) fn enable_user_memory_access() {
    // SAFETY: boot initialization owns the hart and enables SUM for uspace.
    unsafe { sstatus::set_sum() };
}

/// Enables global interrupt delivery in the supervisor status register.
#[inline]
pub(crate) fn enable_irqs() {
    // SAFETY: the caller owns the hart's interrupt-enable boundary.
    unsafe { sstatus::set_sie() };
}

/// Disables global interrupt delivery in the supervisor status register.
#[inline]
pub(crate) fn disable_irqs() {
    // SAFETY: disabling interrupts cannot violate a critical section.
    unsafe { sstatus::clear_sie() };
}

/// Returns whether supervisor interrupt delivery is enabled.
#[inline]
pub(crate) fn irqs_enabled() -> bool {
    sstatus::read().sie()
}

/// Waits for an interrupt while delivery is enabled.
#[inline]
pub(crate) fn wait_for_irqs() {
    riscv_asm::wfi();
}

/// Waits with interrupts masked, then restores interrupt delivery.
#[inline]
pub(crate) fn wait_for_irqs_disabled() {
    debug_assert!(!irqs_enabled());
    riscv_asm::wfi();
    enable_irqs();
}

/// Halts the current hart with interrupts disabled.
#[inline]
pub(crate) fn halt() {
    disable_irqs();
    riscv_asm::wfi();
}

/// Installs a direct-mode supervisor trap vector.
pub(crate) fn install_trap_vector(address: usize) {
    let mut reg = stvec::read();
    reg.set_address(address);
    reg.set_trap_mode(stvec::TrapMode::Direct);
    // SAFETY: the caller owns the trap vector and supplies an aligned handler.
    unsafe { stvec::write(reg) };
}

/// Reads the supervisor scratch register.
#[inline]
pub(crate) fn read_scratch() -> usize {
    let value;
    // SAFETY: reading sscratch has no side effects.
    unsafe { asm!("csrr {}, sscratch", out(reg) value, options(nostack)) };
    value
}

/// Writes the supervisor scratch register.
///
/// # Safety
/// Trap entry must be excluded until the new scratch value matches the
/// installed entry convention.
#[inline]
pub(crate) unsafe fn write_scratch(value: usize) {
    // SAFETY: the caller owns the scratch binding.
    unsafe { asm!("csrw sscratch, {}", in(reg) value, options(nostack)) };
}

/// Reads the supervisor address-translation register.
pub(crate) fn read_satp() -> Satp {
    satp::read()
}

/// Writes the supervisor address-translation register.
///
/// # Safety
/// The caller must have masked local IRQs and own the root lifetime.
pub(crate) unsafe fn write_satp(mode: SatpMode, asid: usize, ppn: usize) {
    // SAFETY: the caller owns the translation installation.
    unsafe { satp::set(mode, asid, ppn) };
}

/// Invalidates every local supervisor translation.
#[inline]
pub(crate) fn flush_tlb_all() {
    riscv_asm::sfence_vma_all();
}

/// Invalidates local translations tagged with one ASID.
#[cfg(feature = "uspace")]
#[inline]
pub(crate) fn flush_tlb_asid(asid: u16) {
    // A literal x0 in rs1 means every address; rs2 selects one ASID.
    // SAFETY: SFENCE.VMA only invalidates local supervisor translations.
    unsafe {
        asm!(
            "sfence.vma x0, {asid}",
            asid = in(reg) usize::from(asid),
            options(nostack),
        );
    }
}

/// Invalidates local translations for one virtual address across all ASIDs.
#[inline]
pub(crate) fn flush_tlb_address(addr: usize) {
    // SAFETY: SFENCE.VMA only invalidates local supervisor translations.
    unsafe {
        asm!("sfence.vma {addr}, x0", addr = in(reg) addr, options(nostack));
    }
}

/// Enables a local supervisor interrupt source.
///
/// # Safety
/// The caller must have installed the source handler and own the critical
/// section that delivery may interrupt.
pub(crate) unsafe fn enable_source(source: Interrupt) {
    // SAFETY: the caller owns the source and its delivery contract.
    unsafe { riscv::interrupt::supervisor::enable_interrupt(source) };
}

/// Disables a local supervisor interrupt source.
pub(crate) fn disable_source(source: Interrupt) {
    riscv::interrupt::supervisor::disable_interrupt(source);
}

/// Returns whether the supervisor timer interrupt source is enabled.
pub(crate) fn timer_irq_enabled() -> bool {
    let sie: usize;
    // SAFETY: supervisor code may read its local interrupt-enable bank.
    unsafe {
        asm!("csrr {}, sie", out(reg) sie, options(nostack));
    }
    sie & (1 << 5) != 0
}

/// Changes supervisor timer interrupt delivery without changing global SIE.
///
/// # Safety
/// The caller must own the timer source and keep its handler installed while
/// delivery can be enabled.
pub(crate) unsafe fn set_timer_irq_enabled(enabled: bool) {
    // SAFETY: only the caller-owned supervisor timer source is modified.
    unsafe {
        if enabled {
            asm!("csrs sie, {}", in(reg) 1usize << 5, options(nostack));
        } else {
            asm!("csrc sie, {}", in(reg) 1usize << 5, options(nostack));
        }
    }
}
