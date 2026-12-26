//! Conversion between the boot counter and nanoseconds.

use ax_lazyinit::OnceLock;
use ax_plat::time::frequency_hz;

use crate::NANOS_PER_SEC;

static CLOCK_SCALE: OnceLock<ClockScale> = OnceLock::new();

/// Converts hardware ticks to nanoseconds, saturating if the result overflows.
#[inline]
pub fn ticks_to_nanos(ticks: u64) -> u64 {
    clock_scale().ticks_to_nanos(ticks)
}

/// Converts nanoseconds to hardware ticks, rounding down.
#[inline]
pub fn nanos_to_ticks(nanos: u64) -> u64 {
    nanos_to_ticks_at_frequency(nanos, clock_scale().frequency_hz)
}

pub(crate) fn deadline_nanos_to_ticks(nanos: u64) -> u64 {
    deadline_nanos_to_ticks_at_frequency(nanos, clock_scale().frequency_hz)
}

#[inline(always)]
fn clock_scale() -> &'static ClockScale {
    CLOCK_SCALE.get().unwrap_or_else(initialize_clock_scale)
}

#[cold]
#[inline(never)]
fn initialize_clock_scale() -> &'static ClockScale {
    CLOCK_SCALE.call_once(|| ClockScale::from_frequency(frequency_hz()))
}

/// Fixed-point conversion prepared once from the boot-lifetime timer rate.
///
/// This is the same hot-path model as Linux clocksource and sched_clock:
/// frequency division chooses a multiplier and shift during initialization,
/// while every sample performs only a widened multiply and shift. Widening
/// preserves the old full-range saturation contract without constraining the
/// conversion to an epoch-sized delta.
#[derive(Clone, Copy)]
struct ClockScale {
    frequency_hz: u64,
    multiplier: u64,
    shift: u32,
}

impl ClockScale {
    fn from_frequency(frequency_hz: u64) -> Self {
        if frequency_hz == 0 {
            return Self {
                frequency_hz,
                multiplier: 0,
                shift: 0,
            };
        }

        for shift in (0..=64).rev() {
            let numerator = (NANOS_PER_SEC as u128) << shift;
            let multiplier = (numerator + u128::from(frequency_hz / 2)) / u128::from(frequency_hz);
            if multiplier <= u64::MAX as u128 {
                return Self {
                    frequency_hz,
                    multiplier: multiplier as u64,
                    shift,
                };
            }
        }
        unreachable!("zero shift always fits the timer conversion multiplier")
    }

    #[inline(always)]
    fn ticks_to_nanos(self, ticks: u64) -> u64 {
        let product = u128::from(ticks) * u128::from(self.multiplier);
        if self.shift == u64::BITS {
            // GHz counters use Q64. The upper product limb already fits u64;
            // a constant shift lets the backend use multiply-high directly.
            return (product >> u64::BITS) as u64;
        }
        let nanos = product >> self.shift;
        nanos.min(u64::MAX as u128) as u64
    }
}

const fn nanos_to_ticks_at_frequency(nanos: u64, frequency_hz: u64) -> u64 {
    if frequency_hz == 0 {
        return 0;
    }
    let nanos_per_second = NANOS_PER_SEC;
    if frequency_hz <= u64::MAX / nanos_per_second {
        let seconds = nanos / nanos_per_second;
        let remainder = nanos % nanos_per_second;
        return seconds
            .saturating_mul(frequency_hz)
            .saturating_add(remainder * frequency_hz / nanos_per_second);
    }
    let ticks = (nanos as u128 * frequency_hz as u128) / NANOS_PER_SEC as u128;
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
    let nanos_per_second = NANOS_PER_SEC;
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
    let divisor = NANOS_PER_SEC as u128;
    let ticks = scaled / divisor + if scaled.is_multiple_of(divisor) { 0 } else { 1 };
    if ticks > u64::MAX as u128 {
        u64::MAX
    } else {
        ticks as u64
    }
}

#[cfg(test)]
mod tests {
    use super::{ClockScale, deadline_nanos_to_ticks_at_frequency, nanos_to_ticks_at_frequency};

    #[test]
    fn nanosecond_conversion_saturates_instead_of_wrapping() {
        assert_eq!(nanos_to_ticks_at_frequency(u64::MAX, u64::MAX), u64::MAX);
        assert_eq!(
            ClockScale::from_frequency(1).ticks_to_nanos(u64::MAX),
            u64::MAX
        );
    }

    #[test]
    fn physical_deadline_conversion_rounds_up_to_the_next_tick() {
        assert_eq!(deadline_nanos_to_ticks_at_frequency(3, 500_000_000), 2);
        assert_eq!(nanos_to_ticks_at_frequency(3, 500_000_000), 1);
    }
}
