#[cfg(feature = "smp")]
use core::hint::spin_loop;

use ax_plat::power::PowerIf;
#[cfg(feature = "smp")]
use ax_plat::power::{CpuOffError, CpuPowerState};
#[cfg(feature = "smp")]
use somehal::power::{CpuOnError, SecondaryCpuStartupStatus};

#[cfg(feature = "smp")]
const CPU_ALIVE_TIMEOUT_SECONDS: usize = 10;

/// CPU release, system shutdown, and reset.
pub struct Power;

impl PowerIf for Power {
    /// Requests that the platform release the given CPU core.
    ///
    /// Where `cpu_id` is the logical CPU ID (0, 1, ..., N-1, N is the number of
    /// CPU cores on the platform).
    #[cfg(feature = "smp")]
    fn cpu_boot(cpu_id: usize) {
        start_secondary_cpu(cpu_id)
            .unwrap_or_else(|error| panic!("failed to start logical CPU {cpu_id}: {error}"));
    }

    #[cfg(feature = "smp")]
    unsafe fn cpu_off_current() -> CpuOffError {
        // SAFETY: the caller upholds the `PowerIf::cpu_off_current` safety
        // contract (secondary CPU, local IRQs masked, runtime participation
        // already ended), matching `somehal::power::stop_current_cpu`.
        map_cpu_off_error(unsafe { somehal::power::stop_current_cpu() })
    }

    #[cfg(feature = "smp")]
    fn cpu_power_state(cpu_id: usize) -> Result<CpuPowerState, CpuOffError> {
        somehal::power::secondary_cpu_power_state(cpu_id)
            .map(map_cpu_power_state)
            .map_err(map_cpu_off_error)
    }

    /// Shutdown the whole system.
    fn system_off() -> ! {
        somehal::power::shutdown()
    }

    /// Reset the whole system.
    fn system_reset() -> ! {
        somehal::power::reset()
    }

    /// Get the number of CPU cores available on this platform.
    fn cpu_num() -> usize {
        somehal::smp::cpu_count()
    }
}

#[cfg(feature = "smp")]
const fn map_cpu_power_state(state: somehal::power::CpuPowerState) -> CpuPowerState {
    match state {
        somehal::power::CpuPowerState::On => CpuPowerState::On,
        somehal::power::CpuPowerState::Stopped => CpuPowerState::Stopped,
        somehal::power::CpuPowerState::Transitioning => CpuPowerState::Transitioning,
    }
}

#[cfg(feature = "smp")]
const fn map_cpu_off_error(error: somehal::power::CpuOffError) -> CpuOffError {
    match error {
        somehal::power::CpuOffError::NotSupported => CpuOffError::NotSupported,
        somehal::power::CpuOffError::IrqsEnabled => CpuOffError::IrqsEnabled,
        somehal::power::CpuOffError::PrimaryCpuNotAllowed => CpuOffError::PrimaryCpuNotAllowed,
        somehal::power::CpuOffError::InvalidParameters => CpuOffError::InvalidCpu,
        somehal::power::CpuOffError::Denied => CpuOffError::Denied,
        somehal::power::CpuOffError::InvalidState => CpuOffError::InvalidState,
        somehal::power::CpuOffError::FirmwareError(code) => CpuOffError::FirmwareError(code),
    }
}

#[cfg(feature = "smp")]
fn start_secondary_cpu(cpu_id: usize) -> Result<(), CpuOnError> {
    let startup = somehal::power::start_secondary_cpu(cpu_id)?;
    let start = somehal::timer::ticks();
    let timeout_ticks = somehal::timer::freq().saturating_mul(CPU_ALIVE_TIMEOUT_SECONDS);

    loop {
        match startup.status() {
            SecondaryCpuStartupStatus::Alive => return startup.release(),
            SecondaryCpuStartupStatus::WaitingForAlive => {}
        }
        if somehal::timer::ticks().wrapping_sub(start) >= timeout_ticks {
            return Err(CpuOnError::AliveTimeout {
                logical_cpu: startup.logical_cpu(),
                hardware_id: startup.hardware_id(),
            });
        }
        spin_loop();
    }
}
