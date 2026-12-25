//! RV32 machine-mode local interrupt operations.

pub use super::asm::{
    disable_irqs, enable_irqs, halt, irqs_enabled, wait_for_irqs, wait_for_irqs_disabled,
};

/// Restores the interrupted CLIC interrupt level before a handler may schedule.
///
/// ESP32-P4 keeps the current CLIC interrupt level active until `mret`. The
/// IRQ handler runs with local interrupts disabled, but IRQ-return scheduling
/// may switch tasks before the final `mret` of the trap vector. Perform a
/// synthetic M-mode `mret` with MPP=M and MPIE=0 to restore the interrupted
/// level, then restore the original CSRs and continue the handler.
///
/// # Safety
/// Only call from the M-mode interrupt dispatch path while hardware interrupts
/// are masked and the trap CSRs still hold the interrupted context.
#[cfg(feature = "esp32p4-clic")]
#[unsafe(naked)]
pub unsafe extern "C" fn restore_clic_irq_level() {
    core::arch::naked_asm!(
        "csrr t0, mcause",
        "csrr t1, mepc",
        "csrrci t2, mstatus, 8",
        "li t3, 0x80000000",
        "srli t4, t0, 16",
        "andi t4, t4, 0xff",
        "slli t4, t4, 16",
        "or t4, t4, t3",
        "li t3, 0x3f",
        "or t4, t4, t3",
        "li t3, 0x30000000",
        "or t4, t4, t3",
        "csrw mcause, t4",
        "lla t3, 1f",
        "csrw mepc, t3",
        "mret",
        "1:",
        "csrw mcause, t0",
        "csrw mepc, t1",
        "csrw mstatus, t2",
        "ret",
    );
}

#[cfg(feature = "esp32p4-clic")]
const P4_CLIC_CFG: usize = 0x2080_0000;
#[cfg(feature = "esp32p4-clic")]
const P4_CLIC_INT_BASE: usize = 0x2080_1000;
#[cfg(feature = "esp32p4-clic")]
const P4_CLIC_MNLBITS: u32 = 3;
#[cfg(feature = "esp32p4-clic")]
const P4_CLIC_EXT_BASE: usize = 16;
#[cfg(feature = "esp32p4-clic")]
const P4_CLIC_TOTAL_LINES: usize = 48;

#[cfg(feature = "esp32p4-clic")]
fn encode_clic_level(level: u8) -> u8 {
    let clamped = level.min(7);
    if clamped == 0 {
        0
    } else {
        (clamped << (8 - P4_CLIC_MNLBITS as u8)) | ((1 << (8 - P4_CLIC_MNLBITS as u8)) - 1)
    }
}

/// Returns the active machine interrupt level (`mintstatus.mil`) on ESP32-P4 CLIC v3+.
#[cfg(feature = "esp32p4-clic")]
pub fn clic_mintstatus_mil() -> u8 {
    let raw: usize;
    // SAFETY: CSR 0xFB1 is the read-only CLIC mintstatus register on ESP32-P4 rev >= 3.
    unsafe { core::arch::asm!("csrr {}, 0xfb1", out(reg) raw, options(nomem, nostack)) }
    let encoded = (raw >> 24) as u8;
    encoded >> (8 - P4_CLIC_MNLBITS as u8)
}

/// Sets the machine interrupt-level threshold (`mintthresh`, CSR 0x347).
#[cfg(feature = "esp32p4-clic")]
pub fn clic_set_mintthresh(level: u8) {
    let encoded = usize::from(encode_clic_level(level));
    // SAFETY: CSR 0x347 is the CLIC mintthresh register on ESP32-P4 rev >= 3.
    unsafe {
        core::arch::asm!("csrw 0x347, {}", in(reg) encoded, options(nostack));
    }
}

/// Configures an external ESP32-P4 CLIC line (`16..48`) with `level` (`1..=7`),
/// trigger mode, and enable state.
///
/// # Safety
/// The caller must own the target CLIC line and have installed a trap handler.
#[cfg(feature = "esp32p4-clic")]
pub unsafe fn clic_configure_ext_irq(line: usize, level: u8, edge: bool, enabled: bool) {
    assert!(
        (P4_CLIC_EXT_BASE..P4_CLIC_TOTAL_LINES).contains(&line),
        "invalid ESP32-P4 CLIC external line {line}"
    );
    let ctl = P4_CLIC_INT_BASE + line * 4;
    let attr = 0xc0u8 | if edge { 0x02 } else { 0x00 };
    // SAFETY: CLIC control registers are identity-mapped in machine mode.
    unsafe {
        let cfg = core::ptr::read_volatile(P4_CLIC_CFG as *const u32);
        core::ptr::write_volatile(P4_CLIC_CFG as *mut u32, (cfg & !0xf) | P4_CLIC_MNLBITS);
        core::ptr::write_volatile((ctl + 1) as *mut u8, 0);
        core::ptr::write_volatile(ctl as *mut u8, 0);
        core::ptr::write_volatile((ctl + 2) as *mut u8, attr);
        core::ptr::write_volatile((ctl + 3) as *mut u8, encode_clic_level(level));
        core::ptr::write_volatile((ctl + 1) as *mut u8, u8::from(enabled));
    }
}

/// Enables or masks an external ESP32-P4 CLIC line (`16..48`).
///
/// # Safety
/// The caller must own the target CLIC line and have configured its handler.
#[cfg(feature = "esp32p4-clic")]
pub unsafe fn clic_set_ext_irq_enabled(line: usize, enabled: bool) {
    assert!(
        (P4_CLIC_EXT_BASE..P4_CLIC_TOTAL_LINES).contains(&line),
        "invalid ESP32-P4 CLIC external line {line}"
    );
    let ctl = P4_CLIC_INT_BASE + line * 4;
    // SAFETY: CLIC interrupt-enable byte is identity-mapped in machine mode.
    unsafe {
        core::ptr::write_volatile((ctl + 1) as *mut u8, u8::from(enabled));
    }
}

/// Clears the pending latch for an edge-triggered ESP32-P4 CLIC line (`16..48`).
///
/// # Safety
/// The caller must own the target CLIC line.
#[cfg(feature = "esp32p4-clic")]
pub unsafe fn clic_clear_ext_pending(line: usize) {
    assert!(
        (P4_CLIC_EXT_BASE..P4_CLIC_TOTAL_LINES).contains(&line),
        "invalid ESP32-P4 CLIC external line {line}"
    );
    let ctl = P4_CLIC_INT_BASE + line * 4;
    // SAFETY: CLIC interrupt-pending byte is identity-mapped in machine mode.
    unsafe {
        core::ptr::write_volatile(ctl as *mut u8, 0);
    }
}
