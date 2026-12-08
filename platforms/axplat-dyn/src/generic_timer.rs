//! Platform timer conversions and one-shot events.

use crate::hardware_timer;

core::cfg_select! {
    all(target_arch = "riscv32", feature = "esp-idf") => {
        use hardware_timer::{freq as timer_frequency_hz, ticks_to_nanos};
    }
    _ => {
        mod scale;
        use scale::{ticks_to_nanos, timer_frequency_hz};
    }
}

#[inline(always)]
pub(crate) fn current_ticks() -> u64 {
    hardware_timer::ticks() as _
}

#[inline(always)]
pub(crate) fn nanos_to_ticks(nanos: u64) -> u64 {
    let freq = timer_frequency_hz() as u64;
    nanos_to_ticks_at_frequency(nanos, freq)
}

fn deadline_nanos_to_ticks(nanos: u64) -> u64 {
    let freq = timer_frequency_hz() as u64;
    deadline_nanos_to_ticks_at_frequency(nanos, freq)
}

const fn nanos_to_ticks_at_frequency(nanos: u64, frequency_hz: u64) -> u64 {
    if frequency_hz == 0 {
        return 0;
    }
    let nanos_per_second = ax_plat::time::NANOS_PER_SEC;
    if frequency_hz <= u64::MAX / nanos_per_second {
        let seconds = nanos / nanos_per_second;
        let remainder = nanos % nanos_per_second;
        return seconds
            .saturating_mul(frequency_hz)
            .saturating_add(remainder * frequency_hz / nanos_per_second);
    }
    let ticks = (nanos as u128 * frequency_hz as u128) / ax_plat::time::NANOS_PER_SEC as u128;
    if ticks > u64::MAX as u128 {
        u64::MAX
    } else {
        ticks as u64
    }
}
const fn deadline_nanos_to_ticks_at_frequency(nanos: u64, frequency_hz: u64) -> u64 {
    if frequency_hz == 0 {
        return 0;
    }
    let nanos_per_second = ax_plat::time::NANOS_PER_SEC;
    if frequency_hz <= u64::MAX / nanos_per_second {
        let seconds = nanos / nanos_per_second;
        let remainder = nanos % nanos_per_second;
        let base = seconds.saturating_mul(frequency_hz);
        let scaled = remainder * frequency_hz;
        let fraction = scaled / nanos_per_second
            + if scaled.is_multiple_of(nanos_per_second) {
                0
            } else {
                1
            };
        return base.saturating_add(fraction);
    }
    let scaled = nanos as u128 * frequency_hz as u128;
    let divisor = ax_plat::time::NANOS_PER_SEC as u128;
    let ticks = scaled / divisor + if scaled.is_multiple_of(divisor) { 0 } else { 1 };
    if ticks > u64::MAX as u128 {
        u64::MAX
    } else {
        ticks as u64
    }
}
#[cfg(test)]
fn oneshot_interval_ticks(deadline_ns: u64, current_ticks: u64, frequency_hz: u64) -> usize {
    let deadline_ticks = deadline_nanos_to_ticks_at_frequency(deadline_ns, frequency_hz);
    let delta = deadline_ticks.saturating_sub(current_ticks).max(1);
    if delta > usize::MAX as u64 {
        usize::MAX
    } else {
        delta as usize
    }
}
#[cfg(test)]
fn program_oneshot(
    deadline_ns: u64,
    current_ticks: u64,
    frequency_hz: u64,
    program_interval: impl FnOnce(usize),
) {
    let interval = oneshot_interval_ticks(deadline_ns, current_ticks, frequency_hz);
    program_interval(interval);
}
#[cfg(test)]
fn resume_oneshot(
    deadline_ns: u64,
    current_ticks: u64,
    frequency_hz: u64,
    resume_interval: impl FnOnce(usize),
) {
    let interval = oneshot_interval_ticks(deadline_ns, current_ticks, frequency_hz);
    resume_interval(interval);
}

#[cfg(all(feature = "rtc", target_arch = "loongarch64"))]
pub(crate) fn try_init_epoch_offset_from_firmware() -> bool {
    let Some(epoch_time_nanos) = somehal::rtc::epoch_time_nanos() else {
        debug!("axplat-dyn: firmware RTC is not available");
        return false;
    };

    if crate::try_init_epoch_offset(epoch_time_nanos) {
        info!("axplat-dyn: initialized wall clock from firmware RTC");
        true
    } else {
        debug!("axplat-dyn: firmware RTC skipped because epoch offset is already initialized");
        false
    }
}

struct GenericTimer;

