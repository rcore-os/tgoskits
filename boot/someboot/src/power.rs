//! CPU power control, secondary CPU startup, and system shutdown helpers.

use crate::{
    ArchTrait, DCacheOp,
    arch::Arch,
    mem::{__kimage_va, dcache_range, virt_to_phys},
};

/// Powers off the platform and does not return.
pub fn shutdown() -> ! {
    Arch::shutdown()
}
/// Resets the platform and does not return.
pub fn reset() -> ! {
    Arch::reset()
}

/// Calibrated TSC frequency for the delays between x86 startup IPIs.
#[cfg(target_arch = "x86_64")]
pub type SecondaryBootClock = core::num::NonZeroU64;

/// Architecture startup transports with no calibrated clock argument.
#[cfg(not(target_arch = "x86_64"))]
pub type SecondaryBootClock = ();

/// The immutable data used by the architecture's secondary CPU wake request.
pub struct SecondaryBootTarget {
    hardware_id: usize,
    metadata_paddr: usize,
}

/// Resolves the physical metadata of one CPU after primary platform setup.
pub fn secondary_boot_target(cpu_idx: usize) -> Option<SecondaryBootTarget> {
    let meta = crate::smp::cpu_meta(cpu_idx)?;
    Some(SecondaryBootTarget {
        hardware_id: meta.cpu_id,
        metadata_paddr: crate::smp::cpu_meta_addr(cpu_idx)?,
    })
}

impl SecondaryBootTarget {
    /// Returns the firmware hardware identifier of the target CPU.
    pub const fn hardware_id(&self) -> usize {
        self.hardware_id
    }

    /// Sends the architecture wake request using the prepared boot metadata.
    ///
    /// # Safety
    /// The caller must exclusively own the shared startup transport, have
    /// finalized the target's boot page tables, and published its startup
    /// state. The caller must retain that ownership until the target confirms
    /// it has left the shared trampoline, including if the wake request fails.
    pub unsafe fn kick(
        self,
        #[cfg(target_arch = "x86_64")] tsc_hz: core::num::NonZeroU64,
    ) -> Result<(), CpuOnError> {
        let entry = virt_to_phys(Arch::secondary_entry_fn_address().cast());
        let image = crate::mem::kimage_range();
        dcache_range(
            DCacheOp::Clean,
            __kimage_va(image.start),
            image.end - image.start,
        );
        // SAFETY: the caller owns the startup transport. The target bundles
        // validated metadata and the entry belongs to the mapped image.
        unsafe {
            Arch::kick_secondary_cpu(
                self.hardware_id,
                entry,
                self.metadata_paddr,
                cfg_select! {
                    target_arch = "x86_64" => tsc_hz,
                    _ => (),
                },
            )
        }
    }
}

/// Failure to start, observe, or release a secondary CPU.
#[derive(thiserror::Error, Debug)]
pub enum CpuOnError {
    /// The architecture or firmware does not implement secondary CPU startup.
    #[error("CPU on is not supported")]
    NotSupported,
    /// The target CPU is already running.
    #[error("CPU is already on")]
    AlreadyOn,
    /// The logical CPU index or architecture parameters are invalid.
    #[error("Invalid parameters")]
    InvalidParameters,
    /// Another CPU owns the serialized secondary startup lifecycle.
    #[error(
        "cannot start logical CPU {requested_logical_cpu}: logical CPU {active_logical_cpu} \
         already owns the secondary startup transport"
    )]
    StartupInProgress {
        /// Logical CPU index whose startup request was rejected.
        requested_logical_cpu: usize,
        /// Logical CPU index that currently owns the startup transport.
        active_logical_cpu: usize,
    },
    /// Release was requested before the secondary reached the common entry.
    #[error(
        "logical CPU {logical_cpu} (hardware ID {hardware_id:#x}) has not reached the alive \
         synchronization point"
    )]
    NotAlive {
        /// Logical CPU index whose alive signal is missing.
        logical_cpu: usize,
        /// Hardware identifier of the same CPU.
        hardware_id: usize,
    },
    /// The upper-layer wait policy expired before the secondary reported alive.
    #[error(
        "logical CPU {logical_cpu} (hardware ID {hardware_id:#x}) did not reach the alive \
         synchronization point"
    )]
    AliveTimeout {
        /// Logical CPU index whose alive signal timed out.
        logical_cpu: usize,
        /// Hardware identifier of the same CPU.
        hardware_id: usize,
    },
    /// An architecture transport or internal lifecycle operation failed.
    #[error("Other error: {0}")]
    Other(
        /// Underlying architecture or lifecycle error.
        #[from]
        anyhow::Error,
    ),
}

