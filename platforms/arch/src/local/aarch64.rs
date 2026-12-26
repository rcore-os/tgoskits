use ax_cpu::registers;

use super::{CpuLocalRegisterError, CurrentContextSource};

pub(super) const CURRENT_SOURCE: CurrentContextSource = CurrentContextSource::ArchitectureRegister;

fn current_el() -> Result<usize, CpuLocalRegisterError> {
    let level = registers::current_exception_level();
    if matches!(level, 1 | 2) {
        Ok(level)
    } else {
        Err(CpuLocalRegisterError::UnsupportedHostLevel { level })
    }
}

pub(super) fn validate_environment() -> Result<(), CpuLocalRegisterError> {
    current_el().map(|_| ())
}

pub(super) unsafe fn install_cpu_base(area_base: usize, boot_context: usize) {
    match current_el().expect("validated EL1 or EL2") {
        1 => unsafe { registers::write_tpidr_el1(area_base) },
        2 => unsafe { registers::write_tpidr_el2(area_base) },
        _ => unreachable!(),
    }
    unsafe { registers::write_sp_el0(boot_context) };
}

pub(super) unsafe fn read_cpu_base() -> Result<usize, CpuLocalRegisterError> {
    match current_el()? {
        1 => Ok(registers::read_tpidr_el1()),
        2 => Ok(registers::read_tpidr_el2()),
        _ => unreachable!(),
    }
}

pub(super) unsafe fn read_current_context() -> usize {
    registers::read_sp_el0()
}

pub(super) unsafe fn write_current_context(value: usize) {
    unsafe { registers::write_sp_el0(value) };
}
