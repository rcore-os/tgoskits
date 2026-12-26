//! Calibration and cross-CPU stability of the TSC used by the platform clock.

use core::{
    num::NonZeroU64,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_cpu::capability::{CpuId, Hypervisor};
use ax_lazyinit::OnceLock;
use log::warn;

use super::CounterStability;

const PIT_CHANNEL2_PORT: u16 = 0x42;
const PIT_COMMAND_PORT: u16 = 0x43;
const PIT_CONTROL_PORT: u16 = 0x61;
const PIT_CHANNEL2_GATE: u8 = 0x01;
const PIT_SPEAKER_ENABLE: u8 = 0x02;
const PIT_CHANNEL2_OUT: u8 = 0x20;
const PIT_MODE0_CHANNEL2: u8 = 0xb0;
const PIT_TICK_RATE_HZ: u64 = 1_193_182;
const TSC_PIT_CALIBRATION_MS: u64 = 50;
const TSC_PIT_MAX_POLL_COUNT: usize = 5_000_000;
const MIN_VALID_TSC_FREQ_HZ: u64 = 10_000_000;
const MAX_VALID_TSC_FREQ_HZ: u64 = 10_000_000_000;

struct Counter {
    frequency: NonZeroU64,
    adjustment: Option<u64>,
    reliable_virtual_tsc: bool,
    stable: AtomicBool,
}

static COUNTER: OnceLock<Counter> = OnceLock::new();

/// Calibrates the TSC and records the boot CPU's adjustment before SMP starts.
pub(super) fn initialize() {
    COUNTER.call_once(|| {
        let cpuid = CpuId::new();
        let freq = hypervisor_tsc_freq_hz(&cpuid)
            .or_else(|| cpuid_tsc_freq_hz(&cpuid))
            .or_else(pit_calibrate_tsc_freq_hz)
            .or_else(|| processor_base_freq_hz(&cpuid))
            .unwrap_or_else(|| {
                let fallback = 1_000_000_000;
                warn!("x86_64 TSC frequency unavailable, fallback to {fallback} Hz");
                fallback
            });
        let reliable_virtual_tsc = cpuid.get_hypervisor_info().is_some_and(|hypervisor| {
            matches!(hypervisor.identify(), Hypervisor::KVM | Hypervisor::QEMU)
        });
        let has_tsc_adjust = cpuid
            .get_extended_feature_info()
            .is_some_and(|info| info.has_tsc_adjust_msr());
        // SAFETY: this CPU advertises IA32_TSC_ADJUST when the MSR is read.
        let adjustment = has_tsc_adjust.then(|| unsafe { ax_cpu::timer::read_adjustment() });
        let cpu_count = crate::smp::cpu_count();
        let synchronization_trusted =
            adjustment.is_some() || cpu_count == 1 || reliable_virtual_tsc;
        let stable = classify_scheduler_counter(
            has_invariant_tsc(&cpuid) || reliable_virtual_tsc,
            cpu_count,
            synchronization_trusted,
        ) == CounterStability::Stable;
        Counter {
            frequency: NonZeroU64::new(freq).expect("calibrated TSC frequency must be nonzero"),
            adjustment,
            reliable_virtual_tsc,
            stable: AtomicBool::new(stable),
        }
    });
}

fn counter() -> &'static Counter {
    COUNTER.get().expect("x86_64 TSC is not initialized")
}

pub(super) fn frequency() -> NonZeroU64 {
    counter().frequency
}

pub(super) fn stability() -> CounterStability {
    if COUNTER
        .get()
        .is_some_and(|counter| counter.stable.load(Ordering::Acquire))
    {
        CounterStability::Stable
    } else {
        CounterStability::Unstable
    }
}

/// Checks each CPU before it is advertised to the scheduler clock.
pub(super) fn validate_current_cpu() {
    let counter = counter();
    let cpuid = CpuId::new();
    let cpu_count = crate::smp::cpu_count();
    let synchronization_trusted = match counter.adjustment {
        Some(boot_adjustment) => {
            let local_has_adjust = cpuid
                .get_extended_feature_info()
                .is_some_and(|info| info.has_tsc_adjust_msr());
            // SAFETY: a CPU that lacks IA32_TSC_ADJUST never takes the MSR read branch.
            local_has_adjust && unsafe { ax_cpu::timer::read_adjustment() } == boot_adjustment
        }
        None => cpu_count == 1 || counter.reliable_virtual_tsc,
    };

    if classify_scheduler_counter(
        has_invariant_tsc(&cpuid) || counter.reliable_virtual_tsc,
        cpu_count,
        synchronization_trusted,
    ) == CounterStability::Unstable
    {
        // A later CPU may invalidate cross-CPU stability. A successful check
        // must never clear an earlier failure.
        counter.stable.store(false, Ordering::Release);
    }
}

