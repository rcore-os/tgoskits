//! RV32 M-mode saved trap and scheduler contexts.

use core::mem::{offset_of, size_of};

use super::registers::GeneralRegisters;
use crate::{KernelTlsBase, TaskLocalState, VirtAddr, context::TaskAnchor};

/// Integer and machine CSR state captured by the M-mode trap vector.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TrapFrame {
    /// The complete architectural integer register image.
    pub regs: GeneralRegisters,
    /// Machine exception program counter.
    pub mepc: usize,
    /// Machine status before the trap.
    pub mstatus: usize,
    /// Machine cause code and interrupt bit.
    pub mcause: usize,
    /// Machine trap value.
    pub mtval: usize,
}

const _: () = {
    assert!(size_of::<GeneralRegisters>() == 128);
    assert!(offset_of!(TrapFrame, mepc) == 128);
    assert!(offset_of!(TrapFrame, mstatus) == 132);
    assert!(offset_of!(TrapFrame, mcause) == 136);
    assert!(offset_of!(TrapFrame, mtval) == 140);
    assert!(size_of::<TrapFrame>() == 144);
};

impl TrapFrame {
    /// Returns the interrupted M-mode domain.
    pub const fn origin(&self) -> crate::TrapOrigin {
        crate::TrapOrigin::Kernel
    }

    /// Copies the value-only IRQ sampling context.
    pub fn interrupted_context(&self) -> crate::trap::InterruptedContext {
        crate::trap::InterruptedContext {
            pc: self.mepc,
            sp: self.regs.x[2],
            fp: self.regs.x[8],
            privilege: crate::trap::InterruptedPrivilege::Kernel,
        }
    }

    /// Returns the saved instruction address.
    pub const fn ip(&self) -> usize {
        self.mepc
    }
    /// Changes the saved instruction address restored by MRET.
    pub const fn set_ip(&mut self, value: usize) {
        self.mepc = value;
    }
    /// Returns the saved stack pointer.
    pub const fn sp(&self) -> usize {
        self.regs.x[2]
    }
    /// Changes the saved stack pointer.
    pub fn set_sp(&mut self, value: usize) {
        self.regs.x[2] = value;
    }
    /// Returns syscall argument zero.
    pub const fn arg0(&self) -> usize {
        self.regs.x[10]
    }
    /// Changes syscall argument zero.
    pub fn set_arg0(&mut self, value: usize) {
        self.regs.x[10] = value;
    }
    /// Returns syscall argument one.
    pub const fn arg1(&self) -> usize {
        self.regs.x[11]
    }
    /// Changes syscall argument one.
    pub fn set_arg1(&mut self, value: usize) {
        self.regs.x[11] = value;
    }
    /// Returns syscall argument two.
    pub const fn arg2(&self) -> usize {
        self.regs.x[12]
    }
    /// Changes syscall argument two.
    pub fn set_arg2(&mut self, value: usize) {
        self.regs.x[12] = value;
    }
    /// Returns syscall argument three.
    pub const fn arg3(&self) -> usize {
        self.regs.x[13]
    }
    /// Changes syscall argument three.
    pub fn set_arg3(&mut self, value: usize) {
        self.regs.x[13] = value;
    }
    /// Returns syscall argument four.
    pub const fn arg4(&self) -> usize {
        self.regs.x[14]
    }
    /// Changes syscall argument four.
    pub fn set_arg4(&mut self, value: usize) {
        self.regs.x[14] = value;
    }
    /// Returns syscall argument five.
    pub const fn arg5(&self) -> usize {
        self.regs.x[15]
    }
    /// Changes syscall argument five.
    pub fn set_arg5(&mut self, value: usize) {
        self.regs.x[15] = value;
    }
    /// Returns syscall number.
    pub const fn sysno(&self) -> usize {
        self.regs.x[17]
    }
    /// Changes syscall number.
    pub fn set_sysno(&mut self, value: usize) {
        self.regs.x[17] = value;
    }
    /// Returns syscall result.
    pub const fn retval(&self) -> usize {
        self.regs.x[10]
    }
    /// Changes syscall result.
    pub fn set_retval(&mut self, value: usize) {
        self.regs.x[10] = value;
    }
    /// Changes return address.
    pub fn set_ra(&mut self, value: usize) {
        self.regs.x[1] = value;
    }
    /// Returns the saved thread pointer.
    pub const fn tls(&self) -> usize {
        self.regs.x[4]
    }
    /// Changes the saved thread pointer.
    pub fn set_tls(&mut self, value: usize) {
        self.regs.x[4] = value;
    }
    /// Returns registers needed by a stack unwinder.
    pub fn backtrace_registers(&self) -> crate::trap::BacktraceRegisters {
        crate::trap::BacktraceRegisters::new(self.regs.x[8], self.mepc, self.regs.x[1])
    }
}

