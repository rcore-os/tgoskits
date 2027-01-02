use crate::power::{CpuOffError, CpuPowerState};

// RISC-V SBI HSM §9.3 hart state IDs.
const SBI_HSM_STATE_STARTED: usize = 0;
const SBI_HSM_STATE_STOPPED: usize = 1;
const SBI_HSM_STATE_START_PENDING: usize = 2;
const SBI_HSM_STATE_STOP_PENDING: usize = 3;
const SBI_HSM_STATE_SUSPENDED: usize = 4;
const SBI_HSM_STATE_SUSPEND_PENDING: usize = 5;
const SBI_HSM_STATE_RESUME_PENDING: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HartStartError {
    Failed(isize),
    NotSupported,
    InvalidParam,
    InvalidAddress,
    AlreadyAvailable,
    AlreadyStarted,
}

fn map_sbi_cpu_off_error(error: usize) -> CpuOffError {
    match error {
        x if x == sbi_rt::SbiRet::not_supported().error => CpuOffError::NotSupported,
        x if x == sbi_rt::SbiRet::invalid_param().error => CpuOffError::InvalidParameters,
        x if x == sbi_rt::SbiRet::denied().error => CpuOffError::Denied,
        other => CpuOffError::FirmwareError(other as isize),
    }
}

pub fn hart_start(hartid: usize, start_addr: usize, opaque: usize) -> Result<(), HartStartError> {
    let ret = sbi_rt::hart_start(hartid, start_addr, opaque);
    match ret.error {
        x if x == sbi_rt::SbiRet::success(0).error => Ok(()),
        x if x == sbi_rt::SbiRet::not_supported().error => Err(HartStartError::NotSupported),
        x if x == sbi_rt::SbiRet::invalid_param().error => Err(HartStartError::InvalidParam),
        x if x == sbi_rt::SbiRet::invalid_address().error => Err(HartStartError::InvalidAddress),
        x if x == sbi_rt::SbiRet::already_available().error => {
            Err(HartStartError::AlreadyAvailable)
        }
        x if x == sbi_rt::SbiRet::already_started().error => Err(HartStartError::AlreadyStarted),
        other => Err(HartStartError::Failed(other as isize)),
    }
}

/// Requests SBI HSM to stop executing the calling hart.
///
/// On success, SBI takes ownership of the hart and this function never returns.
///
/// # Safety
/// Local supervisor interrupts must already be masked (`sstatus.SIE == 0`) and
/// the calling hart must have withdrawn from all runtime participation.
pub unsafe fn hart_stop() -> CpuOffError {
    let saved_sie: usize;
    // SAFETY: local interrupts are masked by caller precondition; clearing
    // `sie` suppresses pending local interrupt sources before entering SBI
    // `hart_stop`, and is restored if firmware rejects the call.
    unsafe {
        core::arch::asm!(
            "csrrw {old}, sie, zero",
            old = out(reg) saved_sie,
            options(nomem, nostack, preserves_flags),
        );
    }
    let ret = sbi_rt::hart_stop();
    // SAFETY: `hart_stop` returned, so firmware did not stop this hart;
    // restore `sie` to leave local interrupt masks unchanged on error.
    unsafe {
        core::arch::asm!(
            "csrw sie, {old}",
            old = in(reg) saved_sie,
            options(nomem, nostack, preserves_flags),
        );
    }
    map_sbi_cpu_off_error(ret.error)
}

pub fn hart_get_status(hartid: usize) -> Result<CpuPowerState, CpuOffError> {
    let ret = sbi_rt::hart_get_status(hartid);
    if ret.error == sbi_rt::SbiRet::success(0).error {
        return match ret.value {
            SBI_HSM_STATE_STOPPED => Ok(CpuPowerState::Stopped),
            SBI_HSM_STATE_STARTED | SBI_HSM_STATE_SUSPENDED => Ok(CpuPowerState::On),
            SBI_HSM_STATE_START_PENDING
            | SBI_HSM_STATE_STOP_PENDING
            | SBI_HSM_STATE_SUSPEND_PENDING
            | SBI_HSM_STATE_RESUME_PENDING => Ok(CpuPowerState::Transitioning),
            other => Err(CpuOffError::FirmwareError(other as isize)),
        };
    }
    Err(map_sbi_cpu_off_error(ret.error))
}

pub fn set_timer(stime_value: u64) -> Result<(), isize> {
    let ret = sbi_rt::set_timer(stime_value);
    if ret.error == 0 {
        Ok(())
    } else {
        Err(ret.error as isize)
    }
}

pub fn system_reset_shutdown() -> Result<(), isize> {
    let ret = sbi_rt::system_reset(sbi_rt::Shutdown, sbi_rt::NoReason);
    if ret.error == 0 {
        Ok(())
    } else {
        Err(ret.error as isize)
    }
}

pub fn system_reset_reboot() -> Result<(), isize> {
    let ret = sbi_rt::system_reset(sbi_rt::ColdReboot, sbi_rt::NoReason);
    if ret.error == 0 {
        Ok(())
    } else {
        Err(ret.error as isize)
    }
}

pub fn detect_timebase_frequency() -> Option<usize> {
    let fdt_ptr = crate::fdt::fdt_addr()?;
    let fdt = unsafe { fdt_raw::Fdt::from_ptr(fdt_ptr).ok()? };
    let cpus = fdt.find_by_path("/cpus")?;
    let prop = cpus.find_property("timebase-frequency")?;
    prop.as_u32().map(|value| value as usize)
}
