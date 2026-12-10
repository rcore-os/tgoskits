use core::mem::size_of;

#[cfg(feature = "fp-simd")]
use riscv::register::sstatus;
use riscv::{
    interrupt::{
        Trap,
        supervisor::{Exception as E, Interrupt as I},
    },
    register::{scause, stval},
};

#[cfg(kernel_tls)]
use super::local_state::{CPU_ENTRY_SCRATCH0_OFFSET, CPU_ENTRY_SCRATCH1_OFFSET};
use super::local_state::{CPU_KERNEL_STACK_POINTER_OFFSET, CPU_USER_TRAP_FRAME_OFFSET};
#[cfg(not(kernel_tls))]
use super::local_state::{THREAD_SCRATCH0_OFFSET, THREAD_SCRATCH1_OFFSET};
use crate::{TrapOrigin, arch::current::context::TrapFrame, trap::PageFaultFlags};

/// Untrusted register image produced and consumed by trap assembly.
#[repr(transparent)]
struct RawTrapFrame(TrapFrame);

const _: () = {
    assert!(size_of::<RawTrapFrame>() == size_of::<TrapFrame>());
    assert!(core::mem::align_of::<RawTrapFrame>() == core::mem::align_of::<TrapFrame>());
};

/// Lifetime-bound view of a supervisor-origin RISC-V trap frame.
///
/// CPU-owned anchor state is absent from the exposed register image. In
/// LinuxCurrent, kernel `sscratch` is canonical zero and `tp` identifies the
/// current header; UnikernelTls keeps the CPU prefix in `sscratch`. The saved
/// status word remains owned by trap return and survives probe writeback.
pub struct KernelTrapFrame<'a> {
    raw: &'a mut RawTrapFrame,
    _not_send: core::marker::PhantomData<*mut ()>,
}

impl<'a> KernelTrapFrame<'a> {
    /// Returns the privilege domain represented by this view.
    pub const fn origin(&self) -> TrapOrigin {
        TrapOrigin::Kernel
    }

    /// Copies the saved register image for inspection or probe emulation.
    pub const fn snapshot(&self) -> TrapFrame {
        self.raw.0
    }

    /// Applies task-register changes while preserving trap-return privilege.
    pub fn apply_registers(&mut self, updated: &TrapFrame) {
        let spp = self.raw.0.sstatus.spp();
        let kernel_gp = self.raw.0.regs.gp;
        let kernel_tp = self.raw.0.regs.tp;
        self.raw.0 = *updated;
        self.raw.0.sstatus.set_spp(spp);
        self.raw.0.regs.gp = kernel_gp;
        self.raw.0.regs.tp = kernel_tp;
    }

    /// Returns the saved instruction pointer.
    pub const fn ip(&self) -> usize {
        self.raw.0.ip()
    }

    /// Sets the saved instruction pointer.
    pub const fn set_ip(&mut self, ip: usize) {
        self.raw.0.set_ip(ip);
    }

    /// Creates the typed view at the assembly boundary.
    ///
    /// # Safety
    ///
    /// `raw` must be the uniquely borrowed, live supervisor-origin frame built
    /// by `trap_vector_base` and must remain valid for `'a`.
    unsafe fn from_raw(raw: &'a mut RawTrapFrame) -> Self {
        debug_assert_eq!(raw.0.origin(), TrapOrigin::Kernel);
        Self {
            raw,
            _not_send: core::marker::PhantomData,
        }
    }
}

impl core::fmt::Debug for KernelTrapFrame<'_> {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.snapshot().fmt(formatter)
    }
}

#[cfg(not(kernel_tls))]
core::arch::global_asm!(
    include_asm_macros!(),
    include_str!("trap.S"),
    trapframe_size = const size_of::<RawTrapFrame>(),
    kernel_stack_pointer_offset = const CPU_KERNEL_STACK_POINTER_OFFSET,
    user_trap_frame_offset = const CPU_USER_TRAP_FRAME_OFFSET,
    thread_scratch0_offset = const THREAD_SCRATCH0_OFFSET,
    thread_scratch1_offset = const THREAD_SCRATCH1_OFFSET,
);

#[cfg(kernel_tls)]
core::arch::global_asm!(
    include_asm_macros!(),
    include_str!("trap_tls.S"),
    trapframe_size = const size_of::<RawTrapFrame>(),
    kernel_stack_pointer_offset = const CPU_KERNEL_STACK_POINTER_OFFSET,
    user_trap_frame_offset = const CPU_USER_TRAP_FRAME_OFFSET,
    entry_scratch0_offset = const CPU_ENTRY_SCRATCH0_OFFSET,
    entry_scratch1_offset = const CPU_ENTRY_SCRATCH1_OFFSET,
);

fn handle_breakpoint(tf: &mut KernelTrapFrame<'_>) {
    debug!("Exception(Breakpoint) @ {:#x} ", tf.raw.0.sepc);
    if crate::trap::breakpoint_handler(tf) {
        return;
    }
    tf.set_ip(tf.ip() + 2);
}

