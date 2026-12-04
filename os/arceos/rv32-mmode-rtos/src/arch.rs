//! RISC-V 32-bit M-mode startup, trap vector, CSR helpers, and callee-saved context switch.

use core::arch::{asm, naked_asm};

/// M-mode interrupt bit in `mcause` on RV32.
pub const MCAUSE_INTERRUPT_BIT: u32 = 1 << 31;
/// Machine timer interrupt cause code (`MTI = 7`).
pub const MCAUSE_MACHINE_TIMER: u32 = MCAUSE_INTERRUPT_BIT | 7;

/// Callee-saved RV32 register context (`ra`, `sp`, `s0`-`s11`).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct TaskContext {
    pub ra: u32,
    pub sp: u32,
    pub s: [u32; 12],
}

/// Naked RV32 M-mode entry point: sets boot stack, zeros `.bss`, installs `mtvec`,
/// and transfers control to `rust_main`.
#[unsafe(naked)]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".text.init")]
pub unsafe extern "C" fn _start() -> ! {
    naked_asm!(
        "la sp, _boot_stack_top",
        "la t0, __bss_start",
        "la t1, __bss_end",
        "1:",
        "bgeu t0, t1, 2f",
        "sw zero, 0(t0)",
        "addi t0, t0, 4",
        "j 1b",
        "2:",
        "la t0, trap_vector",
        "csrw mtvec, t0",
        "call rust_main",
        "3:",
        "wfi",
        "j 3b",
    )
}

/// Direct M-mode trap vector saving all caller-saved registers, `mepc`, and `mstatus`.
///
/// Placed in `.text.trap` (64-byte aligned in the linker scripts) so `mtvec[1:0]`
/// is strictly `0` even when `riscv32imac` emits 16-bit compressed instructions.
#[unsafe(naked)]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".text.trap")]
pub unsafe extern "C" fn trap_vector() {
    naked_asm!(
        "addi sp, sp, -80",
        "sw ra,  0(sp)",
        "sw t0,  4(sp)",
        "sw t1,  8(sp)",
        "sw t2, 12(sp)",
        "sw t3, 16(sp)",
        "sw t4, 20(sp)",
        "sw t5, 24(sp)",
        "sw t6, 28(sp)",
        "sw a0, 32(sp)",
        "sw a1, 36(sp)",
        "sw a2, 40(sp)",
        "sw a3, 44(sp)",
        "sw a4, 48(sp)",
        "sw a5, 52(sp)",
        "sw a6, 56(sp)",
        "sw a7, 60(sp)",
        "csrr t0, mepc",
        "sw t0, 64(sp)",
        "csrr t1, mstatus",
        "sw t1, 68(sp)",
        "csrr a0, mcause",
        "mv a1, t0",
        "call rust_trap_handler",
        "lw t1, 68(sp)",
        "csrw mstatus, t1",
        "lw t0, 64(sp)",
        "csrw mepc, t0",
        "lw ra,  0(sp)",
        "lw t0,  4(sp)",
        "lw t1,  8(sp)",
        "lw t2, 12(sp)",
        "lw t3, 16(sp)",
        "lw t4, 20(sp)",
        "lw t5, 24(sp)",
        "lw t6, 28(sp)",
        "lw a0, 32(sp)",
        "lw a1, 36(sp)",
        "lw a2, 40(sp)",
        "lw a3, 44(sp)",
        "lw a4, 48(sp)",
        "lw a5, 52(sp)",
        "lw a6, 56(sp)",
        "lw a7, 60(sp)",
        "addi sp, sp, 80",
        "mret",
    )
}

/// Switches RV32 callee-saved register state from `old` to `new`.
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __rv32_switch_context(old: *mut TaskContext, new: *const TaskContext) {
    naked_asm!(
        "sw ra,   0(a0)",
        "sw sp,   4(a0)",
        "sw s0,   8(a0)",
        "sw s1,  12(a0)",
        "sw s2,  16(a0)",
        "sw s3,  20(a0)",
        "sw s4,  24(a0)",
        "sw s5,  28(a0)",
        "sw s6,  32(a0)",
        "sw s7,  36(a0)",
        "sw s8,  40(a0)",
        "sw s9,  44(a0)",
        "sw s10, 48(a0)",
        "sw s11, 52(a0)",
        "lw ra,   0(a1)",
        "lw sp,   4(a1)",
        "lw s0,   8(a1)",
        "lw s1,  12(a1)",
        "lw s2,  16(a1)",
        "lw s3,  20(a1)",
        "lw s4,  24(a1)",
        "lw s5,  28(a1)",
        "lw s6,  32(a1)",
        "lw s7,  36(a1)",
        "lw s8,  40(a1)",
        "lw s9,  44(a1)",
        "lw s10, 48(a1)",
        "lw s11, 52(a1)",
        "ret",
    )
}

