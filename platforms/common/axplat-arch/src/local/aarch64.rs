use ax_cpu::registers;

use super::{CpuLocalRegisterError, CurrentContextSource};

pub(super) const CURRENT_SOURCE: CurrentContextSource = CurrentContextSource::ArchitectureRegister;

// The vector and stage-one bindings use the same image-wide EL selection.
const HOST_EXCEPTION_LEVEL: usize = if cfg!(feature = "hv") { 2 } else { 1 };

fn check_host_exception_level() -> Result<(), CpuLocalRegisterError> {
    let level = registers::current_exception_level();
    if level == HOST_EXCEPTION_LEVEL {
        Ok(())
    } else {
        Err(CpuLocalRegisterError::UnsupportedHostLevel { level })
    }
}

pub(super) unsafe fn install_cpu_base(
    area_base: usize,
    boot_context: usize,
) -> Result<(), CpuLocalRegisterError> {
    check_host_exception_level()?;
    // SAFETY: installation owns the offline CPU, and we validated the
    // exception level before writing the banked register or current anchor.
    unsafe {
        if HOST_EXCEPTION_LEVEL == 2 {
            registers::write_tpidr_el2(area_base);
        } else {
            registers::write_tpidr_el1(area_base);
        }
        registers::write_sp_el0(boot_context);
    }
    Ok(())
}

pub(super) unsafe fn read_cpu_base() -> Result<usize, CpuLocalRegisterError> {
    check_host_exception_level()?;
    Ok(if HOST_EXCEPTION_LEVEL == 2 {
        registers::read_tpidr_el2()
    } else {
        registers::read_tpidr_el1()
    })
}

pub(super) unsafe fn read_current_context() -> usize {
    registers::read_sp_el0()
}

pub(super) unsafe fn write_current_context(value: usize) {
    unsafe { registers::write_sp_el0(value) };
}
