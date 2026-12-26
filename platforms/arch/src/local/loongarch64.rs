use ax_cpu::registers;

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
        registers::write_cpu_anchor(area_base);
        if !KERNEL_TLS {
            registers::write_tp(boot_context);
        }
    }
}

pub(super) unsafe fn read_cpu_base() -> Result<usize, CpuLocalRegisterError> {
    let (area_base, shadow) = registers::read_cpu_anchor();
    assert_eq!(
        area_base, shadow,
        "CPU-local register anchor differs from its shadow"
    );
    Ok(area_base)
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
