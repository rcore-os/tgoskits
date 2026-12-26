use ax_cpu::registers;
use cpu_local::ExecutionContextHeader;

use super::{CpuLocalRegisterError, CurrentContextSource};

const KERNEL_TLS: bool = cfg!(all(feature = "tls", not(feature = "uspace")));

pub(super) const CURRENT_SOURCE: CurrentContextSource = if KERNEL_TLS {
    CurrentContextSource::RuntimeAnchor
} else {
    CurrentContextSource::ArchitectureRegister
};

pub(super) fn validate_environment() -> Result<(), CpuLocalRegisterError> {
    Ok(())
}

pub(super) unsafe fn install_cpu_base(area_base: usize, boot_context: usize) {
    // SAFETY: the caller owns offline CPU initialization with traps disabled.
    unsafe {
        if KERNEL_TLS {
            registers::write_sscratch(area_base);
        } else {
            registers::write_tp(boot_context);
            registers::write_sscratch(0);
        }
    }
}

pub(super) unsafe fn read_cpu_base() -> Result<usize, CpuLocalRegisterError> {
    if KERNEL_TLS {
        Ok(registers::read_sscratch())
    } else {
        let current = registers::read_tp();
        if current == 0 {
            return Ok(0);
        }
        // SAFETY: LinuxCurrent tp is written only with a pinned current header.
        unsafe { &*(current as *const ExecutionContextHeader) }
            .cpu_area_base()
            .ok_or(CpuLocalRegisterError::CurrentContextMismatch)
    }
}

pub(super) unsafe fn read_current_context() -> usize {
    assert!(
        !KERNEL_TLS,
        "the TLS image selects current through the runtime anchor"
    );
    registers::read_tp()
}

pub(super) unsafe fn write_current_context(value: usize) {
    assert!(
        !KERNEL_TLS,
        "the TLS image publishes current through the runtime anchor"
    );
    unsafe { registers::write_tp(value) };
}
