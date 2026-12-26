//! RISC-V EFI preparation before entering the shared SNP control plane.

use core::arch::asm;

// Native RISC-V requires RNG and returns when identity cannot be established.
pub(in crate::loader) const ALLOW_IDENTITY_COUNTER_FALLBACK: bool = false;
pub(in crate::loader) const RETRY_IDENTITY_FAILURE: bool = false;

/// Publishes the copied image to the RISC-V boot hart's instruction stream.
pub(in crate::loader) fn flush_instruction_cache() {
    // SAFETY: this boot hart copied the executable bytes into its uniquely
    // reserved image and enters the new code on the same hart.
    unsafe {
        core::arch::asm!("fence.i", options(nostack));
    }
}

pub(in crate::loader) fn clock_ticks() -> u64 {
    let ticks;
    // SAFETY: the RISC-V UEFI platform exposes the time counter to its S-mode
    // boot image. Reading it does not modify firmware or memory state.
    unsafe { asm!("rdtime {}", out(reg) ticks, options(nomem, nostack, preserves_flags)) };
    ticks
}
