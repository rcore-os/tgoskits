use super::context::TrapFrame;
use crate::{
    TrapOrigin,
    trap::{self, InterruptedContext, InterruptedPrivilege},
};

/// A live machine-mode exception frame, exclusively borrowed on the trapped hart.
pub struct KernelTrapFrame<'a>(&'a mut TrapFrame, core::marker::PhantomData<*mut ()>);

impl KernelTrapFrame<'_> {
    /// Returns the instruction that caused the trap.
    pub const fn ip(&self) -> usize {
        self.0.mepc
    }

    /// Changes the instruction at which MRET resumes.
    pub fn set_ip(&mut self, pc: usize) {
        self.0.mepc = pc;
    }

    /// Copies the interrupted register file for diagnostics.
    pub fn snapshot(&self) -> TrapFrame {
        *self.0
    }

    /// Applies integer register edits while preserving ABI anchors and privilege.
    pub fn apply_registers(&mut self, updated: &TrapFrame) {
        let (gp, tp) = (self.0.regs.gp, self.0.regs.tp);
        self.0.regs = updated.regs;
        self.0.regs.gp = gp;
        self.0.regs.tp = tp;
        self.0.mepc = updated.mepc;
    }
}

#[unsafe(no_mangle)]
extern "C" fn ax_rv32_handle_trap(frame: &mut TrapFrame) {
    if frame.mcause >> 31 != 0 {
        // CLIC packs the previous interrupt level and privilege above the ID.
        let irq = frame.mcause & 0xfff;
        let context = InterruptedContext {
            pc: frame.ip(),
            sp: frame.sp(),
            fp: frame.regs.s0,
            privilege: InterruptedPrivilege::Kernel,
        };
        if trap::dispatch_irq(irq, TrapOrigin::Kernel, Some(context)) {
            return;
        }
    } else if frame.mcause & 0xfff == 3
        && trap::breakpoint_handler(&mut KernelTrapFrame(frame, core::marker::PhantomData))
    {
        return;
    }
    panic!(
        "unhandled machine trap cause={:#x} pc={:#x} tval={:#x}",
        frame.mcause, frame.mepc, frame.mtval
    );
}
