//! Secondary CPU startup lifecycle and platform power controls.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

const NO_ACTIVE_SECONDARY_CPU: usize = usize::MAX;
static ACTIVE_SECONDARY_CPU: SecondaryCpuOwner = SecondaryCpuOwner::new();

pub use someboot::power::{CpuOffError, CpuOnError, CpuPowerState};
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

/// Powers off the calling secondary CPU through platform firmware.
///
/// On success, firmware takes ownership of this CPU and this function never
/// returns. The per-CPU boot synchronization state remains `STOPPING` until
/// another CPU observes [`CpuPowerState::Stopped`] through
/// [`secondary_cpu_power_state`], preventing a concurrent
/// [`start_secondary_cpu`] from racing firmware teardown. If firmware rejects
/// the stop request, the per-CPU state is rolled back to online before
/// returning the error.
///
/// # Safety
/// The calling CPU must be a secondary CPU with local interrupts masked that
/// has already withdrawn from scheduler, IRQ, timer, and TLB participation. No
/// live stack frames or drop guards on this CPU may expect execution to
/// continue after firmware accepts the stop request.
pub unsafe fn stop_current_cpu() -> CpuOffError {
    // SAFETY: `stop_current_cpu_with` only invokes the firmware callback after
    // verifying local interrupts are masked, resolving a non-primary CPU, and
    // transitioning its `CpuBootSync` from `SHOULD_ONLINE` to `STOPPING`; the
    // caller guarantees runtime participation on this CPU has ended.
    stop_current_cpu_with(
        ax_cpu::interrupt::irqs_enabled(),
        crate::cpu::current_cpu_idx,
        cpu_boot_sync,
        || unsafe { someboot::power::cpu_off_current() },
    )
}

fn stop_current_cpu_with<'a>(
    irqs_enabled: bool,
    current_cpu_idx: impl FnOnce() -> Option<usize>,
    boot_sync_for: impl FnOnce(usize) -> Option<&'a CpuBootSync>,
    firmware_stop: impl FnOnce() -> CpuOffError,
) -> CpuOffError {
    if irqs_enabled {
        return CpuOffError::IrqsEnabled;
    }
    let Some(cpu_idx) = current_cpu_idx() else {
        return CpuOffError::InvalidParameters;
    };
    if cpu_idx == 0 {
        return CpuOffError::PrimaryCpuNotAllowed;
    }
    let Some(sync) = boot_sync_for(cpu_idx) else {
        return CpuOffError::InvalidParameters;
    };
    stop_cpu_with(sync, firmware_stop)
}

/// Queries the firmware-reported hardware power state of logical CPU `cpu_idx`.
///
/// When a secondary CPU that initiated [`stop_current_cpu`] is confirmed
/// [`CpuPowerState::Stopped`] by firmware for the same stop generation
/// observed before querying firmware, this query advances its boot
/// synchronization back to `DEAD` so a subsequent [`start_secondary_cpu`] may
/// restart it. If the per-CPU lifecycle state changed while firmware was
/// queried, the stale sample is discarded and [`CpuPowerState::Transitioning`]
/// is returned instead.
pub fn secondary_cpu_power_state(cpu_idx: usize) -> Result<CpuPowerState, CpuOffError> {
    query_power_state_with(cpu_boot_sync(cpu_idx), || {
        someboot::power::secondary_cpu_power_state(cpu_idx)
    })
}

fn query_power_state_with(
    sync: Option<&CpuBootSync>,
    query_firmware: impl FnOnce() -> Result<CpuPowerState, CpuOffError>,
) -> Result<CpuPowerState, CpuOffError> {
    let before = sync.map(CpuBootSync::snapshot);
    let firmware_state = query_firmware()?;
    let Some((sync, before)) = sync.zip(before) else {
        return Ok(firmware_state);
    };
    Ok(sync.reconcile_power_state(before, firmware_state))
}

