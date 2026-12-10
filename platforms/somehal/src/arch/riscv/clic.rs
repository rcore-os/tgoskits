//! CLIC S-mode window access for the ESP32-S31 SoC family.
//!
//! The S-mode window exposes one pending and one enable byte per input; only
//! the mapped base is retained because the MMIO mapping lives for the boot
//! lifetime.

use core::sync::atomic::{AtomicUsize, Ordering};

/// Inputs are spaced four bytes apart in the CLIC register map.
const INPUTS: usize = 0x1000 / 4;

static BASE: AtomicUsize = AtomicUsize::new(0);

/// Maps the CLIC window described by the firmware FDT and switches the local
/// trap vector into CLIC mode.
pub(crate) fn init() {
    if BASE.load(Ordering::Relaxed) != 0 {
        return;
    }
    let Some(reg) = someboot::fdt_compatible_reg(&["riscv,clic"]) else {
        return;
    };
    match crate::common::ioremap(reg.start as u64, reg.len()) {
        Ok(mmio) => {
            BASE.store(mmio.as_ptr() as usize, Ordering::Relaxed);
            // SAFETY: the S-mode window is mapped and `trap_vector_base` is
            // 64-byte aligned by the assembler directive.
            unsafe { ax_cpu::boot::enable_clic_trap_mode() };
        }
        Err(err) => warn!("failed to map CLIC: {err:?}"),
    }
}

pub(crate) fn is_active() -> bool {
    BASE.load(Ordering::Relaxed) != 0
}

/// Clears the pending bit of `input` by writing zero to its pending byte.
pub(crate) fn ack(input: usize) {
    let base = BASE.load(Ordering::Relaxed);
    if base == 0 || input >= INPUTS {
        return;
    }
    // SAFETY: `base` maps at least `0x1000` bytes of the CLIC S-mode window.
    unsafe { core::ptr::write_volatile((base + 4 * input) as *mut u8, 0) }
}
