//! Runtime trap setup and target-specific diagnostics.

pub use ax_cpu::trap::{
    BreakpointHandler, DebugHandler, breakpoint_handler, debug_handler, set_breakpoint_handler,
    set_debug_handler,
};
#[cfg(target_arch = "loongarch64")]
pub use ax_cpu::trap::{UnalignedAccess, UnalignedAccessType, UnalignedError, UnalignedPageFault};

ax_plat::arch::bind_native_backend! {
    use core::fmt;
    use ax_cpu::trap as cpu;
    use ax_plat::arch::trap as platform;

    struct RuntimeTrapVectors;

    ax_plat::arch::trap::trap_vectors::impl_trait! {
        impl TrapVectors for RuntimeTrapVectors {
            unsafe fn init_cpu_traps() {
                cpu::set_irq_handler(dispatch_irq);
                cpu::set_page_fault_handler(dispatch_page_fault);
                core::cfg_select! {
                    all(target_arch = "aarch64", feature = "hv") => {
                        // SAFETY: the hypervisor handoff retains non-VHE EL2,
                        // masks interrupts, and installs the CPU anchor.
                        unsafe { ax_cpu::boot::El2::init_trap() };
                    }
                    target_arch = "aarch64" => {
                        // SAFETY: the native handoff enters EL1 in the kernel mapping
                        // with interrupts masked and the CPU anchor installed.
                        unsafe { ax_cpu::boot::El1::init_trap() };
                    }
                    _ => {
                        ax_cpu::boot::init_trap();
                    }
                }
            }
        }
    }

    fn dispatch_irq(
        vector: usize,
        origin: cpu::TrapOrigin,
        context: Option<cpu::InterruptedContext>,
    ) -> bool {
        let origin = match origin {
            cpu::TrapOrigin::Kernel => platform::TrapOrigin::Kernel,
            cpu::TrapOrigin::User => platform::TrapOrigin::User,
        };
        platform::dispatch_irq(vector, origin, context.map(interrupted_context))
    }

    fn interrupted_context(context: cpu::InterruptedContext) -> platform::InterruptedContext {
        platform::InterruptedContext {
            pc: context.pc,
            sp: context.sp,
            fp: context.fp,
            lr: {
                #[cfg(target_arch = "aarch64")]
                {
                    Some(context.lr)
                }
                #[cfg(not(target_arch = "aarch64"))]
                {
                    None
                }
            },
            privilege: match context.privilege {
                cpu::InterruptedPrivilege::Kernel => platform::InterruptedPrivilege::Kernel,
                cpu::InterruptedPrivilege::User => platform::InterruptedPrivilege::User,
            },
        }
    }

    fn dispatch_page_fault(address: ax_cpu::VirtAddr, flags: cpu::PageFaultFlags) -> bool {
        platform::dispatch_page_fault(
            address,
            platform::PageFaultFlags::from_bits_retain(flags.bits()),
        )
    }

    struct RuntimeFatalTrap;

    ax_cpu::trap::fatal::fatal_trap::impl_trait! {
        impl FatalTrap for RuntimeFatalTrap {
            fn terminate(record: fmt::Arguments<'_>) -> ! {
                platform::fatal_trap::terminate(record)
            }
        }
    }
}
