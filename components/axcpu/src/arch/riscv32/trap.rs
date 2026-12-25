//! RV32 M-mode trap frame and direct vector.

use super::context::TrapFrame;
use crate::TrapOrigin;

/// Borrowed view of one machine-origin trap frame on the current stack.
pub struct KernelTrapFrame<'a> {
    frame: &'a mut TrapFrame,
    _not_send: core::marker::PhantomData<*mut ()>,
}

impl KernelTrapFrame<'_> {
    /// Returns the interrupted domain.
    pub const fn origin(&self) -> TrapOrigin {
        TrapOrigin::Kernel
    }
    /// Copies the saved machine register image.
    pub const fn snapshot(&self) -> TrapFrame {
        *self.frame
    }
    /// Replaces general registers while keeping machine return CSRs owned by the vector.
    pub fn apply_registers(&mut self, updated: &TrapFrame) {
        self.frame.regs = updated.regs;
        self.frame.regs.x[0] = 0;
    }
    /// Returns the saved machine exception address.
    pub const fn ip(&self) -> usize {
        self.frame.mepc
    }
    /// Changes the address restored into MEPC.
    pub const fn set_ip(&mut self, ip: usize) {
        self.frame.mepc = ip;
    }
}

impl core::fmt::Debug for KernelTrapFrame<'_> {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.snapshot().fmt(formatter)
    }
}

// Every slot is one RV32 word. A 144-byte frame preserves the 16-byte ABI
// stack alignment before calling Rust. MRET restores the saved M-mode status
// including MPIE and MPP; the handler never enables MIE while the frame lives.
core::arch::global_asm!(
    ".balign 64",
    ".global trap_vector_base",
    "trap_vector_base:",
    "addi sp, sp, -144",
    "sw t0, 20(sp)",
    "addi t0, sp, 144",
    "sw t0, 8(sp)",
    "sw zero, 0(sp)",
    "sw ra, 4(sp)",
    "sw gp, 12(sp)",
    "sw tp, 16(sp)",
    "sw t1, 24(sp)",
    "sw t2, 28(sp)",
    "sw s0, 32(sp)",
    "sw s1, 36(sp)",
    "sw a0, 40(sp)",
    "sw a1, 44(sp)",
    "sw a2, 48(sp)",
    "sw a3, 52(sp)",
    "sw a4, 56(sp)",
    "sw a5, 60(sp)",
    "sw a6, 64(sp)",
    "sw a7, 68(sp)",
    "sw s2, 72(sp)",
    "sw s3, 76(sp)",
    "sw s4, 80(sp)",
    "sw s5, 84(sp)",
    "sw s6, 88(sp)",
    "sw s7, 92(sp)",
    "sw s8, 96(sp)",
    "sw s9, 100(sp)",
    "sw s10, 104(sp)",
    "sw s11, 108(sp)",
    "sw t3, 112(sp)",
    "sw t4, 116(sp)",
    "sw t5, 120(sp)",
    "sw t6, 124(sp)",
    "csrr t0, mepc",
    "sw t0, 128(sp)",
    "csrr t0, mstatus",
    "sw t0, 132(sp)",
    "csrr t0, mcause",
    "sw t0, 136(sp)",
    "csrr t0, mtval",
    "sw t0, 140(sp)",
    "mv a0, sp",
    "call rv32_mmode_trap_handler",
    "lw t0, 128(sp)",
    "csrw mepc, t0",
    "lw t0, 132(sp)",
    "csrw mstatus, t0",
    // Rebuild MPP/MPIE in mcause from the restored status. On ESP32-P4 the
    // CLIC encodes the trap return privilege and interrupt-enable state in
    // mcause, and mret consumes them from mcause. On standard RISC-V this
    // write is harmless because mret only consumes mstatus.
    "lw t1, 136(sp)",
    "li t2, 0x80000000",
    "li t3, 0x3f",
    "or t2, t2, t3",
    "li t3, 0x00ff0000",
    "or t2, t2, t3",
    "and t1, t1, t2",
    "li t2, 0x1800",
    "and t3, t0, t2",
    "slli t3, t3, 17",
    "or t1, t1, t3",
    "li t2, 0x80",
    "and t3, t0, t2",
    "slli t3, t3, 20",
    "or t1, t1, t3",
    "csrw mcause, t1",
    "lw ra, 4(sp)",
    "lw gp, 12(sp)",
    "lw tp, 16(sp)",
    "lw t1, 24(sp)",
    "lw t2, 28(sp)",
    "lw s0, 32(sp)",
    "lw s1, 36(sp)",
    "lw a0, 40(sp)",
    "lw a1, 44(sp)",
    "lw a2, 48(sp)",
    "lw a3, 52(sp)",
    "lw a4, 56(sp)",
    "lw a5, 60(sp)",
    "lw a6, 64(sp)",
    "lw a7, 68(sp)",
    "lw s2, 72(sp)",
    "lw s3, 76(sp)",
    "lw s4, 80(sp)",
    "lw s5, 84(sp)",
    "lw s6, 88(sp)",
    "lw s7, 92(sp)",
    "lw s8, 96(sp)",
    "lw s9, 100(sp)",
    "lw s10, 104(sp)",
    "lw s11, 108(sp)",
    "lw t3, 112(sp)",
    "lw t4, 116(sp)",
    "lw t5, 120(sp)",
    "lw t6, 124(sp)",
    "lw t0, 20(sp)",
    "lw sp, 8(sp)",
    "mret",
);

unsafe extern "C" {
    pub(crate) fn trap_vector_base();
}

#[unsafe(no_mangle)]
extern "C" fn rv32_mmode_trap_handler(frame: &mut TrapFrame) {
    #[cfg(feature = "esp32p4-clic")]
    {
        let raw = frame.mcause;
        let mpp = (raw >> 17) & 0x1800;
        let mpie = (raw >> 20) & 0x80;
        frame.mstatus = (frame.mstatus & !(0x1800 | 0x80)) | mpp | mpie;
    }
    // MPP must name machine mode (0b11), and MIE must be clear during entry.
    // A lower-privilege origin is outside this boot profile and must fail closed.
    let mie_is_masked = cfg!(feature = "esp32p4-clic") || frame.mstatus & (1 << 3) == 0;
    if frame.mstatus & (3 << 11) != 3 << 11 || !mie_is_masked {
        crate::trap::fatal::terminate(format_args!(
            "RV32 unexpected trap privilege/status: mstatus={:#x} mepc={:#x}",
            frame.mstatus, frame.mepc
        ));
    }
    #[cfg(feature = "esp32p4-clic")]
    let cause = frame.mcause & ((1usize << 31) | 0x3f);
    #[cfg(not(feature = "esp32p4-clic"))]
    let cause = frame.mcause;
    if cause & (1usize << 31) != 0 {
        if crate::trap::dispatch_irq(cause, TrapOrigin::Kernel, Some(frame.interrupted_context())) {
            return;
        }
    }
    crate::trap::fatal::terminate(format_args!(
        "RV32 M-mode trap: mcause={:#x} mepc={:#x} mtval={:#x}",
        frame.mcause, frame.mepc, frame.mtval
    ));
}