fn handle_page_fault(tf: &mut KernelTrapFrame<'_>, access_flags: PageFaultFlags) {
    let vaddr = va!(stval::read());
    #[cfg(feature = "exception-table")]
    if tf.raw.0.fixup_nofault_exception() {
        return;
    }
    if crate::trap::call_page_fault_handler_with_parent_irqs(
        vaddr,
        access_flags,
        tf.raw.0.sstatus.spie(),
    ) {
        return;
    }
    #[cfg(feature = "exception-table")]
    if tf.raw.0.fixup_exception() {
        return;
    }
    let snapshot = tf.snapshot();
    let bt = crate::trap::diagnostics::BacktraceDisplay(snapshot.backtrace_registers());
    panic!(
        "Unhandled Supervisor Page Fault @ {:#x}, fault_vaddr={:#x} ({:?}):\n{:#x?}\n{}",
        tf.raw.0.sepc, vaddr, access_flags, snapshot, bt
    );
}

/// Raw assembly-to-Rust trap entry.
///
/// # Safety
///
/// `raw_tf` must point to the uniquely borrowed, fully initialized trap frame
/// built by `trap_vector_base`. The frame must remain valid until this function
/// returns to the assembly restore path.
#[unsafe(no_mangle)]
unsafe extern "C" fn riscv_trap_handler(raw_tf: *mut RawTrapFrame) {
    // SAFETY: the caller contract is exactly the trap assembly's frame
    // construction invariant, and this is its only Rust borrow.
    let raw = unsafe { &mut *raw_tf };
    let mut tf = unsafe { KernelTrapFrame::from_raw(raw) };
    handle_trap(&mut tf);
}

fn handle_trap(tf: &mut KernelTrapFrame<'_>) {
    let scause = scause::read();
    // CLIC mode stores the interrupt level in bits 23:16 and exception state
    // above the 12-bit code; every consumer decodes the masked raw cause.
    let clic = crate::boot::clic_active();
    let exception_code = if clic {
        scause.bits() & 0x0fff
    } else {
        scause.bits()
    };
    // HLV/HSV/HLVX can fault on access, alignment or either translation stage.
    // Only explicitly registered nofault PCs may bypass normal trap policy;
    // an IRQ or an unrelated kernel fault is never consumed by this path.
    #[cfg(feature = "exception-table")]
    let fixed = matches!(
        exception_code,
        0 | 1 | 4 | 5 | 6 | 7 | 12 | 13 | 15 | 20 | 21 | 23
    ) && tf.raw.0.fixup_nofault_exception();
    #[cfg(not(feature = "exception-table"))]
    let fixed = false;
    if !fixed {
        if clic && scause.is_interrupt() {
            crate::trap::dispatch_irq(
                scause.bits(),
                crate::trap::TrapOrigin::Kernel,
                Some(tf.snapshot().interrupted_context()),
            );
        } else if let Ok(cause) = if clic {
            Trap::<usize, usize>::Exception(exception_code).try_into::<I, E>()
        } else {
            scause.cause().try_into::<I, E>()
        } {
            match cause {
                Trap::Exception(E::LoadPageFault) => handle_page_fault(tf, PageFaultFlags::READ),
                Trap::Exception(E::StorePageFault) => handle_page_fault(tf, PageFaultFlags::WRITE),
                Trap::Exception(E::InstructionPageFault) => {
                    handle_page_fault(tf, PageFaultFlags::EXECUTE)
                }
                Trap::Exception(E::Breakpoint) => handle_breakpoint(tf),
                Trap::Interrupt(_) => {
                    crate::trap::dispatch_irq(
                        scause.bits(),
                        crate::trap::TrapOrigin::Kernel,
                        Some(tf.snapshot().interrupted_context()),
                    );
                }
                _ => {
                    let snapshot = tf.snapshot();
                    let bt =
                        crate::trap::diagnostics::BacktraceDisplay(snapshot.backtrace_registers());
                    panic!(
                        "Unhandled trap {:?} @ {:#x}, stval={:#x}:\n{:#x?}\n{}",
                        cause,
                        tf.raw.0.sepc,
                        stval::read(),
                        snapshot,
                        bt
                    );
                }
            }
        } else {
            let snapshot = tf.snapshot();
            let bt = crate::trap::diagnostics::BacktraceDisplay(snapshot.backtrace_registers());
            panic!(
                "Unknown trap {:#x?} @ {:#x}:\n{:#x?}\n{}",
                scause.cause(),
                tf.raw.0.sepc,
                snapshot,
                bt
            );
        }
    }

    // Update tf.sstatus to preserve current hardware FS state
    // This replaces the assembly-level FS handling workaround
    #[cfg(feature = "fp-simd")]
    tf.raw.0.sstatus.set_fs(sstatus::read().fs());
}
