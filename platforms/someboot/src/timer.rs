//! System timer abstraction and deadline programming.

use core::time::Duration;

use crate::ArchTrait;
#[cfg(not(target_arch = "x86_64"))]
use crate::SystimerArch;

const NANOS_PER_SEC: u64 = 1_000_000_000;

/// Hardware counter contract exposed to the platform scheduler clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CounterStability {
    /// Every runtime CPU observes one synchronized system counter.
    Stable,
    /// The counter is CPU-local and requires per-CPU correction.
    Unstable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
/// Architectural timer selected for AArch64 kernel execution.
pub enum ArchTimerMode {
    /// EL1 physical timer (`CNTP`).
    El1Phys    = 0,
    /// EL1 virtual timer (`CNTV`).
    El1Virt    = 1,
    /// EL2 hypervisor physical timer (`CNTHP`).
    El2HypPhys = 2,
}

impl ArchTimerMode {
    /// Decodes a stored wire value, mapping unknown values to
    /// [`ArchTimerMode::El1Phys`].
    pub const fn from_raw(raw: u8) -> Self {
        match raw {
            1 => Self::El1Virt,
            2 => Self::El2HypPhys,
            _ => Self::El1Phys,
        }
    }
}

static mut ARCH_TIMER_MODE: u8 = ArchTimerMode::El1Phys as u8;

/// Selects the AArch64 timer mode for the current exception and firmware
/// environment.
///
/// A kernel running in EL2 uses the EL2 physical timer. An EL1 kernel uses the
/// EL1 physical timer when EL2 is available and the EL1 virtual timer
/// otherwise.
pub const fn select_aarch64_timer_mode(kernel_in_el2: bool, el2_available: bool) -> ArchTimerMode {
    if kernel_in_el2 {
        ArchTimerMode::El2HypPhys
    } else if el2_available {
        ArchTimerMode::El1Phys
    } else {
        ArchTimerMode::El1Virt
    }
}

/// Returns the FDT interrupt index for `mode`.
///
/// Values 1, 2, and 3 select the EL1 physical, EL1 virtual, and EL2 physical
/// timer interrupts respectively.
pub const fn aarch64_timer_irq_index(mode: ArchTimerMode) -> usize {
    match mode {
        ArchTimerMode::El1Phys => 1,
        ArchTimerMode::El1Virt => 2,
        ArchTimerMode::El2HypPhys => 3,
    }
}

/// Records the selected AArch64 timer mode for later boot and runtime queries.
///
/// The primary CPU must call this once before secondary CPUs start.
pub fn set_aarch64_timer_mode(mode: ArchTimerMode) {
    // Written once by the primary CPU during early boot before secondary CPUs run.
    unsafe { ARCH_TIMER_MODE = mode as u8 };
}

/// Returns the AArch64 timer mode recorded during early boot.
pub fn aarch64_timer_mode() -> ArchTimerMode {
    // After early boot this mode is read-only platform state.
    unsafe { ArchTimerMode::from_raw(ARCH_TIMER_MODE) }
}

#[cfg(any(target_arch = "aarch64", test))]
pub(crate) fn resume_masked_level_oneshot(
    program_comparator: impl FnOnce(),
    unmask_source: impl FnOnce(),
) {
    program_comparator();
    unmask_source();
}

/// Keeps platform clock-event deadlines ahead of the current raw counter.
#[cfg(any(
    target_arch = "aarch64",
    target_arch = "riscv32",
    target_arch = "riscv64",
    test
))]
pub(crate) fn next_cpu_timer_deadline(now: u64, requested: u64) -> u64 {
    requested.max(now.saturating_add(1))
}

#[cfg(any(target_arch = "riscv32", target_arch = "riscv64", test))]
pub(crate) mod riscv64_interval {
    /// Returns the SBI comparator value used to disarm a one-shot timer.
    pub(crate) const fn stopped_deadline() -> u64 {
        u64::MAX
    }
}

#[cfg(any(target_arch = "loongarch64", test))]
pub(crate) mod loongarch64_interval {
    const ALIGNMENT: usize = 4;
    const MIN_TICKS: usize = 4;

    /// Converts a relative interval to the bounded 4-tick value encoded by TCFG.
    pub(crate) fn aligned_ticks(interval_ticks: usize) -> usize {
        let max_aligned = usize::MAX - usize::MAX % ALIGNMENT;
        let clamped = interval_ticks.max(MIN_TICKS).min(max_aligned);
        (clamped + (ALIGNMENT - 1)) & !(ALIGNMENT - 1)
    }

    /// Returns the largest valid one-shot interval encoded by TCFG.
    pub(crate) const fn stopped_ticks() -> usize {
        usize::MAX & !(ALIGNMENT - 1)
    }
}

#[cfg(not(target_arch = "x86_64"))]
/// Returns the time elapsed since boot as a [`Duration`].
pub fn since_boot() -> Duration {
    elapsed()
}

/// Get the timer frequency in Hz.
#[inline]
#[cfg(not(target_arch = "x86_64"))]
pub fn freq() -> usize {
    crate::arch::Arch::systimer_freq()
}

