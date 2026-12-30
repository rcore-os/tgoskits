//! Legacy and single-stream HT20 rate selection for the non-aggregated station queue.
use crate::gen3::boot::station::TxRate;

const ANTENNA_A: u32 = 1 << 14;
const ANTENNA_B: u32 = 1 << 15;
const OFDM: u32 = 1 << 8;
const HT: u32 = 2 << 8;
const PROBE_WINDOW: u8 = 10;
// A demoted HT rate needs 160 clean ACKs before the next probe.
const HT_BACKOFF: u8 = 5;
// Sorted by PHY speed in 500 kbit/s units. Only legacy rows belong in rates IEs.
const RATES: [(u8, u32); 20] = [
    (2, 0),
    (4, 1),
    (11, 2),
    (12, OFDM),
    (13, HT),
    (18, OFDM | 1),
    (22, 3),
    (24, OFDM | 2),
    (26, HT | 1),
    (36, OFDM | 3),
    (39, HT | 2),
    (48, OFDM | 4),
    (52, HT | 3),
    (72, OFDM | 5),
    (78, HT | 4),
    (96, OFDM | 6),
    (104, HT | 5),
    (108, OFDM | 7),
    (117, HT | 6),
    (130, HT | 7),
];
pub(super) fn association_rates(channel: u8) -> &'static [u8] {
    if channel <= 13 {
        &[
            1, 8, 0x82, 0x84, 0x8b, 0x96, 12, 18, 24, 36, 50, 4, 48, 72, 96, 108,
        ]
    } else {
        // Only OFDM. Mark 6, 12, and 24 Mbit/s as basic.
        &[1, 8, 0x8c, 18, 0x98, 36, 0xb0, 72, 96, 108]
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Supported {
    pub(super) ht: super::ht::Elements,
    available: u32,
    basic_cck: u8,
    basic_ofdm: u8,
    advertised: bool,
    incompatible: bool,
}

impl Supported {
    // Apply the same channel checks to scan results and association replies.
    // HT Operation starts with the primary channel even when DS is absent.
    pub(super) fn include_element(&mut self, id: u8, value: &[u8], channel: u8) -> Option<()> {
        match id {
            1 if !(1..=8).contains(&value.len()) => return None,
            50 if value.is_empty() => return None,
            1 | 50 => self.include(value, channel),
            3 if value != [channel] => return None,
            42 if channel > 13 => {} // ERP applies only to the 2.4 GHz band.
            61 if value.len() < 22 || value[0] != channel => return None,
            _ => self.ht.include(id, value),
        }
        Some(())
    }

    // A response can narrow the transmit mask, but cannot enable a rate
    // missing from the scan. The BSS basic masks still govern MAC ACKs.
    pub(super) fn associated(mut self, mut ies: &[u8], channel: u8) -> Option<Self> {
        let mut reply = Self::default();
        while !ies.is_empty() {
            let (header, rest) = ies.split_at_checked(2)?;
            let (value, next) = rest.split_at_checked(usize::from(header[1]))?;
            reply.include_element(header[0], value, channel)?;
            ies = next;
        }
        self.ht.narrow(reply.ht);
        if !reply.advertised {
            return Some(self);
        }
        let available = self.usable() & reply.available;
        let common = Self { available, ..self };
        (available != 0 && !reply.incompatible && common.can_start(channel)).then_some(common)
    }

    // A 5 GHz candidate must already have passed the 6 Mbps check.
    // Preserve the legacy 1 Mbps fallback for an empty 2.4 GHz list.
    fn usable(self) -> u32 {
        self.available.max(1)
    }

    pub(super) fn initial_rate(self) -> u32 {
        ANTENNA_A | RATES[self.usable().trailing_zeros() as usize].1
    }

    pub(super) fn ack_rates(self, channel: u8) -> (u8, u8) {
        // iwl_mvm_ack_rates: add mandatory rates below the lowest basic
        // rate in each modulation class, or all of them if none is basic.
        let response = |basic: u8, mandatory: u8| {
            let lower = basic.wrapping_sub(1) & !basic;
            basic | (mandatory & lower)
        };
        let cck = if channel <= 13 {
            response(self.basic_cck, 0x0f)
        } else {
            0
        };
        (cck, response(self.basic_ofdm, 0x15))
    }

    pub(super) fn include(&mut self, ie: &[u8], channel: u8) {
        self.advertised |= !ie.is_empty();
        for &rate in ie {
            // SAE H2E is a selector for SAE peers, not a PSK rate.
            if rate == 0xfb {
                continue;
            }
            let basic = rate & 0x80 != 0;
            let Some((index, &(_, code))) =
                RATES.iter().enumerate().find(|&(_, &(units, code))| {
                    code < HT && units == rate & 0x7f && (channel <= 13 || code & OFDM != 0)
                })
            else {
                // Preserve a legacy fallback. Do not join PHY-only networks.
                self.incompatible |= basic;
                continue;
            };
            self.available |= 1 << index;
            if basic {
                if code & OFDM == 0 {
                    self.basic_cck |= 1 << code;
                } else {
                    self.basic_ofdm |= 1 << (code & !OFDM);
                }
            }
        }
    }

    pub(super) fn can_start(self, channel: u8) -> bool {
        // Only an absent list permits the 2.4 GHz fallback to 1 Mbps.
        !self.incompatible
            && (!self.advertised || self.available != 0)
            && (channel <= 13
                || RATES
                    .iter()
                    .enumerate()
                    .any(|(i, &(_, code))| code == OFDM && self.available & (1 << i) != 0))
    }
}

#[derive(Clone, Copy)]
pub(super) enum ReportedRate {
    Unavailable,
    // Index into the same speed-ordered table as the negotiated mask.
    Known(usize),
    Other,
}

impl ReportedRate {
    pub(super) fn decode(version: Option<u8>, flags: u32) -> Self {
        if version != Some(7) {
            return Self::Unavailable;
        }
        // TX_RSP v7 uses rate_n_flags v2. Ignore antenna and preamble bits.
        let code = flags & ((7 << 8) | 7);
        // Reject other spatial streams, widths and short guard intervals.
        if code & (7 << 8) == HT && flags & ((1 << 4) | (7 << 11) | (1 << 20)) != 0 {
            return Self::Other;
        }
        RATES
            .iter()
            .position(|&(_, value)| value == code)
            .map_or(Self::Other, Self::Known)
    }

    fn confirms(self, expected: usize) -> bool {
        match self {
            Self::Unavailable => true, // Retain status-only feedback for older images.
            Self::Known(index) => index == expected,
            Self::Other => false,
        }
    }

    pub(super) fn details(self) -> Option<TxRate> {
        match self {
            Self::Known(index) => {
                let (units, code) = RATES[index];
                Some(TxRate {
                    bps: u32::from(units) * 500_000,
                    ht20_mcs: (code >= HT).then_some((code & 7) as u8),
                })
            }
            _ => None,
        }
    }
}

pub(super) struct Control {
    supported: u32,
    ladder: u32,
    alternate_tx: bool,
    use_b: bool,
    current: usize,
    recovery_left: u8,
    successes: u8,
    // Per target rate, including promotions not yet confirmed by a clean
    // window. A deeper fallback must not reset a higher rate's backoff.
    probe_losses: [u8; RATES.len()],
    fallback_score: u8,
    // One bit per ACK or retry limit at the current rate, newest in bit zero.
    recent_limits: u128,
    probe: Option<usize>,
    // Subset of outstanding slots submitted at the current rate. Clear
    // on each change, even if we later return to that same rate.
    samples: u128,
    // In-flight samples at a retry limit in HT or immediately below HT.
    // Their failures count, but zero-cost completions cannot change a newer streak.
    before_limit: u128,
}

impl Control {
    pub(super) fn new(rates: Supported) -> Self {
        let supported = rates.usable();
        Self {
            current: supported.trailing_zeros() as usize,
            supported,
            ladder: supported,
            alternate_tx: false,
            use_b: false,
            recovery_left: 0,
            successes: 0,
            probe_losses: [0; RATES.len()],
            fallback_score: 0,
            recent_limits: 0,
            probe: None,
            samples: 0,
            before_limit: 0,
        }
    }

    // Only after the association response and the data queue are confirmed.
    pub(super) fn enable_ht20(&mut self, mask: u8, tx_chains: u32) {
        // Try the second path for HT data when both NVM chains are usable.
        self.alternate_tx = tx_chains & 3 == 3;
        self.use_b = self.alternate_tx;
        // Adjacent MCS steps bound a single HT transition. Keep legacy
        // alternatives in gaps and outside the negotiated MCS range.
        let mut previous = None;
        for (i, &(_, code)) in RATES.iter().enumerate() {
            if code < HT {
                continue;
            }
            if mask & (1 << (code & 7)) == 0 {
                previous = None;
                continue;
            }
            self.supported |= 1 << i;
            self.ladder |= 1 << i;
            if let Some(lower) = previous {
                for legacy in lower + 1..i {
                    self.ladder &= !(1u32 << legacy);
                }
            }
            previous = Some(i);
        }
    }

    fn higher(&self) -> Option<usize> {
        (self.current + 1..RATES.len()).find(|&i| self.ladder & (1 << i) != 0)
    }

    fn next_is_ht(&self) -> bool {
        self.higher().is_some_and(|i| RATES[i].1 >= HT)
    }

    pub(super) fn tx_bps(&self) -> u32 {
        u32::from(RATES[self.current].0) * 500_000
    }

    fn next_probe(&self) -> Option<usize> {
        if self.successes < PROBE_WINDOW || self.probe.is_some() {
            return None;
        }
        let next = self.higher()?;
        // Double the clean window on repeated failures, up to the target cap.
        let window = PROBE_WINDOW << self.probe_losses[next].saturating_sub(1);
        (self.successes >= window).then_some(next)
    }

    pub(super) fn ht_bps(&self) -> Option<u32> {
        (RATES[self.current].1 >= HT).then(|| self.tx_bps())
    }

    pub(super) fn can_aggregate(&self) -> bool {
        self.ht_bps().is_some() && self.next_probe().is_none()
    }

    fn flags(&self, rate: usize) -> u32 {
        let code = RATES[rate].1;
        let antenna = if code >= HT && self.use_b {
            ANTENNA_B
        } else {
            ANTENNA_A
        };
        antenna | code
    }

    pub(super) fn recovering(&self) -> bool {
        self.recovery_left != 0
    }

    // Only called for a reserved slot after all fallible submission checks.
    pub(super) fn select(&mut self, index: usize) -> u32 {
        self.recovery_left = self.recovery_left.saturating_sub(1);
        if let Some(next) = self.next_probe() {
            self.probe = Some(index);
            self.successes = 0;
            return self.flags(next);
        }
        self.samples |= 1u128 << index;
        self.flags(self.current)
    }

    pub(super) fn is_probe(&self, index: u8) -> bool {
        self.probe == Some(usize::from(index))
    }

    // TX_RSP v6/v7: failure_frame counts unacknowledged attempts. Neither
    // DIRECT_DONE nor a locally cancelled transmit proves reception.
    pub(super) fn complete(
        &mut self,
        index: usize,
        status: u8,
        retries: u8,
        reported: ReportedRate,
    ) -> Option<u8> {
        let clean = status == 1 && retries == 0;
        let lower_ack = |requested| {
            clean
                && matches!(reported, ReportedRate::Known(i)
                if i < requested && self.supported & (1 << i) != 0)
        };
        // Cap each frame at two points so a single bad frame cannot
        // force fallback. A retry-limit status can have failure_frame=0.
        let cost = match status {
            1 => retries.min(2),
            0x82 | 0x83 => 2,
            _ => 0,
        };
        let previous = self.current;
        if self.probe == Some(index) {
            self.probe = None;
            self.successes = 0;
            let next = self.higher()?;
            let limit = if RATES[next].1 >= HT { HT_BACKOFF } else { 4 };
            let losses = (self.probe_losses[next] + 1).min(limit);
            if !clean || !reported.confirms(next) {
                if cost != 0 || lower_ack(next) {
                    self.probe_losses[next] = losses;
                }
                return None;
            }
            self.current = next;
            self.probe_losses[next] = losses;
        } else {
            let bit = 1u128 << index;
            if self.samples & bit == 0 {
                return None;
            }
            self.samples &= !bit;
            let stale = self.before_limit & bit != 0;
            self.before_limit &= !bit;
            // Interleaved successes can mask a persistently lossy rate.
            // Local cancellations and probes are not delivery samples.
            let exhausted = matches!(status, 0x82 | 0x83);
            let ht = RATES[self.current].1 >= HT;
            if exhausted {
                if ht {
                    // TX_CMD v10 has no retry count. Request firmware priority
                    // for one feedback window, including any fallback steps.
                    self.recovery_left = 128;
                }
                if ht || self.next_is_ht() {
                    self.before_limit = self.samples;
                }
            }
            if status == 1 || exhausted {
                self.recent_limits = (self.recent_limits << 1) | u128::from(exhausted);
            }
            // A zero-retry ACK at a lower negotiated rate confirms delivery
            // but not the requested speed. Never charge a frame twice.
            let cost = cost.max(u8::from(lower_ack(self.current)));
            if cost == 0 {
                // A late DIRECT_DONE or unconfirmed ACK carries no more
                // evidence about recovery than a late confirmed ACK.
                if stale {
                    return None;
                }
                self.fallback_score = 0;
                self.successes = if clean && reported.confirms(self.current) {
                    self.successes.saturating_add(1)
                } else {
                    0
                };
                if self.successes >= PROBE_WINDOW {
                    self.probe_losses[self.current] = 0;
                }
                return None;
            }
            self.successes = 0;
            self.fallback_score = self.fallback_score.saturating_add(cost);
            // A retry ends the clean window for transitions into HT as
            // well as out of an HT rate. Keep ordinary fallback samples.
            let probing_ht = self.probe.is_some() && self.next_is_ht();
            if ht || probing_ht || exhausted {
                self.probe = None;
            }
            // Two exhausted frames in 128 deliveries exceed a 1% loss
            // budget. Keep the legacy four-in-eight policy for non-HT TX.
            let frequent_limits = exhausted
                && if ht {
                    self.recent_limits.count_ones() >= 2
                } else {
                    (self.recent_limits as u8).count_ones() >= 4
                };
            if self.fallback_score < 4 && !frequent_limits {
                return None;
            }
            // Queued frames can reach the fallback threshold after a probe
            // was submitted. Invalidate it even if no lower rate exists.
            self.probe = None;
            if let Some(lower) = (0..self.current)
                .rev()
                .find(|&i| self.ladder & (1 << i) != 0)
            {
                if ht && exhausted {
                    self.probe_losses[self.current] = HT_BACKOFF;
                    if self.alternate_tx {
                        self.use_b = !self.use_b;
                    }
                }
                self.current = lower;
            }
        }
        // At the floor the rate stays unchanged, but recovery must still
        // use only frames submitted after the fallback threshold was hit.
        self.samples = 0;
        self.before_limit = 0;
        self.successes = 0;
        self.fallback_score = 0;
        self.recent_limits = 0;
        (self.current != previous).then_some(RATES[self.current].0)
    }
}

#[cfg(test)]
mod tests {
    use super::{ReportedRate::Unavailable, *};

    #[test]
    fn ht20_feedback_requires_one_stream_long_gi_and_20_mhz() {
        for (mcs, units) in [13u32, 26, 39, 52, 78, 104, 117, 130]
            .into_iter()
            .enumerate()
        {
            let flags = 0x4200 | mcs as u32;
            assert_eq!(
                ReportedRate::decode(Some(7), flags).details(),
                Some(TxRate {
                    bps: units * 500_000,
                    ht20_mcs: Some(mcs as u8)
                })
            );
            for incompatible in [1 << 4, 1 << 11, 1 << 20] {
                assert_eq!(
                    ReportedRate::decode(Some(7), flags | incompatible).details(),
                    None
                );
            }
        }
    }

    #[test]
    fn only_negotiated_ht_rates_are_probed_and_fallback_reaches_legacy() {
        let mut peer = Supported::default();
        // A legacy rates IE cannot enable HT by numeric coincidence.
        peer.include(&[12, 13, 26, 39], 36);
        let mut rate = Control::new(peer);
        let clean = |control: &mut Control, flags| {
            assert_eq!(control.select(0), flags);
            control.complete(0, 1, 0, ReportedRate::decode(Some(7), flags))
        };
        for _ in 0..12 {
            assert_eq!(clean(&mut rate, 0x4100), None);
        }
        rate.enable_ht20(0x81, 1);
        assert!(!rate.can_aggregate());
        assert_eq!(rate.select(1), 0x4200);
        assert_eq!(
            rate.complete(1, 1, 0, ReportedRate::decode(Some(7), 0x4100)),
            None
        );
        let window = |rate: &mut Control, flags| {
            for _ in 0..PROBE_WINDOW {
                assert_eq!(clean(rate, flags), None);
            }
            assert!(!rate.can_aggregate());
        };
        window(&mut rate, 0x4100);
        // A retry at the legacy floor invalidates the first HT probe too.
        assert_eq!(rate.select(127), 0x4200);
        assert_eq!(rate.select(0), 0x4100);
        assert_eq!(rate.complete(0, 1, 1, Unavailable), None);
        assert_eq!(rate.complete(127, 1, 0, Unavailable), None);
        assert_eq!(rate.tx_bps(), 6_000_000);
        // An entire window may already be in flight when the legacy rate
        // exhausts retries. Those ACKs cannot establish recovery into HT.
        for slot in 0..=usize::from(PROBE_WINDOW) {
            assert_eq!(rate.select(slot), 0x4100);
        }
        assert_eq!(rate.complete(0, 0x83, 0, Unavailable), None);
        for slot in 1..=usize::from(PROBE_WINDOW) {
            assert_eq!(rate.complete(slot, 1, 0, Unavailable), None);
        }
        window(&mut rate, 0x4100);
        assert_eq!(clean(&mut rate, 0x4200), Some(13));
        assert!(rate.can_aggregate());

        // A pending MCS7 probe must not override a fresh retry or
        // a negotiated fallback reported for ordinary MCS0 traffic.
        for (retries, flags) in [(1, 0x4200), (0, 0x4100)] {
            window(&mut rate, 0x4200);
            assert_eq!(rate.select(127), 0x4207);
            assert_eq!(rate.select(0), 0x4200);
            let report = ReportedRate::decode(Some(7), flags);
            assert_eq!(rate.complete(0, 1, retries, report), None);
            let late = ReportedRate::decode(Some(7), 0x4207);
            assert_eq!(rate.complete(127, 1, 0, late), None);
            assert_eq!(rate.tx_bps(), 6_500_000);
        }
        window(&mut rate, 0x4200);
        assert_eq!(clean(&mut rate, 0x4207), Some(130));
        assert!(rate.can_aggregate());
        assert_eq!(rate.tx_bps(), 65_000_000);
        for (current, fallback) in [(0x4207, 13), (0x4200, 12)] {
            for expected in [None, Some(fallback)] {
                assert_eq!(rate.select(1), current);
                assert_eq!(rate.complete(1, 0x82, 2, ReportedRate::Other), expected);
            }
        }
        assert_eq!(rate.tx_bps(), 6_000_000);
    }

    #[test]
    fn only_an_acknowledged_probe_promotes_an_advertised_rate() {
        // Basic CCK 1, basic OFDM 6, extended OFDM 24 and an unknown rate.
        let mut beacon = [0u8; 50];
        beacon[10] = 2;
        beacon[16] = 2;
        beacon[32] = 100;
        beacon[36..].copy_from_slice(&[
            0, 4, b't', b'e', b's', b't', 1, 2, 0x82, 0x8c, 50, 2, 48, 127,
        ]);
        let peer = super::super::Candidate::parse(&beacon, 0, b"test", 6).unwrap();
        let mut rate = Control::new(peer.rates);
        assert_eq!(peer.rates.ack_rates(6), (0x01, 0x01));
        for _ in 0..12 {
            assert_eq!(rate.select(0), 0x4000);
            assert_eq!(rate.complete(0, 2, 0, Unavailable), None);
        }
        // A successful fallback transmission does not confirm the probe.
        for flags in [0x8000, 0x4200, 0x4007] {
            for _ in 0..10 {
                assert_eq!(rate.select(1), 0x4000);
                assert_eq!(
                    rate.complete(1, 1, 0, ReportedRate::decode(Some(7), 0x8000)),
                    None
                );
            }
            assert_eq!(rate.select(127), 0x4100);
            assert_eq!(
                rate.complete(127, 1, 0, ReportedRate::decode(Some(7), flags)),
                None
            );
            assert_eq!(rate.tx_bps(), 1_000_000);
        }
        assert_eq!(ReportedRate::decode(Some(6), 0x4100).details(), None);
        assert_eq!(
            ReportedRate::decode(Some(7), 0x8107).details(),
            Some(TxRate {
                bps: 54_000_000,
                ht20_mcs: None
            })
        );
        // The earlier 1 Mbps ACK counted once. The unnegotiated HT
        // and unknown reports must neither add to nor reset that loss.
        // A clean probe restores the normal window for the next rate.
        for (window, probe_result) in [
            (10, 0x82),
            (20, 0x83),
            (40, 0x82),
            (80, 0x82),
            (80, 0x83),
            (80, 1),
        ] {
            for _ in 0..window {
                assert_eq!(rate.select(1), 0x4000);
                assert_eq!(rate.complete(1, 1, 0, Unavailable), None);
            }
            assert_eq!(rate.select(127), 0x4100);
            assert_eq!(rate.tx_bps(), 1_000_000);
            assert_eq!(rate.select(2), 0x4000);
            assert!(rate.is_probe(127));
            assert!(!rate.is_probe(2));
            assert_eq!(
                rate.complete(127, probe_result, 0, ReportedRate::decode(Some(7), 0x8100)),
                (probe_result == 1).then_some(12)
            );
            assert_eq!(rate.complete(2, 0x83, 0, Unavailable), None);
        }
        // A late failure from the old rate must not count toward fallback.
        assert_eq!(rate.select(0), 0x4100);
        assert_eq!(rate.complete(0, 0x82, 0, Unavailable), None);
        for _ in 0..10 {
            assert_eq!(rate.select(1), 0x4100);
            assert_eq!(rate.complete(1, 1, 0, Unavailable), None);
        }
        assert_eq!(rate.select(3), 0x4104);
        assert_eq!(rate.complete(3, 1, 0, Unavailable), Some(48));
        for _ in 0..12 {
            assert_eq!(rate.select(0), 0x4104);
            assert_eq!(rate.complete(0, 1, 0, Unavailable), None);
        }
        assert_eq!(rate.select(2), 0x4104);
        assert_eq!(rate.complete(2, 1, 2, Unavailable), None);
        assert_eq!(rate.select(3), 0x4104);
        assert_eq!(rate.complete(3, 0x83, 0, Unavailable), Some(12));
        assert_eq!(rate.select(4), 0x4100);
        assert_eq!(rate.tx_bps(), 6_000_000);
        assert_eq!(rate.complete(4, 1, 0, Unavailable), None);

        // A clean completion or DIRECT_DONE breaks a retry streak.
        // Sustained single retries must still trigger fallback.
        for (status, retries) in [(1, 1), (1, 1), (1, 0), (1, 2), (2, 0)] {
            assert_eq!(rate.select(4), 0x4100);
            assert_eq!(rate.complete(4, status, retries, Unavailable), None);
        }
        for _ in 0..3 {
            assert_eq!(rate.select(4), 0x4100);
            assert_eq!(rate.complete(4, 1, 1, Unavailable), None);
        }
        assert_eq!(rate.select(4), 0x4100);
        assert_eq!(rate.complete(4, 1, 1, Unavailable), Some(2));
        for _ in 0..10 {
            assert_eq!(rate.select(4), 0x4000);
            assert_eq!(rate.complete(4, 1, 0, Unavailable), None);
        }
        assert_eq!(rate.select(4), 0x4100);
        assert_eq!(rate.complete(4, 1, 0, Unavailable), Some(12));
    }

    #[test]
    fn sustained_lower_firmware_rates_reduce_the_selected_rate_one_step_at_a_time() {
        let mut peer = Supported::default();
        peer.include(&[12, 24], 36);
        let mut rate = Control::new(peer);
        rate.enable_ht20(1 << 7, 1);
        for (current, probe, units) in [(0x4100, 0x4102, 24), (0x4102, 0x4207, 130)] {
            for _ in 0..10 {
                assert_eq!(rate.select(0), current);
                assert_eq!(rate.complete(0, 1, 0, Unavailable), None);
            }
            assert_eq!(rate.select(1), probe);
            assert_eq!(rate.complete(1, 1, 0, Unavailable), Some(units));
        }

        let feedback = |rate: &mut Control, flags| {
            assert_eq!(rate.select(2), 0x4207);
            rate.complete(2, 1, 0, ReportedRate::decode(Some(7), flags))
        };
        // MCS 0 was not negotiated. A matching success breaks the streak.
        for flags in [0x4200, 0x4200, 0x4200, 0x4200, 0x4100, 0x4100, 0x4207] {
            assert_eq!(feedback(&mut rate, flags), None);
        }
        for _ in 0..3 {
            assert_eq!(feedback(&mut rate, 0x4100), None);
        }
        assert_eq!(feedback(&mut rate, 0x4100), Some(24));
        assert_eq!(rate.tx_bps(), 12_000_000);
        assert!(!rate.can_aggregate());

        // A lower reported rate and a single retry on the same frame
        // contribute just one point, even on the legacy path.
        for (retries, expected) in [(1, None), (0, None), (0, None), (0, Some(12))] {
            assert_eq!(rate.select(2), 0x4102);
            let lower = ReportedRate::decode(Some(7), 0x4100);
            assert_eq!(rate.complete(2, 1, retries, lower), expected);
        }

        // Two probes delivered at the negotiated floor must space out
        // further probes. An unnegotiated lower rate cannot add a loss.
        for (window, flags) in [(10, 0x4100), (10, 0x4101), (10, 0x4100), (20, 0x4102)] {
            for _ in 0..window {
                assert_eq!(rate.select(0), 0x4100);
                assert_eq!(rate.complete(0, 1, 0, Unavailable), None);
            }
            assert_eq!(rate.select(1), 0x4102);
            let reported = ReportedRate::decode(Some(7), flags);
            assert_eq!(
                rate.complete(1, 1, 0, reported),
                (flags == 0x4102).then_some(24)
            );
        }
    }

    #[test]
    fn ht_fallback_uses_only_permitted_tx_chains() {
        for chains in [1, 3] {
            let mut peer = Supported::default();
            peer.include(&[12], 36);
            let mut rate = Control::new(peer);
            rate.enable_ht20(0xc0, chains);
            for _ in 0..10 {
                assert_eq!(rate.select(0), 0x4100);
                rate.complete(0, 1, 0, Unavailable);
            }
            let antenna = if chains == 3 { 0x8000 } else { 0x4000 };
            assert_eq!(rate.select(0), antenna | 0x206);
            assert_eq!(rate.complete(0, 1, 0, Unavailable), Some(117));
            for _ in 0..10 {
                assert_eq!(rate.select(0), antenna | 0x206);
                rate.complete(0, 1, 0, Unavailable);
            }
            assert_eq!(rate.select(0), antenna | 0x207);
            assert_eq!(rate.complete(0, 1, 0, Unavailable), Some(130));
            for expected in [None, Some(117)] {
                assert_eq!(rate.select(0), antenna | 0x207);
                assert_eq!(rate.complete(0, 0x83, 0, Unavailable), expected);
            }
            for _ in 0..128 {
                assert!(rate.recovering());
                assert_eq!(rate.select(0), 0x4206);
                rate.complete(0, 1, 0, Unavailable);
            }
            assert!(!rate.recovering());
        }
    }

    #[test]
    fn dispersed_ht_limits_delay_the_next_high_rate_probe() {
        let mut peer = Supported::default();
        peer.include(&[12, 108], 36);
        let mut rate = Control::new(peer);
        rate.enable_ht20(0xe0, 1);
        let mut send = |flags, status| {
            assert_eq!(rate.select(0), flags);
            rate.complete(0, status, 0, ReportedRate::decode(Some(7), flags))
        };
        for (old, probe, speed) in [
            (0x4100, 0x4205, 104),
            (0x4205, 0x4206, 117),
            (0x4206, 0x4207, 130),
        ] {
            for _ in 0..10 {
                assert_eq!(send(old, 1), None);
            }
            assert_eq!(send(probe, 1), Some(speed));
        }
        // A loss outside the window expires. Local completions do not age it.
        assert_eq!(send(0x4207, 0x82), None);
        for _ in 0..127 {
            assert_eq!(send(0x4207, 1), None);
        }
        assert_eq!(send(0x4207, 0x83), None);
        for _ in 0..126 {
            assert_eq!(send(0x4207, 1), None);
        }
        assert_eq!(send(0x4207, 2), None);
        assert_eq!(send(0x4207, 0x82), Some(117));
        for _ in 0..160 {
            assert_eq!(send(0x4206, 1), None);
        }
        assert_eq!(send(0x4207, 1), Some(130));
        // Skip the intervening legacy 54 Mbps rate in both directions.
        for (flags, speed) in [(0x4207, 117), (0x4206, 104)] {
            assert_eq!(send(flags, 0x83), None);
            assert_eq!(send(flags, 0x83), Some(speed));
        }
        for _ in 0..160 {
            assert_eq!(send(0x4205, 1), None);
        }
        assert_eq!(send(0x4206, 1), Some(117));

        // Neither an older ACK nor a local completion can replace a fresh
        // delivery in the MCS7 recovery window, or erase newer progress.
        assert_eq!(rate.select(126), 0x4206);
        assert_eq!(rate.select(127), 0x4206);
        assert_eq!(rate.select(1), 0x4206);
        assert_eq!(rate.complete(1, 0x83, 0, Unavailable), None);
        for i in 0..160 {
            if i == 9 {
                assert_eq!(rate.complete(127, 1, 0, Unavailable), None);
                assert_eq!(rate.complete(126, 2, 0, Unavailable), None);
            }
            let slot = if i < 9 { 0 } else { 127 };
            assert_eq!(rate.select(slot), 0x4206);
            assert_eq!(rate.complete(slot, 1, 0, Unavailable), None);
        }
        assert_eq!(rate.select(0), 0x4207);
        assert_eq!(rate.complete(0, 1, 0, Unavailable), Some(130));
        // Two queued losses still count toward the same fallback window.
        assert_eq!(rate.select(0), 0x4207);
        assert_eq!(rate.select(1), 0x4207);
        assert_eq!(rate.complete(1, 0x82, 0, Unavailable), None);
        assert_eq!(rate.complete(0, 0x83, 0, Unavailable), Some(117));

        // Older zero-cost reports must not split the retry streak between
        // an exhausted frame and a subsequent two-retry delivery.
        assert_eq!(rate.select(126), 0x4206);
        assert_eq!(rate.select(127), 0x4206);
        assert_eq!(rate.select(1), 0x4206);
        assert_eq!(rate.complete(1, 0x83, 0, Unavailable), None);
        assert_eq!(rate.select(2), 0x4206);
        assert_eq!(rate.complete(127, 1, 0, Unavailable), None);
        assert_eq!(rate.complete(126, 1, 0, ReportedRate::Other), None);
        assert_eq!(rate.complete(2, 1, 2, Unavailable), Some(104));
    }

    #[test]
    fn intermittent_retry_limits_trigger_fallback_and_allow_recovery() {
        let mut peer = Supported::default();
        peer.include(&[12, 24], 36);
        let mut rate = Control::new(peer);
        for _ in 0..2 {
            for _ in 0..10 {
                assert_eq!(rate.select(0), 0x4100);
                assert_eq!(rate.complete(0, 1, 0, Unavailable), None);
            }
            assert_eq!(rate.select(0), 0x4102);
            assert_eq!(rate.complete(0, 1, 0, Unavailable), Some(24));
            // The first loss ages out before the fourth. Local completions
            // neither count as losses nor displace over-the-air evidence.
            for status in [0x82, 1, 1, 1, 0x83, 1, 0x82, 1, 0x83, 2, 2, 1] {
                assert_eq!(rate.select(1), 0x4102);
                assert_eq!(rate.complete(1, status, 0, Unavailable), None);
            }
            assert_eq!(rate.select(1), 0x4102);
            assert_eq!(rate.complete(1, 0x82, 0, Unavailable), Some(12));
        }
    }

    #[test]
    fn retry_limits_at_the_rate_floor_invalidate_an_inflight_probe() {
        let mut peer = Supported::default();
        peer.include(&[12, 24], 36);
        let mut rate = Control::new(peer);
        // A single exhausted ordinary frame contradicts the clean window
        // that authorized a pending faster probe. Its ACK must not promote.
        for _ in 0..10 {
            assert_eq!(rate.select(0), 0x4100);
            assert_eq!(rate.complete(0, 1, 0, Unavailable), None);
        }
        assert_eq!(rate.select(1), 0x4102);
        assert_eq!(rate.select(2), 0x4100);
        assert_eq!(rate.complete(2, 0x83, 0, Unavailable), None);
        assert_eq!(rate.complete(1, 1, 0, Unavailable), None);
        assert_eq!(rate.tx_bps(), 6_000_000);

        // Two ordinary frames are already queued when the tenth ACK
        // permits a probe. All completions arrive in submission order.
        for slot in 0..12 {
            assert_eq!(rate.select(slot), 0x4100);
        }
        for slot in 0..10 {
            assert_eq!(rate.complete(slot, 1, 0, Unavailable), None);
        }
        assert_eq!(rate.select(12), 0x4102);
        // Traffic continues at the floor while the probe is in flight.
        for slot in 13..23 {
            assert_eq!(rate.select(slot), 0x4100);
        }
        for slot in 10..12 {
            assert_eq!(rate.complete(slot, 0x83, 0, Unavailable), None);
        }
        assert_eq!(rate.complete(12, 1, 0, Unavailable), None);
        assert_eq!(rate.tx_bps(), 6_000_000);
        // ACKs from the same burst must not immediately start another probe.
        for slot in 13..23 {
            assert_eq!(rate.complete(slot, 1, 0, Unavailable), None);
        }
        for slot in 23..33 {
            assert_eq!(rate.select(slot), 0x4100);
            assert_eq!(rate.complete(slot, 1, 0, Unavailable), None);
        }
        assert_eq!(rate.select(33), 0x4102);
        assert_eq!(rate.complete(33, 1, 0, Unavailable), Some(24));
    }

    #[test]
    fn fallback_across_two_rates_preserves_the_higher_probe_backoff() {
        let mut peer = Supported::default();
        peer.include(&[72, 96, 108], 36);
        let mut rate = Control::new(peer);
        let clean = |rate: &mut Control, flags, count| {
            for _ in 0..count {
                assert_eq!(rate.select(0), flags);
                assert_eq!(rate.complete(0, 1, 0, Unavailable), None);
            }
        };
        // 48 Mbps is stable, but 54 Mbps cannot sustain ordinary traffic.
        // A deeper fade to 36 Mbps must not erase the failed 54 Mbps trials.
        for window in [10, 10, 20] {
            clean(&mut rate, 0x4105, 10);
            assert_eq!(rate.select(0), 0x4106);
            assert_eq!(rate.complete(0, 1, 0, Unavailable), Some(96));
            clean(&mut rate, 0x4106, window);
            assert_eq!(rate.select(0), 0x4107);
            assert_eq!(rate.complete(0, 1, 0, Unavailable), Some(108));
            for (flags, lower) in [(0x4107, 96), (0x4106, 72)] {
                assert_eq!(rate.select(0), flags);
                assert_eq!(rate.complete(0, 0x83, 0, Unavailable), None);
                assert_eq!(rate.select(0), flags);
                assert_eq!(rate.complete(0, 0x83, 0, Unavailable), Some(lower));
            }
        }
    }

    #[test]
    fn a_successful_probe_followed_by_immediate_fallback_still_backs_off() {
        let mut supported = Supported::default();
        supported.include(&[12, 24], 36);
        let mut control = Control::new(supported);
        // Only the probe gets through at 12 Mbps. After the last trial
        // the link stabilizes and a later fallback starts a fresh window.
        for (window, stable) in [
            (10, false),
            (10, false),
            (20, false),
            (40, false),
            (80, true),
        ] {
            for _ in 0..window {
                assert_eq!(control.select(0), 0x4100);
                assert_eq!(control.complete(0, 1, 0, Unavailable), None);
            }
            assert_eq!(control.select(1), 0x4102);
            assert_eq!(control.complete(1, 1, 0, Unavailable), Some(24));
            if stable {
                for _ in 0..10 {
                    assert_eq!(control.select(2), 0x4102);
                    assert_eq!(control.complete(2, 1, 0, Unavailable), None);
                }
            }
            assert_eq!(control.select(2), 0x4102);
            assert_eq!(control.complete(2, 0x82, 0, Unavailable), None);
            assert_eq!(control.select(3), 0x4102);
            assert_eq!(control.complete(3, 0x83, 0, Unavailable), Some(12));
        }
        for _ in 0..10 {
            assert_eq!(control.select(0), 0x4100);
            assert_eq!(control.complete(0, 1, 0, Unavailable), None);
        }
        assert_eq!(control.select(1), 0x4102);

        // Neither a response-only rate nor a scan-only rate can be probed.
        let mut scan = Supported::default();
        scan.include(&[12, 24, 48, 108], 36);
        assert!(scan.associated(&[1, 1, 24], 36).is_none());
        let agreed = scan.associated(&[1, 2, 12, 18, 50, 1, 48], 36).unwrap();
        let mut control = Control::new(agreed);
        for _ in 0..10 {
            assert_eq!(control.select(0), 0x4100);
            assert_eq!(control.complete(0, 1, 0, Unavailable), None);
        }
        for _ in 0..24 {
            assert_eq!(control.select(0), 0x4104);
            control.complete(0, 1, 0, Unavailable);
        }
        assert_eq!(control.tx_bps(), 24_000_000);
    }

    #[test]
    fn upper_band_never_selects_cck_from_a_mixed_rate_list() {
        let mut beacon = [0u8; 50];
        beacon[10] = 2;
        beacon[16] = 2;
        beacon[32] = 100;
        beacon[36..]
            .copy_from_slice(&[0, 4, b't', b'e', b's', b't', 1, 6, 2, 4, 11, 0x8c, 22, 0x98]);
        let peer = super::super::Candidate::parse(&beacon, 0, b"test", 36).unwrap();
        assert!(peer.rates.can_start(36));
        assert_eq!(peer.rates.ack_rates(36), (0, 0x05));
        let mut ofdm_only = Supported::default();
        ofdm_only.include(&[0x8c, 0x98, 0xb0, 0xfb], 6);
        assert!(ofdm_only.can_start(6));
        assert_eq!(ofdm_only.initial_rate(), 0x4100);
        let mut extended = peer.rates;
        extended.include(&[0xec, 0x98], 36);
        assert_eq!(extended.ack_rates(36), (0, 0x85));
        assert_eq!(peer.rates.initial_rate(), 0x4100);
        assert_eq!(
            association_rates(36),
            &[1, 8, 0x8c, 18, 0x98, 36, 0xb0, 72, 96, 108]
        );
        assert!(!Supported::default().can_start(36));
        let mut control = Control::new(peer.rates);
        for _ in 0..10 {
            assert_eq!(control.select(0), 0x4100);
            assert_eq!(control.complete(0, 1, 0, Unavailable), None);
        }
        assert_eq!(control.select(1), 0x4102);
    }

    #[test]
    fn absent_or_unknown_rates_never_enable_a_faster_mode() {
        let mut supported = Supported::default();
        supported.include(&[0, 0xff, 0x7e], 1);
        assert_eq!(supported.initial_rate(), 0x4000);
        let mut rate = Control::new(supported);
        for _ in 0..32 {
            assert_eq!(rate.select(0), 0x4000);
            assert_eq!(rate.complete(0, 1, 0, Unavailable), None);
        }
    }
}
