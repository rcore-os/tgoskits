//! CLIC S-mode window discovery for the ESP32-S31 SoC family.
//!
//! The CLIC register block belongs to the CPU trap interface owned by
//! `ax_cpu`; this module only finds the window described by the firmware or
//! embedded FDT and hands it over.

/// Maps the CLIC window and switches the local trap vector into CLIC mode.
///
/// someboot marks the hart CLIC-only before handing off so trap decoding and
/// IRQ control avoid `sie`/`sip`; that flag does not mean the window is mapped.
/// Only a completed [`ax_cpu::boot::init_clic`] makes the window ready.
pub(crate) fn init() {
    if ax_cpu::boot::clic_initialized() {
        return;
    }
    let Some(reg) = someboot::fdt_compatible_reg(&["riscv,clic", "esp,esp32s31-clic"]) else {
        return;
    };
    match crate::common::ioremap(reg.start as u64, reg.len()) {
        Ok(mmio) => {
            // SAFETY: the mapped range covers the whole CLIC S-mode per-input
            // window and the trap vector is 64-byte aligned.
            unsafe { ax_cpu::boot::init_clic(mmio.as_ptr() as usize) }
        }
        Err(err) => warn!("failed to map CLIC: {err:?}"),
    }
}

pub(crate) fn is_active() -> bool {
    ax_cpu::boot::clic_active()
}

/// Clears the pending bit of one CLIC input.
pub(crate) fn ack(input: usize) {
    ax_cpu::boot::clic_ack(input)
}
