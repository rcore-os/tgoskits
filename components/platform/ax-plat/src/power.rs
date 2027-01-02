//! Power management.

/// Firmware-reported hardware power state of a CPU core.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CpuPowerState {
    /// Firmware reports the CPU is powered on or otherwise not stopped.
    On,
    /// Firmware confirms the CPU is stopped and owned by firmware.
    Stopped,
    /// Firmware reports a pending start, stop, or power-state transition.
    Transitioning,
}

/// Failure to power off a CPU core or query its firmware power state.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[must_use = "cpu_off_current only returns when firmware rejected the request"]
pub enum CpuOffError {
    /// The platform or firmware does not support per-CPU power-off.
    #[error("CPU power-off is not supported")]
    NotSupported,
    /// Local interrupts were not masked on the calling CPU.
    #[error("CPU power-off requires local interrupts to be masked")]
    IrqsEnabled,
    /// The calling CPU is the primary boot CPU and cannot power itself off
    /// through the secondary CPU power-off path.
    #[error("primary CPU cannot power itself off through secondary CPU power-off")]
    PrimaryCpuNotAllowed,
    /// The logical CPU identifier is invalid.
    #[error("invalid CPU identifier")]
    InvalidCpu,
    /// Platform firmware denied the power-off request.
    #[error("firmware denied CPU power-off")]
    Denied,
    /// The platform secondary-CPU lifecycle state does not permit power-off.
    #[error("CPU lifecycle state does not permit power-off")]
    InvalidState,
    /// Platform firmware returned an unexpected failure code.
    #[error("firmware CPU power-off failed with code {0}")]
    FirmwareError(isize),
}

/// Power management interface.
#[trait_ffi::def_extern_trait(mod_path = "power", gen_caller)]
pub trait PowerIf {
    /// Requests that the platform release the given CPU core.
    ///
    /// Where `cpu_id` is the logical CPU ID (0, 1, ..., N-1, N is the number of
    /// CPU cores on the platform). The platform boot layer owns the secondary
    /// stack and boot record; the OS runtime supplies only the logical target.
    #[cfg(feature = "smp")]
    fn cpu_boot(cpu_id: usize);

    /// Requests that the platform power off the calling secondary CPU core.
    ///
    /// On success, firmware takes ownership of this CPU and this function never
    /// returns. Returns an error only if power-off is unsupported, preconditions
    /// were violated, or firmware rejected the request.
    ///
    /// # Safety
    /// The caller must execute on a secondary CPU with local interrupts masked,
    /// after withdrawing from scheduler, IRQ, timer, and TLB participation. No
    /// live stack frames or drop guards on this CPU may rely on executing after
    /// this call succeeds.
    #[cfg(feature = "smp")]
    unsafe fn cpu_off_current() -> CpuOffError {
        CpuOffError::NotSupported
    }

    /// Queries the firmware-reported hardware power state of logical CPU `cpu_id`.
    ///
    /// When a stopping secondary CPU is confirmed [`CpuPowerState::Stopped`],
    /// the platform finalizes its offline transition so a subsequent
    /// [`cpu_boot`] may restart it.
    #[cfg(feature = "smp")]
    fn cpu_power_state(_cpu_id: usize) -> Result<CpuPowerState, CpuOffError> {
        Err(CpuOffError::NotSupported)
    }

    /// Shutdown the whole system.
    fn system_off() -> !;

    /// Reset the whole system.
    fn system_reset() -> !;

    /// Get the number of CPU cores available on this platform.
    ///
    /// The platform should either get this value statically from its
    /// configuration or dynamically by platform-specific methods.
    ///
    /// For statically configured platforms, by convention, this value should be
    /// the same as `MAX_CPU_NUM` defined in the platform configuration.
    fn cpu_num() -> usize;
}
