//! Cached conversion for platforms that discover the counter frequency during boot.

use core::sync::atomic::{AtomicUsize, Ordering};

use ax_lazyinit::OnceLock;

use crate::hardware_timer;

// The platform timer frequency is fixed for the lifetime of a boot. Cache it
// after the first conversion so every clock read does not repeat the provider
// lookup; the arithmetic and saturation semantics remain unchanged.
static TICKS_TO_NANOS_SCALE: OnceLock<ClockScale> = OnceLock::new();

/// Fixed-point conversion prepared once from the boot-lifetime timer rate.
///
/// This is the same hot-path model as Linux clocksource and sched_clock:
/// frequency division chooses a multiplier and shift during initialization,
/// while every sample performs only a widened multiply and shift. Widening
/// preserves the old full-range saturation contract without constraining the
/// conversion to an epoch-sized delta.
#[derive(Clone, Copy)]
struct ClockScale {
    multiplier: u64,
    shift: u32,
}

impl ClockScale {
    fn from_frequency(frequency_hz: u64) -> Self {
        if frequency_hz == 0 {
            return Self {
                multiplier: 0,
                shift: 0,
            };
        }

        for shift in (0..=64).rev() {
            let numerator = (ax_plat::time::NANOS_PER_SEC as u128) << shift;
            let multiplier = (numerator + u128::from(frequency_hz / 2)) / u128::from(frequency_hz);
            if multiplier <= u64::MAX as u128 {
                return Self {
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

#[inline(always)]
pub(super) fn timer_frequency_hz() -> usize {
    static FREQUENCY: AtomicUsize = AtomicUsize::new(usize::MAX);
    let cached = FREQUENCY.load(Ordering::Acquire);
    if cached != usize::MAX {
        return cached;
    }
    let hz = hardware_timer::freq();
    let _ = FREQUENCY.compare_exchange(usize::MAX, hz, Ordering::AcqRel, Ordering::Acquire);
    hz
}

#[inline(always)]
pub(super) fn ticks_to_nanos(ticks: u64) -> u64 {
    let scale = TICKS_TO_NANOS_SCALE
        .get()
        .unwrap_or_else(initialize_ticks_to_nanos_scale);
    scale.ticks_to_nanos(ticks)
}

#[cold]
#[inline(never)]
fn initialize_ticks_to_nanos_scale() -> &'static ClockScale {
    TICKS_TO_NANOS_SCALE.call_once(|| ClockScale::from_frequency(timer_frequency_hz() as u64))
}

#[cfg(test)]
mod tests {
    use super::ClockScale;

    #[test]
    fn slow_counter_conversion_saturates() {
        assert_eq!(
            ClockScale::from_frequency(1).ticks_to_nanos(u64::MAX),
            u64::MAX
        );
    }
}
