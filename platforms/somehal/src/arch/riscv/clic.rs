//! CLIC S-mode window discovery for the ESP32-S31 SoC family.
//!
//! The CLIC register block belongs to the CPU trap interface owned by
//! `ax_cpu`; this module finds the per-input window described by the firmware
//! or embedded FDT, hands it over, and configures the ESP32-S31 board inputs.

use core::sync::atomic::{AtomicUsize, Ordering};

/// Offset of the S-mode per-input window inside the CLIC register block.
const CLIC_PER_INPUT_OFFSET: usize = 0x1000;
/// Size of one hart's S-mode per-input window.
const CLIC_PER_INPUT_WINDOW: usize = 0x1000;

const CLIC_INPUT_STRIDE: usize = 4;
const CLIC_IP: usize = 0;
const CLIC_IE: usize = 1;
const CLIC_ATTR: usize = 2;
const CLIC_CTL: usize = 3;
const CLIC_ATTR_MODE_S_LEVEL: u8 = 0x40;
const CLIC_ATTR_MODE_S_EDGE: u8 = 0x42;
const CLIC_CTL_MAX: u8 = 0xff;
/// External input without an interrupt-matrix source; software sets its IP.
/// Local input 1 accepts IP writes but does not arbitrate on this revision.
const CLIC_IPI_INPUT: usize = 16;
const CLIC_EXT_MIN: usize = 16;
const CLIC_EXT_MAX: usize = 48;

/// ESP32-S31 interrupt matrix: one block per hart, routed source per word.
const S31_INTMATRIX_BASE: usize = 0x2058_5000;
const S31_INTMATRIX_STRIDE: usize = 0x800;
const S31_INTMATRIX_MAP_MASK: u32 = 0x3f;
const S31_INTMATRIX_PASS_LEVEL_MASK: u32 = 0x300;
const S31_INTMATRIX_PASS_LEVEL_S: u32 = 1 << 8;
const S31_UART0_SOURCE: usize = 9;
const S31_UART0_INPUT: usize = 32;
/// ESP-Hosted shared-memory doorbell from hart 0: matrix source 67, CLIC input 35.
const S31_HOSTED_SOURCE: usize = 67;
const S31_HOSTED_INPUT: usize = 35;
const _: () = assert!(S31_HOSTED_SOURCE < S31_INTMATRIX_STRIDE / core::mem::size_of::<u32>());
const _: () = assert!(S31_HOSTED_INPUT >= CLIC_EXT_MIN && S31_HOSTED_INPUT < CLIC_EXT_MAX);

static S_BASE: AtomicUsize = AtomicUsize::new(0);

fn per_input_window() -> Option<core::ops::Range<usize>> {
    if let Some(reg) = someboot::fdt_compatible_named_reg(&["esp,esp32s31-clic"], "clic") {
        let start = reg.start.checked_add(CLIC_PER_INPUT_OFFSET)?;
        let end = start.checked_add(CLIC_PER_INPUT_WINDOW)?;
        return (end <= reg.end).then_some(start..end);
    }
    someboot::fdt_compatible_reg(&["riscv,clic"])
}

/// Maps the CLIC window and switches the local trap vector into CLIC mode.
///
/// someboot marks the hart CLIC-only before handing off so trap decoding and
/// IRQ control avoid `sie`/`sip`; that flag does not mean the window is mapped.
/// Only a completed [`ax_cpu::boot::init_clic`] makes the window ready.
pub(crate) fn init() {
    if ax_cpu::boot::clic_initialized() {
        return;
    }
    let Some(reg) = per_input_window() else {
        return;
    };
    match crate::common::ioremap(reg.start as u64, reg.len()) {
        Ok(mmio) => {
            let base = mmio.as_ptr() as usize;
            S_BASE.store(base, Ordering::Release);
            // SAFETY: the mapped range covers the whole CLIC S-mode per-input
            // window and the trap vector is 64-byte aligned.
            unsafe { ax_cpu::boot::init_clic(base) };
            configure_s31_inputs();
        }
        Err(err) => warn!("failed to map CLIC: {err:?}"),
    }
}