/// Disables global M-mode interrupts (`mstatus.MIE`) and returns previous `mstatus`.
///
/// Intentionally omits `nomem` so the compiler treats IRQ masking as a memory barrier.
#[inline(always)]
pub fn irq_save_disable() -> u32 {
    let prev: u32;
    // SAFETY: Reading and clearing `mstatus.MIE` (bit 3) is valid in M-mode.
    unsafe {
        asm!("csrrci {0}, mstatus, 0x8", out(reg) prev, options(nostack));
    }
    prev
}

/// Restores `mstatus.MIE` from a prior [`irq_save_disable`] snapshot.
#[inline(always)]
pub fn irq_restore(prev_mstatus: u32) {
    if (prev_mstatus & 0x8) != 0 {
        irq_enable();
    }
}

/// Enables global M-mode interrupts (`mstatus.MIE = 1`).
///
/// Intentionally omits `nomem` so ISR-visible state changes are not hoisted across it.
#[inline(always)]
pub fn irq_enable() {
    // SAFETY: Setting `mstatus.MIE` (bit 3) is valid in M-mode.
    unsafe {
        asm!("csrsi mstatus, 0x8", options(nostack));
    }
}

/// Enables the Machine Timer Interrupt (`mie.MTIE = 1 << 7`).
#[inline(always)]
pub fn enable_machine_timer_irq() {
    let bit: u32 = 1 << 7;
    // SAFETY: Setting `mie.MTIE` is valid in M-mode.
    unsafe {
        asm!("csrs mie, {0}", in(reg) bit, options(nomem, nostack));
    }
}

/// Reads the 64-bit hardware `mcycle` counter safely on 32-bit RISC-V.
#[inline(always)]
pub fn read_mcycle() -> u64 {
    // SAFETY: `mcycle` and `mcycleh` are standard M-mode CSRs on RV32.
    unsafe {
        loop {
            let hi1: u32;
            let lo: u32;
            let hi2: u32;
            asm!("csrr {0}, mcycleh", out(reg) hi1, options(nomem, nostack));
            asm!("csrr {0}, mcycle", out(reg) lo, options(nomem, nostack));
            asm!("csrr {0}, mcycleh", out(reg) hi2, options(nomem, nostack));
            if hi1 == hi2 {
                return (u64::from(hi1) << 32) | u64::from(lo);
            }
        }
    }
}

/// Reads `mtvec` CSR.
#[inline(always)]
pub fn read_mtvec() -> u32 {
    let v: u32;
    // SAFETY: Reading `mtvec` is valid in M-mode.
    unsafe {
        asm!("csrr {0}, mtvec", out(reg) v, options(nomem, nostack));
    }
    v
}

/// Reads `mstatus` CSR.
#[inline(always)]
pub fn read_mstatus() -> u32 {
    let v: u32;
    // SAFETY: Reading `mstatus` is valid in M-mode.
    unsafe {
        asm!("csrr {0}, mstatus", out(reg) v, options(nomem, nostack));
    }
    v
}

/// Reads `mie` CSR.
#[inline(always)]
pub fn read_mie() -> u32 {
    let v: u32;
    // SAFETY: Reading `mie` is valid in M-mode.
    unsafe {
        asm!("csrr {0}, mie", out(reg) v, options(nomem, nostack));
    }
    v
}

/// Executes `wfi` to sleep until the next machine interrupt.
///
/// Intentionally omits `nomem` so state updated by the waking ISR is reloaded.
#[inline(always)]
pub fn wfi() {
    // SAFETY: `wfi` is valid in M-mode.
    unsafe {
        asm!("wfi", options(nostack));
    }
}
