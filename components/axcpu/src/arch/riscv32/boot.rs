//! RV32 machine-mode trap-vector installation and stack transfer.

/// Installs the runtime M-mode trap vector in direct mode.
pub fn init_trap() {
    // SAFETY: this is a valid direct-mode machine trap vector in the current image.
    unsafe { core::arch::asm!("csrw mtvec, {}", in(reg) boot_vector(), options(nostack)) }
}

/// Returns the runtime machine trap vector address.
pub fn boot_vector() -> usize {
    super::trap::trap_vector_base as *const () as usize
}

/// Installs the same vector before runtime handoff.
///
/// # Safety
/// The caller must execute in M-mode with a valid stack and interrupts masked.
pub unsafe fn install_boot_vector() {
    init_trap();
}

/// Transfers to an entry on a fresh aligned M-mode stack with one argument.
///
/// # Safety
/// The address, stack and argument must satisfy the destination contract.
#[unsafe(naked)]
pub unsafe extern "C" fn jump_to(
    _argument: usize,
    _stack: crate::VirtAddr,
    _entry: crate::VirtAddr,
) -> ! {
    core::arch::naked_asm!("andi sp, a1, -16", "jr a2");
}