fn stop_cpu_with(sync: &CpuBootSync, firmware_stop: impl FnOnce() -> CpuOffError) -> CpuOffError {
    let Ok(stopping) = sync.prepare_stop() else {
        return CpuOffError::InvalidState;
    };
    let error = firmware_stop();
    sync.abort_stop(stopping)
        .expect("a CPU whose firmware stop returned must still own STOPPING state");
    error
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
const CPU_BOOT_STOPPING: u32 = 4;

const CPU_BOOT_PHASE_BITS: u32 = 4;
const CPU_BOOT_PHASE_MASK: u64 = (1 << CPU_BOOT_PHASE_BITS) - 1;
const CPU_BOOT_GEN_MASK: u64 = u64::MAX >> CPU_BOOT_PHASE_BITS;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CpuBootSnapshot {
    raw: u64,
}

impl CpuBootSnapshot {
    const fn new(generation: u64, phase: u32) -> Self {
        Self {
            raw: ((generation & CPU_BOOT_GEN_MASK) << CPU_BOOT_PHASE_BITS)
                | ((phase as u64) & CPU_BOOT_PHASE_MASK),
        }
    }

    const fn phase(self) -> u32 {
        (self.raw & CPU_BOOT_PHASE_MASK) as u32
    }

    const fn generation(self) -> u64 {
        self.raw >> CPU_BOOT_PHASE_BITS
    }

    const fn with_phase(self, phase: u32) -> Self {
        Self::new(self.generation(), phase)
    }

    const fn next_generation(self, phase: u32) -> Self {
        Self::new(self.generation().wrapping_add(1), phase)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CpuBootStatus {
    WaitingForAlive,
    Alive,
}

/// Per-CPU synchronization owned by the generic secondary-boot core.
///
/// This object is deliberately separate from [`someboot::smp::PerCpuMeta`]. Metadata is an
/// immutable trampoline ABI after publication, while this object is the sole
/// mutable owner of the `DEAD -> KICKED -> ALIVE -> SHOULD_ONLINE -> STOPPING -> DEAD`
/// lifecycle handshake.
///
/// The upper 60 bits store a monotonically incremented stop generation and the
/// lower 4 bits store the lifecycle phase. Every `SHOULD_ONLINE -> STOPPING`
/// transition advances the generation so concurrent firmware power-state
/// queries can only reclaim the exact `STOPPING` generation they sampled before
/// calling into firmware.
#[repr(C)]
pub(crate) struct CpuBootSync {
    state: AtomicU64,
}

impl CpuBootSync {
    const fn new() -> Self {
        Self {
            state: AtomicU64::new(CpuBootSnapshot::new(0, CPU_BOOT_DEAD).raw),
        }
    }

    fn snapshot(&self) -> CpuBootSnapshot {
        CpuBootSnapshot {
            raw: self.state.load(Ordering::Acquire),
        }
    }

    fn transition_same_generation(&self, from: u32, to: u32) -> Result<(), CpuBootPrepareError> {
        let current = self.snapshot();
        if current.phase() != from {
            return Err(CpuBootPrepareError::UnexpectedState {
                state: current.phase(),
            });
        }
        self.state
            .compare_exchange(
                current.raw,
                current.with_phase(to).raw,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| ())
            .map_err(|raw| CpuBootPrepareError::UnexpectedState {
                state: CpuBootSnapshot { raw }.phase(),
            })
    }

    fn prepare_kick(&self) -> Result<(), CpuBootPrepareError> {
        self.transition_same_generation(CPU_BOOT_DEAD, CPU_BOOT_KICKED)
    }

    fn report_alive(&self) -> Result<(), CpuBootPrepareError> {
        self.transition_same_generation(CPU_BOOT_KICKED, CPU_BOOT_ALIVE)
    }

    fn status(&self) -> Result<CpuBootStatus, CpuBootPrepareError> {
        match self.snapshot().phase() {
            CPU_BOOT_KICKED => Ok(CpuBootStatus::WaitingForAlive),
            CPU_BOOT_ALIVE => Ok(CpuBootStatus::Alive),
            state => Err(CpuBootPrepareError::UnexpectedState { state }),
        }
    }

    fn release_alive(&self) -> Result<(), CpuBootPrepareError> {
        self.transition_same_generation(CPU_BOOT_ALIVE, CPU_BOOT_SHOULD_ONLINE)
    }

    fn prepare_stop(&self) -> Result<CpuBootSnapshot, CpuBootPrepareError> {
        let current = self.snapshot();
        if current.phase() != CPU_BOOT_SHOULD_ONLINE {
            return Err(CpuBootPrepareError::UnexpectedState {
                state: current.phase(),
            });
        }
        let stopping = current.next_generation(CPU_BOOT_STOPPING);
        self.state
            .compare_exchange(
                current.raw,
                stopping.raw,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| stopping)
            .map_err(|raw| CpuBootPrepareError::UnexpectedState {
                state: CpuBootSnapshot { raw }.phase(),
            })
    }

    fn abort_stop(&self, stopping: CpuBootSnapshot) -> Result<(), CpuBootPrepareError> {
        self.state
            .compare_exchange(
                stopping.raw,
                stopping.with_phase(CPU_BOOT_SHOULD_ONLINE).raw,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| ())
            .map_err(|raw| CpuBootPrepareError::UnexpectedState {
                state: CpuBootSnapshot { raw }.phase(),
            })
    }

    fn reconcile_power_state(
        &self,
        before: CpuBootSnapshot,
        firmware_state: CpuPowerState,
    ) -> CpuPowerState {
        match before.phase() {
            CPU_BOOT_STOPPING => match firmware_state {
                CpuPowerState::Stopped => {
                    let reclaimed = before.with_phase(CPU_BOOT_DEAD);
                    if self
                        .state
                        .compare_exchange(
                            before.raw,
                            reclaimed.raw,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        CpuPowerState::Stopped
                    } else {
                        CpuPowerState::Transitioning
                    }
                }
                CpuPowerState::On | CpuPowerState::Transitioning => CpuPowerState::Transitioning,
            },
            CPU_BOOT_KICKED | CPU_BOOT_ALIVE | CPU_BOOT_SHOULD_ONLINE => match firmware_state {
                CpuPowerState::Stopped => CpuPowerState::Transitioning,
                state => {
                    if self.snapshot() == before {
                        state
                    } else {
                        CpuPowerState::Transitioning
                    }
                }
            },
            CPU_BOOT_DEAD => {
                if self.snapshot() == before {
                    firmware_state
                } else {
                    CpuPowerState::Transitioning
                }
            }
            _ => CpuPowerState::Transitioning,
        }
    }

    fn wait_until_released(&self) {
        while self.snapshot().phase() != CPU_BOOT_SHOULD_ONLINE {
            core::hint::spin_loop();
        }
    }

    #[cfg(test)]
    fn state(&self) -> u32 {
        self.snapshot().phase()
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

    #[test]
    fn boot_sync_allows_restart_only_after_firmware_confirms_stopped() {
        let sync = CpuBootSync::new();

        sync.prepare_kick().unwrap();
        sync.report_alive().unwrap();
        sync.release_alive().unwrap();

        sync.prepare_stop().unwrap();
        assert_eq!(sync.state(), CPU_BOOT_STOPPING);
        assert_eq!(
            sync.prepare_kick(),
            Err(CpuBootPrepareError::UnexpectedState {
                state: CPU_BOOT_STOPPING,
            })
        );
        assert_eq!(
            query_power_state_with(Some(&sync), || Ok(CpuPowerState::On)),
            Ok(CpuPowerState::Transitioning)
        );
        assert_eq!(sync.state(), CPU_BOOT_STOPPING);

        assert_eq!(
            query_power_state_with(Some(&sync), || Ok(CpuPowerState::Stopped)),
            Ok(CpuPowerState::Stopped)
        );
        assert_eq!(sync.state(), CPU_BOOT_DEAD);
        // Repeated observation after reclamation stays idempotent.
        assert_eq!(
            query_power_state_with(Some(&sync), || Ok(CpuPowerState::Stopped)),
            Ok(CpuPowerState::Stopped)
        );

        // A subsequent boot cycle succeeds cleanly from DEAD.
        sync.prepare_kick().unwrap();
        sync.report_alive().unwrap();
        sync.release_alive().unwrap();
        assert_eq!(sync.state(), CPU_BOOT_SHOULD_ONLINE);
    }

    #[test]
    fn stop_preconditions_reject_enabled_irqs_before_querying_cpu() {
        assert_eq!(
            stop_current_cpu_with(
                true,
                || panic!("current CPU index must not be queried while IRQs are enabled"),
                |_| panic!("boot sync must not be looked up while IRQs are enabled"),
                || panic!("firmware stop must not run while IRQs are enabled"),
            ),
            CpuOffError::IrqsEnabled
        );
    }

    #[test]
    fn stop_preconditions_reject_primary_and_invalid_cpu_indices() {
        assert_eq!(
            stop_current_cpu_with(
                false,
                || None,
                |_| panic!("boot sync must not be looked up when current CPU is unknown"),
                || panic!("firmware stop must not run when current CPU is unknown"),
            ),
            CpuOffError::InvalidParameters
        );

        assert_eq!(
            stop_current_cpu_with(
                false,
                || Some(0),
                |_| panic!("boot sync must not be looked up for primary CPU 0"),
                || panic!("firmware stop must not run for primary CPU 0"),
            ),
            CpuOffError::PrimaryCpuNotAllowed
        );

        assert_eq!(
            stop_current_cpu_with(
                false,
                || Some(usize::MAX),
                |idx| {
                    assert_eq!(idx, usize::MAX);
                    None
                },
                || panic!("firmware stop must not run when boot sync slot is missing"),
            ),
            CpuOffError::InvalidParameters
        );
    }

    #[test]
    fn stop_entry_rejects_invalid_phase_and_rolls_back_same_generation_on_denial() {
        let sync = CpuBootSync::new();

        assert_eq!(
            stop_current_cpu_with(
                false,
                || Some(1),
                |idx| {
                    assert_eq!(idx, 1);
                    Some(&sync)
                },
                || panic!("firmware stop must not run from DEAD"),
            ),
            CpuOffError::InvalidState
        );
        assert_eq!(sync.state(), CPU_BOOT_DEAD);

        sync.prepare_kick().unwrap();
        sync.report_alive().unwrap();
        sync.release_alive().unwrap();
        let before = sync.snapshot();

        assert_eq!(
            stop_current_cpu_with(
                false,
                || Some(1),
                |idx| {
                    assert_eq!(idx, 1);
                    Some(&sync)
                },
                || {
                    let stopping = sync.snapshot();
                    assert_eq!(stopping.phase(), CPU_BOOT_STOPPING);
                    assert_eq!(stopping.generation(), before.generation() + 1);
                    CpuOffError::Denied
                },
            ),
            CpuOffError::Denied
        );
        let after = sync.snapshot();
        assert_eq!(after.phase(), CPU_BOOT_SHOULD_ONLINE);
        assert_eq!(after.generation(), before.generation() + 1);
    }

    #[test]
    fn failed_firmware_stop_rolls_back_stopping_state_to_online() {
        let sync = CpuBootSync::new();
        sync.prepare_kick().unwrap();
        sync.report_alive().unwrap();
        sync.release_alive().unwrap();

        assert_eq!(
            stop_cpu_with(&sync, || CpuOffError::Denied),
            CpuOffError::Denied
        );
        assert_eq!(sync.state(), CPU_BOOT_SHOULD_ONLINE);
        assert_eq!(
            sync.prepare_kick(),
            Err(CpuBootPrepareError::UnexpectedState {
                state: CPU_BOOT_SHOULD_ONLINE,
            })
        );
    }

    #[test]
    fn stop_rejects_cpus_not_released_online() {
        let dead = CpuBootSync::new();
        assert_eq!(
            stop_cpu_with(&dead, || panic!("firmware stop must not run from DEAD")),
            CpuOffError::InvalidState
        );
        assert_eq!(dead.state(), CPU_BOOT_DEAD);

        dead.prepare_kick().unwrap();
        assert_eq!(
            stop_cpu_with(&dead, || panic!("firmware stop must not run from KICKED")),
            CpuOffError::InvalidState
        );
        assert_eq!(dead.state(), CPU_BOOT_KICKED);
    }

    #[test]
    fn kicked_cpu_is_not_reported_stopped_before_firmware_transitions() {
        let sync = CpuBootSync::new();
        sync.prepare_kick().unwrap();

        assert_eq!(
            query_power_state_with(Some(&sync), || Ok(CpuPowerState::Stopped)),
            Ok(CpuPowerState::Transitioning)
        );
        assert_eq!(sync.state(), CPU_BOOT_KICKED);

        sync.report_alive().unwrap();
        assert_eq!(
            query_power_state_with(Some(&sync), || Ok(CpuPowerState::Stopped)),
            Ok(CpuPowerState::Transitioning)
        );
        assert_eq!(sync.state(), CPU_BOOT_ALIVE);
    }

    #[test]
    fn stale_stopped_query_cannot_reclaim_next_stop_generation() {
        let sync = CpuBootSync::new();

        // Round 1: bring CPU online and enter STOPPING.
        sync.prepare_kick().unwrap();
        sync.report_alive().unwrap();
        sync.release_alive().unwrap();
        sync.prepare_stop().unwrap();

        // Reader A samples round 1's STOPPING snapshot and obtains Stopped
        // from firmware, then stalls before reconciling.
        let stale_reader_a_snapshot = sync.snapshot();
        let stale_reader_a_result = CpuPowerState::Stopped;

        // Meanwhile reader B completes round 1 reclamation, restarts the CPU,
        // and the secondary begins round 2 stop without having entered firmware yet.
        assert_eq!(
            query_power_state_with(Some(&sync), || Ok(CpuPowerState::Stopped)),
            Ok(CpuPowerState::Stopped)
        );
        assert_eq!(sync.state(), CPU_BOOT_DEAD);

        sync.prepare_kick().unwrap();
        sync.report_alive().unwrap();
        sync.release_alive().unwrap();

        // Round 2 enters STOPPING inside `stop_cpu_with`; before round 2's
        // firmware stop returns Denied, reader A resumes with round 1's stale
        // Stopped sample. It must not reclaim round 2, must not unblock
        // `prepare_kick`, and round 2's rejection must roll back without panic.
        assert_eq!(
            stop_cpu_with(&sync, || {
                assert_eq!(
                    sync.reconcile_power_state(stale_reader_a_snapshot, stale_reader_a_result),
                    CpuPowerState::Transitioning
                );
                assert_eq!(sync.state(), CPU_BOOT_STOPPING);
                assert_eq!(
                    sync.prepare_kick(),
                    Err(CpuBootPrepareError::UnexpectedState {
                        state: CPU_BOOT_STOPPING,
                    })
                );
                CpuOffError::Denied
            }),
            CpuOffError::Denied
        );
        assert_eq!(sync.state(), CPU_BOOT_SHOULD_ONLINE);

        // Round 3: enter STOPPING again. A query whose firmware call is
        // interleaved by reclamation + restart + another stop must also return
        // Transitioning and leave the latest STOPPING generation intact until
        // a fresh Stopped sample arrives for that generation.
        sync.prepare_stop().unwrap();
        assert_eq!(
            query_power_state_with(Some(&sync), || {
                assert_eq!(
                    query_power_state_with(Some(&sync), || Ok(CpuPowerState::Stopped)),
                    Ok(CpuPowerState::Stopped)
                );
                sync.prepare_kick().unwrap();
                sync.report_alive().unwrap();
                sync.release_alive().unwrap();
                sync.prepare_stop().unwrap();
                Ok(CpuPowerState::Stopped)
            }),
            Ok(CpuPowerState::Transitioning)
        );
        assert_eq!(sync.state(), CPU_BOOT_STOPPING);
        assert_eq!(
            sync.prepare_kick(),
            Err(CpuBootPrepareError::UnexpectedState {
                state: CPU_BOOT_STOPPING,
            })
        );

        // Only a fresh Stopped observation for the current generation reclaims
        // STOPPING -> DEAD and allows the next startup.
        assert_eq!(
            query_power_state_with(Some(&sync), || Ok(CpuPowerState::Stopped)),
            Ok(CpuPowerState::Stopped)
        );
        assert_eq!(sync.state(), CPU_BOOT_DEAD);
        sync.prepare_kick().unwrap();
        assert_eq!(sync.state(), CPU_BOOT_KICKED);
    }
}