/// Callee-saved scheduler state with a pinned runtime task anchor.
#[repr(C)]
#[derive(Debug, Default)]
pub struct TaskContext {
    ra: usize,
    sp: usize,
    saved: [usize; 12],
    task_local: TaskLocalState,
}

const _: () = {
    assert!(size_of::<TaskContext>() >= 16 * size_of::<usize>());
    assert!(offset_of!(TaskContext, ra) == 0);
    assert!(offset_of!(TaskContext, sp) == size_of::<usize>());
    assert!(offset_of!(TaskContext, saved) == 2 * size_of::<usize>());
    assert!(offset_of!(TaskContext, task_local) == 14 * size_of::<usize>());
};

impl TaskContext {
    /// Creates an initial context for the current bootstrap task.
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures a new task's entry and 16-byte aligned stack.
    pub fn init(&mut self, entry: usize, kstack_top: VirtAddr, tls_area: KernelTlsBase) {
        assert_eq!(
            kstack_top.as_usize() & 15,
            0,
            "RV32 task stack must be 16-byte aligned"
        );
        self.sp = kstack_top.as_usize();
        self.ra = entry;
        self.task_local.set_kernel_tls(tls_area);
    }

    /// Sets the pinned task-owned runtime anchor.
    pub fn set_task_anchor(&mut self, anchor: TaskAnchor) {
        self.task_local.set_task_anchor(anchor);
    }

    /// Returns the configured task-owned runtime anchor.
    pub const fn task_anchor(&self) -> Option<TaskAnchor> {
        self.task_local.task_anchor()
    }

    /// RV32IMAC has no floating-point task state in this profile.
    pub fn prepare_switch_to(&mut self, _next: &Self) {}

    /// Transfers callee-saved registers and task identity with interrupts masked.
    ///
    /// # Safety
    /// Both contexts and anchors must be pinned; scheduling must be serialized,
    /// and machine interrupts must remain disabled across current publication.
    pub unsafe fn switch_to(&mut self, next: &Self) {
        debug_assert!(!crate::interrupt::irqs_enabled());
        // SAFETY: the caller upholds the pinned, serialized switch contract.
        unsafe { context_switch_raw(self, next) }
    }
}

#[unsafe(naked)]
unsafe extern "C" fn context_switch_raw(_old: &mut TaskContext, _new: &TaskContext) {
    core::arch::naked_asm!(
        "sw ra, 0(a0)",
        "sw sp, 4(a0)",
        "sw s0, 8(a0)",
        "sw s1, 12(a0)",
        "sw s2, 16(a0)",
        "sw s3, 20(a0)",
        "sw s4, 24(a0)",
        "sw s5, 28(a0)",
        "sw s6, 32(a0)",
        "sw s7, 36(a0)",
        "sw s8, 40(a0)",
        "sw s9, 44(a0)",
        "sw s10, 48(a0)",
        "sw s11, 52(a0)",
        "sw tp, 56(a0)",
        "lw ra, 0(a1)",
        "lw sp, 4(a1)",
        "lw s0, 8(a1)",
        "lw s1, 12(a1)",
        "lw s2, 16(a1)",
        "lw s3, 20(a1)",
        "lw s4, 24(a1)",
        "lw s5, 28(a1)",
        "lw s6, 32(a1)",
        "lw s7, 36(a1)",
        "lw s8, 40(a1)",
        "lw s9, 44(a1)",
        "lw s10, 48(a1)",
        "lw s11, 52(a1)",
        "lw tp, 56(a1)",
        "ret",
    );
}
