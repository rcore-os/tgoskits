#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HartStartError {
    Failed(isize),
    NotSupported,
    InvalidParam,
    InvalidAddress,
    AlreadyAvailable,
    AlreadyStarted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HartStopError {
    Failed(isize),
    NotSupported,
    Denied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HartStatus {
    Started,
    Stopped,
    StartPending,
    StopPending,
    Suspended,
    SuspendPending,
    ResumePending,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HartStatusError {
    Failed(isize),
    NotSupported,
    InvalidParam,
    UnknownStatus(usize),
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
pub unsafe fn hart_stop() -> HartStopError {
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
    match ret.error {
        x if x == sbi_rt::SbiRet::not_supported().error => HartStopError::NotSupported,
        x if x == sbi_rt::SbiRet::denied().error => HartStopError::Denied,
        other => HartStopError::Failed(other as isize),
    }
}

pub fn hart_get_status(hartid: usize) -> Result<HartStatus, HartStatusError> {
    let ret = sbi_rt::hart_get_status(hartid);
    if ret.error == sbi_rt::SbiRet::success(0).error {
        return match ret.value {
            0 => Ok(HartStatus::Started),
            1 => Ok(HartStatus::Stopped),
            2 => Ok(HartStatus::StartPending),
            3 => Ok(HartStatus::StopPending),
            4 => Ok(HartStatus::Suspended),
            5 => Ok(HartStatus::SuspendPending),
            6 => Ok(HartStatus::ResumePending),
            other => Err(HartStatusError::UnknownStatus(other)),
        };
    }
    match ret.error {
        x if x == sbi_rt::SbiRet::not_supported().error => Err(HartStatusError::NotSupported),
        x if x == sbi_rt::SbiRet::invalid_param().error => Err(HartStatusError::InvalidParam),
        other => Err(HartStatusError::Failed(other as isize)),
    }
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
