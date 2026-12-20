//! Secondary CPU startup lifecycle and platform power controls.

use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

const NO_ACTIVE_SECONDARY_CPU: usize = usize::MAX;
static ACTIVE_SECONDARY_CPU: SecondaryCpuOwner = SecondaryCpuOwner::new();

pub use someboot::power::CpuOnError;
#[cfg(not(target_arch = "loongarch64"))]
pub use someboot::power::{reset, shutdown};

/// Requests a system reset through the platform firmware.
#[cfg(target_arch = "loongarch64")]
pub fn reset() -> ! {
    log::info!("Resetting system...");
    someboot::power::reset()
}

/// Requests a system shutdown through the platform firmware.
#[cfg(target_arch = "loongarch64")]
pub fn shutdown() -> ! {
    log::info!("Shutting down system...");
    someboot::power::shutdown()
}

/// Starts one secondary CPU without waiting for it to reach the common entry.
///
/// The returned handle is the unique owner of the in-flight startup. Call
/// [`SecondaryCpuStartup::status`] until it reports
/// [`SecondaryCpuStartupStatus::Alive`], then call
/// [`SecondaryCpuStartup::release`] to let the CPU enter the OS runtime.
///
/// Dropping an incomplete handle does not cancel the hardware request or
/// release the startup owner. A late secondary may still be executing through
/// a shared architecture trampoline, so another CPU cannot safely reuse that
/// transport state. There is deliberately no retry or cancellation operation.
///
/// # Errors
///
/// Returns [`CpuOnError::StartupInProgress`] if another secondary startup owns
/// the shared transport lifecycle. Architecture firmware and transport errors
/// are returned after the per-CPU state has been published as kicked; such an
/// error is terminal for this boot and keeps the startup owner claimed.
pub fn start_secondary_cpu(cpu_idx: usize) -> Result<SecondaryCpuStartup, CpuOnError> {
    if cpu_idx == NO_ACTIVE_SECONDARY_CPU || crate::POST_PAGING.get().is_none() {
        return Err(CpuOnError::InvalidParameters);
    }
    #[cfg(target_arch = "x86_64")]
    let tsc_hz = crate::timer::tsc_frequency();

    ACTIVE_SECONDARY_CPU
        .try_claim(cpu_idx)
        .map_err(|active_logical_cpu| CpuOnError::StartupInProgress {
            requested_logical_cpu: cpu_idx,
            active_logical_cpu,
        })?;

    let Some(target) = someboot::power::secondary_boot_target(cpu_idx) else {
        ACTIVE_SECONDARY_CPU
            .release(cpu_idx)
            .expect("the validating CPU must own the secondary startup");
        return Err(CpuOnError::InvalidParameters);
    };
    let hardware_id = target.hardware_id();

    if let Err(error) = prepare_secondary_boot(cpu_idx) {
        ACTIVE_SECONDARY_CPU
            .release(cpu_idx)
            .expect("the preparing CPU must own the secondary startup");
        return Err(prepare_error(cpu_idx, hardware_id, error));
    }

    // Once the architecture request begins, failure cannot prove that the
    // target CPU did not consume shared trampoline state. Keep the owner
    // claimed on error so a later startup cannot overwrite it.
    // SAFETY: this caller holds the transport and has published KICKED. The
    // transport remains held until the secondary arrives and is released.
    unsafe {
        target.kick(
            #[cfg(target_arch = "x86_64")]
            tsc_hz,
        )?
    };
    Ok(SecondaryCpuStartup {
        logical_cpu: cpu_idx,
        hardware_id,
    })
}

/// Unique ownership of one in-flight secondary CPU startup.
///
/// This handle is intentionally neither `Clone` nor `Copy`. Dropping it before
/// [`release`](Self::release) abandons the boot attempt without making shared
/// architecture startup state reusable.
#[derive(Debug)]
#[must_use = "an in-flight secondary CPU must be observed and explicitly released"]
pub struct SecondaryCpuStartup {
    logical_cpu: usize,
    hardware_id: usize,
}

impl SecondaryCpuStartup {
    /// Returns the dense logical CPU index owned by this startup.
    pub const fn logical_cpu(&self) -> usize {
        self.logical_cpu
    }

    /// Returns the firmware or hardware CPU ID targeted by this startup.
    pub const fn hardware_id(&self) -> usize {
        self.hardware_id
    }

