use core::{
    arch::naked_asm,
    mem::{align_of, offset_of, size_of},
};

use ax_memory_addr::VirtAddr;

#[cfg(feature = "fp-simd")]
use super::context::FpState;
use crate::{KernelTlsBase, TaskLocalState, context::TaskAnchor};

/// Saved hardware states of a task.
///
/// The context usually includes:
///
/// - Callee-saved registers
/// - Stack pointer register
/// - Thread pointer register (for kernel-space thread-local storage)
/// - FP/SIMD registers
///
/// On context switch, current task saves its context from CPU to memory,
/// and the next task restores its context from memory to CPU.
#[allow(missing_docs)]
#[repr(C)]
#[derive(Debug, Default)]
#[cfg(feature = "context")]
pub struct TaskContext {
    pub ra: usize, // return address (x1)
    pub sp: usize, // stack pointer (x2)

    pub s0: usize, // x8-x9
    pub s1: usize,

    pub s2: usize, // x18-x27
    pub s3: usize,
    pub s4: usize,
    pub s5: usize,
    pub s6: usize,
    pub s7: usize,
    pub s8: usize,
    pub s9: usize,
    pub s10: usize,
    pub s11: usize,
    /// Architecture-neutral current-header and kernel-TLS switch state.
    task_local: TaskLocalState,
    #[cfg(feature = "fp-simd")]
    pub fp_state: FpState,
}

// RISC-V load/store macros accept a machine-word index. Derive every index
// from this C layout and prove the TLS newtype has exactly one register word.
#[cfg(feature = "context")]
const _: () = {
    assert!(size_of::<KernelTlsBase>() == size_of::<usize>());
    assert!(align_of::<KernelTlsBase>() == align_of::<usize>());
    assert!(offset_of!(TaskContext, ra) == 0);
    assert!(offset_of!(TaskContext, sp) == offset_of!(TaskContext, ra) + size_of::<usize>());
    assert!(offset_of!(TaskContext, task_local) % size_of::<usize>() == 0);
};

#[cfg(feature = "context")]
impl TaskContext {
    /// Creates a dummy context for a new task.
    ///
    /// Note the context is not initialized, it will be filled by
    /// [`switch_to`](Self::switch_to) (for initial tasks) and [`init`]
    /// (for regular tasks) methods.
    ///
    /// [`init`]: TaskContext::init
    pub fn new() -> Self {
        Self::default()
    }

    /// Initializes the context for a new task, with the given entry point and
    /// kernel stack.
    pub fn init(&mut self, entry: usize, kstack_top: VirtAddr, tls_area: KernelTlsBase) {
        self.sp = kstack_top.as_usize();
        self.ra = entry;
        self.task_local.set_kernel_tls(tls_area);
    }

    /// Sets the pinned task-owned runtime task anchor.
    pub fn set_task_anchor(&mut self, header: TaskAnchor) {
        self.task_local.set_task_anchor(header);
    }

    /// Returns the configured task-owned runtime task anchor.
    pub const fn task_anchor(&self) -> Option<TaskAnchor> {
        self.task_local.task_anchor()
    }

    /// Completes FP/SIMD work before current-context publication.
    pub fn prepare_switch_to(&mut self, _next_ctx: &Self) {
        #[cfg(feature = "fp-simd")]
        {
            self.fp_state.switch_to(&_next_ctx.fp_state);
        }
    }

    /// Performs only the final GPR/current/TLS transfer.
    ///
    /// # Safety
    ///
    /// Scheduling must be serialized, FP state prepared, and the next current
    /// anchor published. Both contexts and their anchors must remain pinned and
    /// alive. IRQs must remain disabled from publication through this call,
    /// with no intervening fallible or ownership-sensitive work.
    #[inline(always)]
    pub unsafe fn switch_to(&mut self, next_ctx: &Self) {
        unsafe { context_switch_raw(self, next_ctx) }
    }
}

