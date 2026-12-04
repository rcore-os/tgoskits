//! Unit 0 and its comparators have 52 counter bits.
pub(super) const MODULUS: u64 = 1 << 52;
pub(super) const MASK: u64 = MODULUS - 1;
pub(super) const HALF: u64 = MODULUS / 2;

// The maintenance alarm refreshes the epoch every quarter revolution, even
// when the scheduler has no deadline. A reader can cross one half boundary.
pub(super) fn extend(half_epoch: u32, raw: u64) -> u64 {
    let parity = (raw / HALF) as u32;
    let epoch = half_epoch + ((half_epoch ^ parity) & 1);
    (u64::from(epoch) << 51) | (raw & (HALF - 1))
}

pub(super) fn target(now: u64, deadline: u64) -> (u64, bool) {
    let when = deadline.max(now.saturating_add(32));
    (when & MASK, when - now < HALF)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampling_across_both_half_boundaries_stays_monotonic() {
        for (epoch, raw, expected) in [
            (0, HALF - 1, HALF - 1),
            (0, HALF, HALF),
            (1, MASK, MASK),
            (1, 0, MODULUS),
            (2, 23, MODULUS + 23),
            (2, HALF, MODULUS + HALF),
            (3, 0, 2 * MODULUS),
        ] {
            assert_eq!(extend(epoch, raw), expected);
        }
    }

    #[test]
    fn far_deadline_is_only_armed_inside_the_comparator_horizon() {
        let deadline = MODULUS + 123;
        assert_eq!(target(0, deadline), (123, false));
        assert_eq!(target(deadline - HALF, deadline), (123, false));
        assert_eq!(target(deadline - HALF + 1, deadline), (123, true));
        assert_eq!(target(MASK - 15, 0), (16, true));
        assert_eq!(target(deadline + 1, deadline), (156, true));
    }
}