    /// Observes whether the secondary has reached the platform entry.
    ///
    /// This query is side-effect free. In particular, observing
    /// [`SecondaryCpuStartupStatus::Alive`] does not release the CPU into the
    /// OS runtime.
    ///
    /// # Panics
    ///
    /// Panics if the per-CPU boot state no longer belongs to this live handle.
    /// That indicates an internal lifecycle invariant violation.
    pub fn status(&self) -> SecondaryCpuStartupStatus {
        match secondary_boot_status(self.logical_cpu).unwrap_or_else(|error| {
            panic!(
                "cannot observe logical CPU {} (hardware ID {:#x}): {error}",
                self.logical_cpu, self.hardware_id
            )
        }) {
            CpuBootStatus::WaitingForAlive => SecondaryCpuStartupStatus::WaitingForAlive,
            CpuBootStatus::Alive => SecondaryCpuStartupStatus::Alive,
        }
    }

    /// Releases an alive secondary CPU into the OS runtime.
    ///
    /// The handle is consumed so the startup owner can be released exactly
    /// once. Call [`status`](Self::status) first and release only after it
    /// reports [`SecondaryCpuStartupStatus::Alive`].
    ///
    /// # Errors
    ///
    /// Returns [`CpuOnError::NotAlive`] if the secondary has not reached the
    /// common entry. The startup remains claimed and cannot be retried.
    pub fn release(self) -> Result<(), CpuOnError> {
        ACTIVE_SECONDARY_CPU
            .ensure_owned(self.logical_cpu)
            .map_err(|active_logical_cpu| {
                CpuOnError::Other(anyhow::anyhow!(
                    "cannot release logical CPU {} (hardware ID {:#x}) while startup owner is \
                     {:#x}",
                    self.logical_cpu,
                    self.hardware_id,
                    active_logical_cpu
                ))
            })?;
        release_secondary_boot(self.logical_cpu).map_err(|error| match error {
            CpuBootPrepareError::UnexpectedState { .. } => CpuOnError::NotAlive {
                logical_cpu: self.logical_cpu,
                hardware_id: self.hardware_id,
            },
            CpuBootPrepareError::Missing { .. } => CpuOnError::InvalidParameters,
        })?;
        ACTIVE_SECONDARY_CPU
            .release(self.logical_cpu)
            .map_err(|active_logical_cpu| {
                CpuOnError::Other(anyhow::anyhow!(
                    "released logical CPU {} (hardware ID {:#x}) while startup owner was {:#x}",
                    self.logical_cpu,
                    self.hardware_id,
                    active_logical_cpu
                ))
            })
    }
}

/// Non-blocking observation of a secondary CPU startup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SecondaryCpuStartupStatus {
    /// The architecture request was sent, but the CPU has not reached the
    /// platform entry.
    WaitingForAlive,
    /// The CPU reached the platform entry and is waiting for release.
    Alive,
}

fn prepare_error(logical_cpu: usize, hardware_id: usize, error: CpuBootPrepareError) -> CpuOnError {
    CpuOnError::Other(anyhow::anyhow!(
        "cannot kick logical CPU {logical_cpu} (hardware ID {hardware_id:#x}): {error}"
    ))
}

struct SecondaryCpuOwner {
    active_cpu: AtomicUsize,
}

impl SecondaryCpuOwner {
    const fn new() -> Self {
        Self {
            active_cpu: AtomicUsize::new(NO_ACTIVE_SECONDARY_CPU),
        }
    }

    fn try_claim(&self, logical_cpu: usize) -> Result<(), usize> {
        self.active_cpu
            .compare_exchange(
                NO_ACTIVE_SECONDARY_CPU,
                logical_cpu,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| ())
    }

    #[cfg(test)]
    fn active_cpu(&self) -> Option<usize> {
        match self.active_cpu.load(Ordering::Acquire) {
            NO_ACTIVE_SECONDARY_CPU => None,
            logical_cpu => Some(logical_cpu),
        }
    }

    fn release(&self, logical_cpu: usize) -> Result<(), usize> {
        self.active_cpu
            .compare_exchange(
                logical_cpu,
                NO_ACTIVE_SECONDARY_CPU,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| ())
    }

