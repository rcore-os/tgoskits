use core::fmt;

use ax_cpu::trap::BacktraceRegisters;

struct RuntimeDiagnostics;

ax_cpu::trap::diagnostics::trap_diagnostics::impl_trait! {
    impl TrapDiagnostics for RuntimeDiagnostics {
        fn format_backtrace(registers: BacktraceRegisters, output: &mut fmt::Formatter<'_>) -> fmt::Result {
            if ax_plat::arch::HOST_TEST {
                // Hosted VM tests can report register values, but these do
                // not describe a kernel stack that the host can unwind.
                return write!(
                    output,
                    "Trap backtrace unavailable in hosted execution (pc={:#x}, fp={:#x}, ra={:#x})",
                    registers.pc, registers.fp, registers.ra,
                );
            }

            let trace = axbacktrace::Backtrace::capture_trap(registers.fp, registers.pc, registers.ra);
            fmt::Display::fmt(&trace.kind("trap"), output)
        }
    }
}
