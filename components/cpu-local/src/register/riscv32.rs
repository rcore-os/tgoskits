//! RV32 M-mode CPU area and current-task register ownership.

use ax_cpu::registers;

use super::*;

pub(super) const CURRENT_MODEL: ArchitectureCurrentModel = ArchitectureCurrentModel {
    linux_current: CurrentContextSource::ArchitectureRegister,
    unikernel_tls: CurrentContextSource::RuntimeAnchor,
};

pub(super) struct Backend;

impl ArchitectureRegisterBackend for Backend {}

pub(super) fn validate_environment() -> Result<(), CpuLocalError> {
    Ok(())
}

pub(super) unsafe fn install_cpu_base(_area_base: usize, boot_context: usize) {
    // SAFETY: the offline caller owns TP and MSCRATCH. LinuxCurrent resolves
    // the area through the pinned header, leaving MSCRATCH unused by traps.
    unsafe {
        registers::write_tp(boot_context);
        registers::write_mscratch(0);
    }
}

pub(super) unsafe fn read_cpu_base() -> Result<usize, CpuLocalError> {
    let current = registers::read_tp();
    if current == 0 {
        return Ok(0);
    }
    // SAFETY: TP is published only with a pinned live execution header.
    unsafe { &*(current as *const ExecutionContextHeader) }
        .cpu_area_base()
        .ok_or(CpuLocalError::CurrentContextMismatch)
}

pub(super) unsafe fn read_current_context(_area_base: usize) -> usize {
    registers::read_tp()
}

pub(super) unsafe fn write_current_context(value: usize) {
    // SAFETY: the caller owns current-context publication.
    unsafe { registers::write_tp(value) }
}
