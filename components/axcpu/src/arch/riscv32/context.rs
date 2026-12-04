use super::registers::GeneralRegisters;
#[cfg(feature = "context")]
pub use super::task::TaskContext;

/// Integer register image saved before calling Rust from an M-mode trap.
#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
pub struct TrapFrame {
    /// Interrupted integer register file, indexed by the RISC-V ABI.
    pub regs: GeneralRegisters,
    /// Interrupted instruction address.
    pub mepc: usize,
    /// Privilege and interrupt state needed for trap return.
    pub mstatus: usize,
    /// Saved machine cause, including CLIC return state.
    pub mcause: usize,
    /// Additional fault information from the hart.
    pub mtval: usize,
}

impl TrapFrame {
    /// Returns the interrupted instruction address.
    pub const fn ip(&self) -> usize {
        self.mepc
    }

    /// Returns the stack pointer before trap entry.
    pub const fn sp(&self) -> usize {
        self.regs.sp
    }

    /// Returns the saved PC, FP and link register.
    pub fn backtrace_registers(&self) -> crate::trap::BacktraceRegisters {
        crate::trap::BacktraceRegisters::new(self.regs.s0, self.mepc, self.regs.ra)
    }
}