    fn ensure_owned(&self, logical_cpu: usize) -> Result<(), usize> {
        let active_logical_cpu = self.active_cpu.load(Ordering::Acquire);
        if active_logical_cpu == logical_cpu {
            Ok(())
        } else {
            Err(active_logical_cpu)
        }
    }
}

const CPU_BOOT_DEAD: u32 = 0;
const CPU_BOOT_KICKED: u32 = 1;
const CPU_BOOT_ALIVE: u32 = 2;
const CPU_BOOT_SHOULD_ONLINE: u32 = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CpuBootStatus {
    WaitingForAlive,
    Alive,
}

/// Per-CPU synchronization owned by the generic secondary-boot core.
///
/// This object is deliberately separate from [`someboot::smp::PerCpuMeta`]. Metadata is an
/// immutable trampoline ABI after publication, while this object is the sole
/// mutable owner of the `DEAD -> KICKED -> ALIVE -> SHOULD_ONLINE` handshake.
#[repr(C)]
pub(crate) struct CpuBootSync {
    state: AtomicU32,
}

impl CpuBootSync {
    const fn new() -> Self {
        Self {
            state: AtomicU32::new(CPU_BOOT_DEAD),
        }
    }

    fn prepare_kick(&self) -> Result<(), CpuBootPrepareError> {
        self.state
            .compare_exchange(
                CPU_BOOT_DEAD,
                CPU_BOOT_KICKED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| ())
            .map_err(|state| CpuBootPrepareError::UnexpectedState { state })
    }

    fn report_alive(&self) -> Result<(), CpuBootPrepareError> {
        self.state
            .compare_exchange(
                CPU_BOOT_KICKED,
                CPU_BOOT_ALIVE,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| ())
            .map_err(|state| CpuBootPrepareError::UnexpectedState { state })
    }

    fn status(&self) -> Result<CpuBootStatus, CpuBootPrepareError> {
        match self.state.load(Ordering::Acquire) {
            CPU_BOOT_KICKED => Ok(CpuBootStatus::WaitingForAlive),
            CPU_BOOT_ALIVE => Ok(CpuBootStatus::Alive),
            state => Err(CpuBootPrepareError::UnexpectedState { state }),
        }
    }

    fn release_alive(&self) -> Result<(), CpuBootPrepareError> {
        self.state
            .compare_exchange(
                CPU_BOOT_ALIVE,
                CPU_BOOT_SHOULD_ONLINE,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| ())
            .map_err(|state| CpuBootPrepareError::UnexpectedState { state })
    }

    fn wait_until_released(&self) {
        while self.state.load(Ordering::Acquire) != CPU_BOOT_SHOULD_ONLINE {
            core::hint::spin_loop();
        }
    }