#[cfg(kernel_tls)]
#[unsafe(naked)]
#[cfg(feature = "context")]
unsafe extern "C" fn context_switch_raw(_current_task: &mut TaskContext, _next_task: &TaskContext) {
    naked_asm!(
        include_asm_macros!(),
        "
        // save old context (callee-saved registers)
        STR     ra, a0, {ra_index}
        STR     sp, a0, {sp_index}
        STR     s0, a0, {s0_index}
        STR     s1, a0, {s1_index}
        STR     s2, a0, {s2_index}
        STR     s3, a0, {s3_index}
        STR     s4, a0, {s4_index}
        STR     s5, a0, {s5_index}
        STR     s6, a0, {s6_index}
        STR     s7, a0, {s7_index}
        STR     s8, a0, {s8_index}
        STR     s9, a0, {s9_index}
        STR     s10, a0, {s10_index}
        STR     s11, a0, {s11_index}
        STR     tp, a0, {kernel_tls_index}

        // restore new context
        LDR     s11, a1, {s11_index}
        LDR     s10, a1, {s10_index}
        LDR     s9, a1, {s9_index}
        LDR     s8, a1, {s8_index}
        LDR     s7, a1, {s7_index}
        LDR     s6, a1, {s6_index}
        LDR     s5, a1, {s5_index}
        LDR     s4, a1, {s4_index}
        LDR     s3, a1, {s3_index}
        LDR     s2, a1, {s2_index}
        LDR     s1, a1, {s1_index}
        LDR     s0, a1, {s0_index}
        LDR     sp, a1, {sp_index}
        LDR     tp, a1, {kernel_tls_index}
        LDR     ra, a1, {ra_index}

        ret",
        ra_index = const offset_of!(TaskContext, ra) / size_of::<usize>(),
        sp_index = const offset_of!(TaskContext, sp) / size_of::<usize>(),
        s0_index = const offset_of!(TaskContext, s0) / size_of::<usize>(),
        s1_index = const offset_of!(TaskContext, s1) / size_of::<usize>(),
        s2_index = const offset_of!(TaskContext, s2) / size_of::<usize>(),
        s3_index = const offset_of!(TaskContext, s3) / size_of::<usize>(),
        s4_index = const offset_of!(TaskContext, s4) / size_of::<usize>(),
        s5_index = const offset_of!(TaskContext, s5) / size_of::<usize>(),
        s6_index = const offset_of!(TaskContext, s6) / size_of::<usize>(),
        s7_index = const offset_of!(TaskContext, s7) / size_of::<usize>(),
        s8_index = const offset_of!(TaskContext, s8) / size_of::<usize>(),
        s9_index = const offset_of!(TaskContext, s9) / size_of::<usize>(),
        s10_index = const offset_of!(TaskContext, s10) / size_of::<usize>(),
        s11_index = const offset_of!(TaskContext, s11) / size_of::<usize>(),
        kernel_tls_index = const (offset_of!(TaskContext, task_local)
            + offset_of!(TaskLocalState, kernel_tls)) / size_of::<usize>(),
    )
}

#[cfg(not(kernel_tls))]
#[unsafe(naked)]
#[cfg(feature = "context")]
unsafe extern "C" fn context_switch_raw(_current_task: &mut TaskContext, _next_task: &TaskContext) {
    naked_asm!(
        include_asm_macros!(),
        "
        // Save old context. CPU-owned sscratch and task-owned tp are not
        // folded into the generic callee-saved register image.
        STR     ra, a0, {ra_index}
        STR     sp, a0, {sp_index}
        STR     s0, a0, {s0_index}
        STR     s1, a0, {s1_index}
        STR     s2, a0, {s2_index}
        STR     s3, a0, {s3_index}
        STR     s4, a0, {s4_index}
        STR     s5, a0, {s5_index}
        STR     s6, a0, {s6_index}
        STR     s7, a0, {s7_index}
        STR     s8, a0, {s8_index}
        STR     s9, a0, {s9_index}
        STR     s10, a0, {s10_index}
        STR     s11, a0, {s11_index}

        // Restore all next state, then make tp current immediately before the
        // direct return into the next task. gp remains the psABI global pointer.
        LDR     s11, a1, {s11_index}
        LDR     s10, a1, {s10_index}
        LDR     s9, a1, {s9_index}
        LDR     s8, a1, {s8_index}
        LDR     s7, a1, {s7_index}
        LDR     s6, a1, {s6_index}
        LDR     s5, a1, {s5_index}
        LDR     s4, a1, {s4_index}
        LDR     s3, a1, {s3_index}
        LDR     s2, a1, {s2_index}
        LDR     s1, a1, {s1_index}
        LDR     s0, a1, {s0_index}
        LDR     sp, a1, {sp_index}
        LDR     tp, a1, {context_header_index}
        LDR     ra, a1, {ra_index}
        ret",
        ra_index = const offset_of!(TaskContext, ra) / size_of::<usize>(),
        sp_index = const offset_of!(TaskContext, sp) / size_of::<usize>(),
        s0_index = const offset_of!(TaskContext, s0) / size_of::<usize>(),
        s1_index = const offset_of!(TaskContext, s1) / size_of::<usize>(),
        s2_index = const offset_of!(TaskContext, s2) / size_of::<usize>(),
        s3_index = const offset_of!(TaskContext, s3) / size_of::<usize>(),
        s4_index = const offset_of!(TaskContext, s4) / size_of::<usize>(),
        s5_index = const offset_of!(TaskContext, s5) / size_of::<usize>(),
        s6_index = const offset_of!(TaskContext, s6) / size_of::<usize>(),
        s7_index = const offset_of!(TaskContext, s7) / size_of::<usize>(),
        s8_index = const offset_of!(TaskContext, s8) / size_of::<usize>(),
        s9_index = const offset_of!(TaskContext, s9) / size_of::<usize>(),
        s10_index = const offset_of!(TaskContext, s10) / size_of::<usize>(),
        s11_index = const offset_of!(TaskContext, s11) / size_of::<usize>(),
        context_header_index = const (offset_of!(TaskContext, task_local)
            + offset_of!(TaskLocalState, context_header)) / size_of::<usize>(),
    )
}
