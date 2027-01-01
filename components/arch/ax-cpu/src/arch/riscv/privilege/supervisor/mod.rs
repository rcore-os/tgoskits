//! Supervisor (S-mode) privilege operations.
//!
//! This module owns the supervisor trap CSRs, status and interrupt-control
//! registers, and address-translation control state. The shared RISC-V
//! backend calls these operations instead of naming S-mode CSRs directly.

use core::arch::asm;

pub(crate) mod capability;

#[cfg(all(target_pointer_width = "64", feature = "uspace"))]
pub(crate) use riscv::register::sstatus::XLEN;
use riscv::{
    asm as riscv_asm,
    register::{satp, scause, sstatus::SPP, stval, stvec},
};
pub use riscv::{
    interrupt::{
        Trap,
        supervisor::{Exception, Interrupt},
    },
    register::{
        satp::{Mode as SatpMode, Satp},
        sstatus::{self, FS, Sstatus},
    },
};

/// Returns the empty saved status image used by a fresh trap frame.
pub(crate) fn default_status() -> Sstatus {
    Sstatus::from_bits(0)
}

/// Returns the privilege domain saved in a trap-return status word.
pub(crate) fn trap_origin(status: &Sstatus) -> crate::TrapOrigin {
    match status.spp() {
        SPP::Supervisor => crate::TrapOrigin::Kernel,
        SPP::User => crate::TrapOrigin::User,
    }
}

/// Preserves trap-return privilege when a probe rewrites the saved registers.
pub(crate) fn preserve_trap_return_privilege(updated: &mut Sstatus, original: &Sstatus) {
    updated.set_spp(original.spp());
}

/// Returns whether the interrupted context had interrupts enabled on entry.
///
/// Supervisor trap entry saves the previous interrupt-enable state in SPIE;
/// trap return copies it back to SIE.
pub(crate) fn interrupted_irqs_enabled(status: &Sstatus) -> bool {
    status.spie()
}

/// Copies the live floating-point status into a saved trap-return status.
#[cfg(feature = "fp-simd")]
pub(crate) fn sync_live_fs(status: &mut Sstatus) {
    status.set_fs(sstatus::read().fs());
}

/// Updates raw status bits for features whose WARL fields bypass setters.
#[cfg(feature = "uspace")]
pub(crate) fn update_status_bits(status: &mut Sstatus, bits: usize, clear: bool) {
    let raw = status as *mut Sstatus as *mut usize;
    // SAFETY: `Sstatus` is a transparent wrapper over the status word.
    unsafe {
        if clear {
            *raw &= !bits;
        } else {
            *raw |= bits;
        }
    }
}

/// Builds the saved status image that enters user space.
#[cfg(feature = "uspace")]
pub(crate) fn initial_user_status() -> Sstatus {
    let mut status = default_status();
    // RV64 user code must not depend on a hart's WARL choice for UXL=0.
    #[cfg(target_pointer_width = "64")]
    status.set_uxl(XLEN::XLEN64);
    status.set_spie(true); // enable interrupts
    status.set_sum(true); // enable user memory access in supervisor mode
    #[cfg(feature = "fp-simd")]
    status.set_fs(FS::Initial); // set the FPU to initial state
    status
}

/// Normalizes a cloned user context for its return to user mode.
#[cfg(feature = "uspace")]
pub(crate) fn prepare_cloned_user_return_status(status: &mut Sstatus) {
    #[cfg(target_pointer_width = "64")]
    status.set_uxl(XLEN::XLEN64);
    status.set_sie(false);
    status.set_spie(true);
    status.set_sum(true);
    #[cfg(feature = "fp-simd")]
    if matches!(status.fs(), FS::Off) {
        status.set_fs(FS::Initial);
    }
}

/// Returns whether the status image is a valid interruptible user return.
#[cfg(feature = "uspace")]
pub(crate) fn is_interruptible_user_return(status: &Sstatus) -> bool {
    #[cfg(target_pointer_width = "64")]
    if !matches!(status.try_uxl(), Ok(XLEN::XLEN64)) {
        return false;
    }
    matches!(status.spp(), SPP::User) && !status.sie() && status.spie()
}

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