    #[cfg(test)]
    fn state(&self) -> u32 {
        self.state.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub(crate) enum CpuBootPrepareError {
    #[error("logical CPU {cpu_index} has no published boot synchronization")]
    Missing { cpu_index: usize },
    #[error("CPU boot synchronization is in unexpected state {state}")]
    UnexpectedState { state: u32 },
}

#[ax_percpu::def_percpu]
static CPU_BOOT_SYNC: CpuBootSync = CpuBootSync::new();

fn cpu_boot_sync(index: usize) -> Option<&'static CpuBootSync> {
    let index = cpu_local::CpuIndex::try_from(index).ok()?;
    let area = ax_percpu::area(index).ok()?;
    // SAFETY: the frozen layout constructs this object in permanent storage.
    // Both CPUs use shared access to its atomic state. A secondary does not
    // need to have installed its CPU-local register to report arrival.
    Some(unsafe { CPU_BOOT_SYNC.remote_ptr(area).as_ref() })
}

fn prepare_secondary_boot(cpu_index: usize) -> Result<(), CpuBootPrepareError> {
    cpu_boot_sync(cpu_index)
        .ok_or(CpuBootPrepareError::Missing { cpu_index })?
        .prepare_kick()
}

fn secondary_boot_status(cpu_index: usize) -> Result<CpuBootStatus, CpuBootPrepareError> {
    cpu_boot_sync(cpu_index)
        .ok_or(CpuBootPrepareError::Missing { cpu_index })?
        .status()
}

fn release_secondary_boot(cpu_index: usize) -> Result<(), CpuBootPrepareError> {
    release_secondary_boot_from(cpu_boot_sync(cpu_index), cpu_index)
}

fn release_secondary_boot_from(
    sync: Option<&CpuBootSync>,
    cpu_index: usize,
) -> Result<(), CpuBootPrepareError> {
    sync.ok_or(CpuBootPrepareError::Missing { cpu_index })?
        .release_alive()
}

pub(crate) fn synchronize_secondary_boot(cpu_index: usize) {
    let sync = cpu_boot_sync(cpu_index)
        .unwrap_or_else(|| panic!("missing boot synchronization for CPU {cpu_index}"));
    sync.report_alive().unwrap_or_else(|error| {
        panic!("CPU {cpu_index} reported alive from an invalid boot state: {error}")
    });
    sync.wait_until_released();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_sync_release_requires_the_matching_cpu_to_report_alive() {
        let first = CpuBootSync::new();
        let second = CpuBootSync::new();

        first.prepare_kick().unwrap();
        second.prepare_kick().unwrap();
        second.report_alive().unwrap();

        assert_eq!(
            first.release_alive(),
            Err(CpuBootPrepareError::UnexpectedState {
                state: CPU_BOOT_KICKED
            })
        );
        second.release_alive().unwrap();
        assert_eq!(first.state(), CPU_BOOT_KICKED);
        assert_eq!(second.state(), CPU_BOOT_SHOULD_ONLINE);
    }

    #[test]
    fn boot_sync_observation_does_not_release_an_alive_cpu() {
        let sync = CpuBootSync::new();

        sync.prepare_kick().unwrap();
        assert_eq!(sync.status(), Ok(CpuBootStatus::WaitingForAlive));

        sync.report_alive().unwrap();
        assert_eq!(sync.status(), Ok(CpuBootStatus::Alive));
        assert_eq!(sync.state(), CPU_BOOT_ALIVE);
    }

    #[test]
    fn boot_sync_rejects_a_cpu_already_released_to_online_startup() {
        let sync = CpuBootSync::new();
        sync.prepare_kick().unwrap();
        sync.report_alive().unwrap();
        sync.release_alive().unwrap();

        assert_eq!(
            sync.prepare_kick(),
            Err(CpuBootPrepareError::UnexpectedState {
                state: CPU_BOOT_SHOULD_ONLINE
            })
        );
    }

    #[test]
    fn boot_sync_rejects_alive_before_the_cpu_is_kicked() {
        let sync = CpuBootSync::new();

        assert_eq!(
            sync.report_alive(),
            Err(CpuBootPrepareError::UnexpectedState {
                state: CPU_BOOT_DEAD
            })
        );
    }

    #[test]
    fn releasing_an_unpublished_cpu_returns_a_typed_error() {
        assert_eq!(
            release_secondary_boot_from(None, usize::MAX),
            Err(CpuBootPrepareError::Missing {
                cpu_index: usize::MAX
            })
        );
    }

    #[test]
    fn active_secondary_cpu_rejects_a_second_start_without_spinning() {
        let owner = SecondaryCpuOwner::new();

        assert_eq!(owner.try_claim(1), Ok(()));
        assert_eq!(owner.try_claim(2), Err(1));
    }

    #[test]
    fn active_secondary_cpu_is_released_only_explicitly() {
        let owner = SecondaryCpuOwner::new();

        owner.try_claim(1).unwrap();
        assert_eq!(owner.active_cpu(), Some(1));
        assert_eq!(owner.ensure_owned(2), Err(1));
        assert_eq!(owner.release(2), Err(1));
        assert_eq!(owner.active_cpu(), Some(1));

        owner.release(1).unwrap();
        assert_eq!(owner.active_cpu(), None);
        assert_eq!(owner.try_claim(2), Ok(()));
    }

    #[test]
    fn dropping_an_incomplete_handle_keeps_the_transport_claimed() {
        const LOGICAL_CPU: usize = 17;
        ACTIVE_SECONDARY_CPU.try_claim(LOGICAL_CPU).unwrap();

        let startup = SecondaryCpuStartup {
            logical_cpu: LOGICAL_CPU,
            hardware_id: 0x11,
        };
        drop(startup);

        assert_eq!(ACTIVE_SECONDARY_CPU.active_cpu(), Some(LOGICAL_CPU));
        assert_eq!(ACTIVE_SECONDARY_CPU.try_claim(18), Err(LOGICAL_CPU));
        ACTIVE_SECONDARY_CPU.release(LOGICAL_CPU).unwrap();
    }
}