#[impl_plat_interface]
impl ax_plat::time::TimeIf for GenericTimer {
    /// Returns the current clock time in hardware ticks.
    fn current_ticks() -> u64 {
        current_ticks()
    }

    /// Converts hardware ticks to nanoseconds.
    fn ticks_to_nanos(ticks: u64) -> u64 {
        ticks_to_nanos(ticks)
    }

    fn scheduler_clock_raw_nanos() -> u64 {
        ticks_to_nanos(current_ticks())
    }

    /// Converts nanoseconds to hardware ticks.
    fn nanos_to_ticks(nanos: u64) -> u64 {
        nanos_to_ticks(nanos)
    }

    fn scheduler_clock_stability() -> ax_plat::time::SchedulerClockStability {
        #[cfg(target_arch = "riscv32")]
        return ax_plat::time::SchedulerClockStability::Stable;
        #[cfg(not(target_arch = "riscv32"))]
        match hardware_timer::scheduler_clock_stability() {
            hardware_timer::CounterStability::Stable => {
                ax_plat::time::SchedulerClockStability::Stable
            }
            hardware_timer::CounterStability::Unstable => {
                ax_plat::time::SchedulerClockStability::Unstable
            }
        }
    }

    /// Return epoch offset in nanoseconds (wall time offset to monotonic
    /// clock start).
    fn epochoffset_nanos() -> u64 {
        crate::epoch::offset()
    }
    /// Returns the IRQ number for the timer interrupt.
    fn irq_num() -> ax_plat::irq::IrqId {
        #[cfg(target_arch = "riscv32")]
        return ax_plat::irq::IrqId::new(
            ax_plat::irq::IrqDomainId(0),
            ax_plat::irq::HwIrq(hardware_timer::VECTOR as u32),
        );
        #[cfg(not(target_arch = "riscv32"))]
        somehal::irq::systick_irq()
    }
    /// Set a one-shot timer.
    ///
    /// A timer interrupt will be triggered at the specified monotonic time
    /// deadline (in nanoseconds).
    fn set_oneshot_timer(deadline_ns: u64) {
        let deadline_ticks = deadline_nanos_to_ticks(deadline_ns);
        hardware_timer::set_next_event_at_ticks(deadline_ticks);
    }
    fn oneshot_timer_requires_irq_quiesce() -> bool {
        hardware_timer::requires_irq_quiesce()
    }
    fn resume_oneshot_timer(deadline_ns: u64) {
        let deadline_ticks = deadline_nanos_to_ticks(deadline_ns);
        hardware_timer::resume_oneshot_at_ticks(deadline_ticks);
    }
    fn cancel_oneshot_timer() {
        hardware_timer::cancel_oneshot();
    }
}

#[cfg(test)]
mod tests {
    use core::cell::Cell;

    use super::{
        deadline_nanos_to_ticks_at_frequency, nanos_to_ticks_at_frequency, oneshot_interval_ticks,
        program_oneshot, resume_oneshot,
    };

    #[test]
    fn nanosecond_conversion_saturates_instead_of_wrapping() {
        assert_eq!(nanos_to_ticks_at_frequency(u64::MAX, u64::MAX), u64::MAX);
    }

    #[test]
    fn physical_deadline_conversion_rounds_up_to_the_next_tick() {
        assert_eq!(deadline_nanos_to_ticks_at_frequency(3, 500_000_000), 2);
        assert_eq!(nanos_to_ticks_at_frequency(3, 500_000_000), 1);
    }

    #[test]
    fn past_and_subtick_deadlines_use_the_minimum_interval() {
        assert_eq!(oneshot_interval_ticks(99, 100, 1_000_000_000), 1);
        assert_eq!(oneshot_interval_ticks(100, 100, 1_000_000_000), 1);
    }

    #[test]
    fn unrepresentable_tick_delta_clamps_to_the_device_argument() {
        assert_eq!(oneshot_interval_ticks(u64::MAX, 0, u64::MAX), usize::MAX);
    }

    #[test]
    fn resume_converts_the_absolute_deadline_once() {
        let resumed_interval = Cell::new(0);
        resume_oneshot(100, 0, 1_000_000_000, |interval| {
            resumed_interval.set(interval)
        });
        assert_eq!(resumed_interval.get(), 100);
    }

    #[test]
    fn resume_and_reprogram_each_install_one_comparator() {
        let program_count = Cell::new(0);
        resume_oneshot(100, 0, 1_000_000_000, |_| {
            program_count.set(program_count.get() + 1)
        });
        program_oneshot(200, 0, 1_000_000_000, |_| {
            program_count.set(program_count.get() + 1);
        });

        assert_eq!(program_count.get(), 2);
    }
}