fn is_esp32s31() -> bool {
    rdrive::with_fdt(|fdt| {
        fdt.node(fdt.root_id())
            .is_some_and(|node| node.compatibles().any(|name| name == "espressif,esp32s31"))
    })
    .unwrap_or(false)
}

/// Configures the S-mode external inputs used by the board: input 16 as the
/// software self-IPI and input 32 for UART0 receive.
fn configure_s31_inputs() {
    if !is_esp32s31() {
        return;
    }
    let hart = someboot::smp::cpu_idx_to_id(0).unwrap_or(1);
    let addr = S31_INTMATRIX_BASE + hart * S31_INTMATRIX_STRIDE;
    match crate::common::ioremap(addr as u64, S31_INTMATRIX_STRIDE) {
        Ok(mmio) => {
            route_s31_source(mmio.as_ptr(), S31_UART0_SOURCE, S31_UART0_INPUT);
            route_s31_source(mmio.as_ptr(), S31_HOSTED_SOURCE, S31_HOSTED_INPUT);
        }
        Err(err) => warn!("failed to map ESP32-S31 interrupt matrix: {err:?}"),
    }

    let base = S_BASE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    // SAFETY: `base` maps the S-mode per-input window; all inputs are
    // external inputs inside the mapped range.
    unsafe {
        let ipi = base + CLIC_IPI_INPUT * CLIC_INPUT_STRIDE;
        core::ptr::write_volatile((ipi + CLIC_IP) as *mut u8, 0);
        core::ptr::write_volatile((ipi + CLIC_ATTR) as *mut u8, CLIC_ATTR_MODE_S_EDGE);
        core::ptr::write_volatile((ipi + CLIC_CTL) as *mut u8, CLIC_CTL_MAX);
        core::ptr::write_volatile((ipi + CLIC_IE) as *mut u8, 1);

        configure_s31_input(base, S31_UART0_INPUT);
        configure_s31_input(base, S31_HOSTED_INPUT);
    }
}

fn route_s31_source(matrix: *mut u8, source: usize, input: usize) {
    // SAFETY: `matrix` maps the hart's 0x800-byte interrupt matrix and both
    // source words are inside it.
    unsafe {
        let reg = matrix.add(source * core::mem::size_of::<u32>()) as *mut u32;
        let value = core::ptr::read_volatile(reg);
        let value = (value & !(S31_INTMATRIX_MAP_MASK | S31_INTMATRIX_PASS_LEVEL_MASK))
            | (input as u32 & S31_INTMATRIX_MAP_MASK)
            | S31_INTMATRIX_PASS_LEVEL_S;
        core::ptr::write_volatile(reg, value);
    }
}

fn configure_s31_input(base: usize, input: usize) {
    // SAFETY: `base` maps the S-mode per-input window and `input` is inside
    // the supported external range.
    unsafe {
        let reg = base + input * CLIC_INPUT_STRIDE;
        core::ptr::write_volatile((reg + CLIC_IP) as *mut u8, 0);
        core::ptr::write_volatile((reg + CLIC_ATTR) as *mut u8, CLIC_ATTR_MODE_S_LEVEL);
        core::ptr::write_volatile((reg + CLIC_CTL) as *mut u8, CLIC_CTL_MAX);
        core::ptr::write_volatile((reg + CLIC_IE) as *mut u8, 0);
    }
}

pub(crate) fn is_active() -> bool {
    ax_cpu::boot::clic_active()
}

/// Clears the pending bit of one CLIC input.
pub(crate) fn ack(input: usize) {
    ax_cpu::boot::clic_ack(input)
}

/// Raises the local software interrupt edge on CLIC input 16.
pub(crate) fn raise_ipi() -> Result<(), crate::irq::IrqError> {
    let base = S_BASE.load(Ordering::Acquire);
    if base == 0 {
        return Err(crate::irq::IrqError::Controller);
    }
    // SAFETY: `base` maps the S-mode per-input window; input 16 has no
    // matrix source and is programmed for software-set edge pending.
    unsafe {
        core::ptr::write_volatile(
            (base + CLIC_IPI_INPUT * CLIC_INPUT_STRIDE + CLIC_IP) as *mut u8,
            1,
        );
    }
    Ok(())
}