/// Firmware-reported hardware power state of one CPU core.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CpuPowerState {
    /// Firmware reports the CPU is powered on or otherwise not stopped.
    On,
    /// Firmware confirms the CPU is stopped and owned by firmware.
    Stopped,
    /// Firmware reports a pending start, stop, or power-state transition.
    Transitioning,
}

/// Failure to power off a CPU or query its firmware power state.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[must_use = "cpu_off_current only returns when firmware rejected the request"]
pub enum CpuOffError {
    /// The architecture or platform firmware does not support CPU power-off.
    #[error("CPU power-off is not supported")]
    NotSupported,
    /// Local interrupts were not masked on the calling CPU.
    #[error("CPU power-off requires local interrupts to be masked")]
    IrqsEnabled,
    /// The calling CPU is the primary boot CPU and cannot power itself off
    /// through the secondary CPU power-off path.
    #[error("primary CPU cannot power itself off through secondary CPU power-off")]
    PrimaryCpuNotAllowed,
    /// The logical CPU index or firmware hardware identifier is invalid.
    #[error("invalid CPU identifier")]
    InvalidParameters,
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

cfg_select! {
    any(target_arch = "aarch64", target_arch = "riscv64") => {
        /// Firmware-backed per-CPU power-off and stopped-state query capability.
        ///
        /// Implemented only by architectures whose platform firmware provides
        /// self-stop and hardware power-state inspection (RISC-V SBI HSM and
        /// AArch64 PSCI). Architectures without this capability do not implement
        /// this trait.
        pub(crate) trait CpuOffArch: ArchTrait {
            /// Powers off the calling CPU through platform firmware.
            ///
            /// Never returns on success. Returns an error only if firmware
            /// rejects the request.
            ///
            /// # Safety
            /// Local interrupts must be masked on the calling CPU, runtime
            /// participation (scheduler, IRQ, timer, TLB) must have ended, and
            /// no live stack frames may expect execution to continue.
            unsafe fn cpu_off_current() -> CpuOffError;

            /// Queries the firmware-reported power state of hardware CPU `hartid`.
            fn cpu_power_state(hartid: usize) -> Result<CpuPowerState, CpuOffError>;
        }

        unsafe fn arch_cpu_off_current() -> CpuOffError {
            // SAFETY: caller upholds `cpu_off_current` preconditions.
            unsafe { <Arch as CpuOffArch>::cpu_off_current() }
        }

        fn arch_cpu_power_state(hartid: usize) -> Result<CpuPowerState, CpuOffError> {
            <Arch as CpuOffArch>::cpu_power_state(hartid)
        }
    }
    _ => {
        unsafe fn arch_cpu_off_current() -> CpuOffError {
            CpuOffError::NotSupported
        }

        fn arch_cpu_power_state(_hartid: usize) -> Result<CpuPowerState, CpuOffError> {
            Err(CpuOffError::NotSupported)
        }
    }
}

/// Requests platform firmware to power off the calling CPU.
///
/// On success, firmware takes ownership of this CPU and this function never
/// returns. Returns a [`CpuOffError`] if local interrupts are enabled, the
/// architecture does not support CPU power-off, or firmware rejects the call.
///
/// # Safety
/// The calling CPU must be a secondary CPU that has withdrawn from scheduler,
/// IRQ, timer, and TLB participation. No live stack frames or drop guards on
/// this CPU may rely on executing after this call succeeds.
pub unsafe fn cpu_off_current() -> CpuOffError {
    if ax_cpu::interrupt::irqs_enabled() {
        return CpuOffError::IrqsEnabled;
    }
    // SAFETY: local interrupts were verified masked above, and the caller
    // guarantees all runtime participation has ended.
    unsafe { arch_cpu_off_current() }
}

/// Queries the firmware-reported power state of logical CPU `cpu_idx`.
pub fn secondary_cpu_power_state(cpu_idx: usize) -> Result<CpuPowerState, CpuOffError> {
    let target = crate::smp::runtime_cpu_target(cpu_idx).map_err(|error| match error {
        crate::smp::RuntimeCpuTargetError::Missing
        | crate::smp::RuntimeCpuTargetError::IndexMismatch => CpuOffError::InvalidParameters,
    })?;
    arch_cpu_power_state(target.hardware_id())
}