fn has_invariant_tsc(cpuid: &CpuId) -> bool {
    cpuid
        .get_advanced_power_mgmt_info()
        .is_some_and(|info| info.has_invariant_tsc())
}

const fn classify_scheduler_counter(
    rate_stable: bool,
    cpu_count: usize,
    synchronization_trusted: bool,
) -> CounterStability {
    if rate_stable && (cpu_count == 1 || synchronization_trusted) {
        CounterStability::Stable
    } else {
        CounterStability::Unstable
    }
}

fn valid_tsc_freq_hz(freq: u64) -> Option<u64> {
    (MIN_VALID_TSC_FREQ_HZ..=MAX_VALID_TSC_FREQ_HZ)
        .contains(&freq)
        .then_some(freq)
}

fn hypervisor_tsc_freq_hz(cpuid: &CpuId) -> Option<u64> {
    cpuid
        .get_hypervisor_info()
        .and_then(|hv| hv.tsc_frequency())
        .map(|khz| khz as u64 * 1_000)
        .and_then(valid_tsc_freq_hz)
}

fn cpuid_tsc_freq_hz(cpuid: &CpuId) -> Option<u64> {
    cpuid
        .get_tsc_info()
        .and_then(|info| {
            if let Some(freq) = info.tsc_frequency().and_then(valid_tsc_freq_hz) {
                return Some(freq);
            }

            let numerator = info.numerator();
            let denominator = info.denominator();
            if numerator == 0 || denominator == 0 {
                return None;
            }

            let base_hz = processor_base_freq_hz(cpuid)? as u128;
            let crystal_hz = base_hz * denominator as u128 / numerator as u128;
            Some((crystal_hz * numerator as u128 / denominator as u128) as u64)
        })
        .and_then(valid_tsc_freq_hz)
}

fn processor_base_freq_hz(cpuid: &CpuId) -> Option<u64> {
    cpuid
        .get_processor_frequency_info()
        .map(|pinfo| pinfo.processor_base_frequency() as u64 * 1_000_000)
        .and_then(valid_tsc_freq_hz)
}

fn pit_calibrate_tsc_freq_hz() -> Option<u64> {
    let latch = ((PIT_TICK_RATE_HZ * TSC_PIT_CALIBRATION_MS) / 1_000) as u16;

    unsafe {
        let control = x86::io::inb(PIT_CONTROL_PORT);
        x86::io::outb(
            PIT_CONTROL_PORT,
            (control & !PIT_SPEAKER_ENABLE) | PIT_CHANNEL2_GATE,
        );
        x86::io::outb(PIT_COMMAND_PORT, PIT_MODE0_CHANNEL2);
        x86::io::outb(PIT_CHANNEL2_PORT, (latch & 0xff) as u8);
        x86::io::outb(PIT_CHANNEL2_PORT, (latch >> 8) as u8);
    }

    let start = ax_cpu::timer::read_counter();
    let mut end = start;
    let mut done = false;
    for _ in 0..TSC_PIT_MAX_POLL_COUNT {
        if unsafe { x86::io::inb(PIT_CONTROL_PORT) } & PIT_CHANNEL2_OUT != 0 {
            end = ax_cpu::timer::read_counter();
            done = true;
            break;
        }
        end = ax_cpu::timer::read_counter();
        core::hint::spin_loop();
    }

    if !done {
        return None;
    }

    end.wrapping_sub(start)
        .checked_mul(1_000)?
        .checked_div(TSC_PIT_CALIBRATION_MS)
        .and_then(valid_tsc_freq_hz)
}

#[cfg(test)]
mod tests {
    use super::{CounterStability, classify_scheduler_counter};

    #[test]
    fn scheduler_clock_is_unstable_before_tsc_calibration() {
        assert_eq!(
            crate::timer::scheduler_clock_stability(),
            CounterStability::Unstable
        );
    }

    #[test]
    fn stable_tsc_requires_cross_cpu_trust_only_for_multiple_cpus() {
        assert_eq!(
            classify_scheduler_counter(true, 1, true),
            CounterStability::Stable
        );
        assert_eq!(
            classify_scheduler_counter(false, 1, true),
            CounterStability::Unstable
        );
        assert_eq!(
            classify_scheduler_counter(true, 2, true),
            CounterStability::Stable
        );
        assert_eq!(
            classify_scheduler_counter(true, 1, false),
            CounterStability::Stable
        );
        assert_eq!(
            classify_scheduler_counter(true, 2, false),
            CounterStability::Unstable
        );
    }
}