/// Get the current timer tick count.
#[inline]
pub fn ticks() -> u64 {
    crate::arch::Arch::systimer_tick()
}

/// Reports whether scheduler users may sample the raw counter on any CPU.
#[inline]
#[cfg(not(target_arch = "x86_64"))]
pub fn scheduler_clock_stability() -> CounterStability {
    crate::arch::Arch::systimer_stability()
}

/// Convert ticks to Duration.
#[inline]
#[cfg(not(target_arch = "x86_64"))]
pub fn ticks_to_duration(ticks: u64) -> Duration {
    ticks_to_duration_at_frequency(ticks, freq())
}

/// Converts ticks using the counter frequency supplied by its owner.
#[inline]
pub fn ticks_to_duration_at_frequency(ticks: u64, freq: usize) -> Duration {
    if freq == 0 {
        return Duration::ZERO;
    }
    // ticks * 1_000_000_000 / freq
    // Use u128 to avoid overflow
    let nanos = (ticks as u128 * NANOS_PER_SEC as u128) / freq as u128;
    Duration::from_nanos(nanos as u64)
}

/// Convert Duration to ticks.
#[inline]
#[cfg(not(target_arch = "x86_64"))]
pub fn duration_to_ticks(duration: Duration) -> u64 {
    duration_to_ticks_at_frequency(duration, freq())
}

/// Converts a duration using the counter frequency supplied by its owner.
#[inline]
pub fn duration_to_ticks_at_frequency(duration: Duration, freq: usize) -> u64 {
    if freq == 0 {
        return 0;
    }
    // duration.as_nanos() * freq / 1_000_000_000
    // Use u128 to avoid overflow
    let ticks = (duration.as_nanos() * freq as u128) / NANOS_PER_SEC as u128;
    ticks as u64
}

/// Get the elapsed time since boot.
#[inline]
#[cfg(not(target_arch = "x86_64"))]
pub fn elapsed() -> Duration {
    ticks_to_duration(ticks())
}

#[cfg(test)]
mod tests {
    use core::cell::Cell;

    use super::*;

    #[test]
    fn el2_kernel_uses_hyp_physical_timer() {
        assert_eq!(
            select_aarch64_timer_mode(true, true),
            ArchTimerMode::El2HypPhys
        );
        assert_eq!(
            select_aarch64_timer_mode(true, false),
            ArchTimerMode::El2HypPhys
        );
    }

    #[test]
    fn el1_kernel_uses_physical_timer_when_el2_is_available() {
        assert_eq!(
            select_aarch64_timer_mode(false, true),
            ArchTimerMode::El1Phys
        );
    }

    #[test]
    fn el1_kernel_uses_virtual_timer_when_el2_is_unavailable() {
        assert_eq!(
            select_aarch64_timer_mode(false, false),
            ArchTimerMode::El1Virt
        );
    }

    #[test]
    fn timer_mode_maps_to_fdt_interrupt_index() {
        assert_eq!(aarch64_timer_irq_index(ArchTimerMode::El1Phys), 1);
        assert_eq!(aarch64_timer_irq_index(ArchTimerMode::El1Virt), 2);
        assert_eq!(aarch64_timer_irq_index(ArchTimerMode::El2HypPhys), 3);
    }

    #[test]
    fn masked_level_timer_replaces_the_comparator_before_unmask() {
        let step = Cell::new(0);

        resume_masked_level_oneshot(
            || assert_eq!(step.replace(1), 0),
            || assert_eq!(step.replace(2), 1),
        );

        assert_eq!(step.get(), 2);
    }

    #[test]
    fn riscv64_stopped_deadline_disarms_comparator() {
        assert_eq!(riscv64_interval::stopped_deadline(), u64::MAX);
    }

    #[test]
    fn loongarch64_interval_clamps_before_rounding() {
        assert_eq!(loongarch64_interval::aligned_ticks(1), 4);
        assert_eq!(loongarch64_interval::aligned_ticks(5), 8);
        assert_eq!(
            loongarch64_interval::aligned_ticks(usize::MAX),
            usize::MAX & !3
        );
        assert_eq!(loongarch64_interval::stopped_ticks(), usize::MAX & !3);
    }

    #[test]
    fn ticks_past_the_32_bit_boundary_keep_full_width() {
        let freq = 320_000_000;
        let boundary = 1u64 << 32;
        let duration = ticks_to_duration_at_frequency(boundary, freq);
        assert_eq!(duration.as_nanos(), 13_421_772_800);
        assert_eq!(duration_to_ticks_at_frequency(duration, freq), boundary);
    }

    #[test]
    fn clock_event_deadlines_remain_ahead_of_the_counter() {
        assert_eq!(next_cpu_timer_deadline(17, 23), 23);
        assert_eq!(next_cpu_timer_deadline(19, 8), 20);
        assert_eq!(next_cpu_timer_deadline(19, 19), 20);
        assert_eq!(next_cpu_timer_deadline(u64::MAX, 0), u64::MAX);
    }
}
