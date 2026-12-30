//! Originator-side Block Ack agreement for the station's single data TID.
//! Keep normal ACKs for individual MPDUs. No firmware A-MPDU or BA RX queue.

use core::time::Duration;

use super::{COUNT, Candidate, management_frame};

pub(super) const ACTION: u8 = 0xd0;
const BLOCK_ACK: u8 = 3;
const IMMEDIATE: u16 = 1 << 1;
const WINDOW: u16 = 64;
const RESPONSE_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) enum Agreement {
    #[default]
    Idle,
    Renewable {
        token: u8,
        not_before: Duration,
    },
    Requested {
        token: u8,
        deadline: Option<Duration>,
        amsdu: bool,
    },
    Accepted {
        window: u8,
        timer: Option<Inactivity>,
        amsdu: bool,
    },
}

pub(super) struct Inactivity {
    token: u8,
    timeout: Duration,
    deadline: Duration,
}

impl Agreement {
    // Only the queue owner reads this clock. Unlimited agreements do not
    // need a clock read on the data path.
    pub(super) fn sample(&self, clock: Option<fn() -> Duration>) -> Option<Duration> {
        match self {
            Self::Accepted { timer: Some(_), .. } | Self::Renewable { .. } => {
                clock.map(|now| now())
            }
            _ => None,
        }
    }

    pub(super) fn at(&self, now: Option<Duration>) -> &Self {
        if let Self::Accepted {
            timer: Some(timer), ..
        } = self
            && now.is_none_or(|now| now >= timer.deadline)
        {
            return &Self::Idle;
        }
        self
    }

    // Use the submission timestamp only after the descriptor was accepted.
    // A single frame sent after expiry cannot revive the old agreement.
    pub(super) fn submitted(&mut self, now: Option<Duration>) {
        if let Self::Accepted {
            timer: Some(timer),
            amsdu,
            ..
        } = self
        {
            if let Some(now) = now.filter(|now| *now < timer.deadline) {
                timer.deadline = now.saturating_add(timer.timeout);
            } else if *amsdu && now.is_some() {
                *self = Self::Renewable {
                    token: timer.token.wrapping_add(1).max(1),
                    not_before: timer.deadline.saturating_add(RESPONSE_INTERVAL),
                };
            } else {
                *self = Self::Idle;
            }
        }
    }

    pub(super) fn renew(
        &mut self,
        now: Option<Duration>,
        start: [u8; 2],
        pending: u128,
        control_used: usize,
    ) -> Option<[u8; 9]> {
        let Self::Renewable { token, not_before } = *self else {
            return None;
        };
        // Control completions are not tracked. Never wrap the ring and
        // leave one unused descriptor for disassociation.
        if control_used >= COUNT - 1 {
            *self = Self::Idle;
            return None;
        }
        if pending != 0 || now? < not_before {
            return None;
        }
        Some(self.request(token, start, true, now))
    }

    // Start at the next data sequence, not the management queue's sequence.
    pub(super) fn request(
        &mut self,
        token: u8,
        start: [u8; 2],
        amsdu: bool,
        now: Option<Duration>,
    ) -> [u8; 9] {
        let token = token.max(1);
        *self = Self::Requested {
            token,
            amsdu,
            deadline: now.map(|t| t.saturating_add(RESPONSE_INTERVAL)),
        };
        let params = (WINDOW << 6) | IMMEDIATE | u16::from(amsdu);
        let [lo, hi] = params.to_le_bytes();
        [BLOCK_ACK, 0, token, lo, hi, 0, 0, start[0], start[1]]
    }

    pub(super) fn window(&self) -> Option<u8> {
        match self {
            Self::Accepted { window, .. } => Some(*window),
            _ => None,
        }
    }

    pub(super) fn permits_slot(&self, next: u8, slots: u128) -> bool {
        // Bit zero is the next slot, bit 127 the previous sequence. Do not
        // advance past an outstanding MPDU in the peer's reordering window.
        let pending = slots.rotate_right(u32::from(next));
        pending & 1 == 0
            && self
                .window()
                .is_none_or(|window| pending.trailing_zeros() > u128::BITS - u32::from(window))
    }

    pub(super) fn allows_amsdu(&self) -> bool {
        matches!(self, Self::Accepted { amsdu: true, .. })
    }

    pub(super) fn receive(
        &mut self,
        data: &[u8],
        peer: &Candidate,
        local: [u8; 6],
        now: Option<Duration>,
    ) {
        let Some((header, body, pad)) = management_frame(data, peer) else {
            return;
        };
        if header[0] != ACTION || header[1] & !0x08 != 0 || header[4..10] != local {
            return;
        }
        match body[pad..] {
            [
                BLOCK_ACK,
                1,
                token,
                status_lo,
                status_hi,
                lo,
                hi,
                time_lo,
                time_hi,
                ..,
            ] => {
                let Self::Requested {
                    token: expected,
                    amsdu,
                    deadline,
                } = *self
                else {
                    return;
                };
                if deadline.is_some_and(|due| now.is_none_or(|now| now >= due)) {
                    *self = Self::Idle;
                    return;
                }
                if expected != token {
                    return;
                }
                let params = u16::from_le_bytes([lo, hi]);
                if params & 0x3c != 0 {
                    return;
                }
                let window = params >> 6;
                *self = if [status_lo, status_hi] == [0, 0]
                    && params & IMMEDIATE != 0
                    && (1..=WINDOW).contains(&window)
                {
                    let tu = u16::from_le_bytes([time_lo, time_hi]);
                    let timer = if tu == 0 {
                        None
                    } else {
                        let Some(now) = now else {
                            *self = Self::Idle;
                            return;
                        };
                        let timeout = Duration::from_micros(u64::from(tu) * 1024);
                        Some(Inactivity {
                            token,
                            timeout,
                            deadline: now.saturating_add(timeout),
                        })
                    };
                    Self::Accepted {
                        timer,
                        window: window as u8,
                        amsdu: amsdu && params & 1 != 0,
                    }
                } else {
                    Self::Idle
                };
            }
            // DELBA from the recipient, TID 0. Ignore teardown for the reverse direction.
            [BLOCK_ACK, 2, _, flags, _, _, ..] if flags & 0xf8 == 0 => *self = Self::Idle,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_matching_recipient_can_establish_or_end_the_tx_window() {
        let peer = Candidate {
            bssid: [2; 6],
            interval: 100,
            gp2: 0,
            tsf: 0,
            dtim: None,
            channel: 6,
            psk_ccmp: true,
            sae: Default::default(),
            security: None,
            rates: Default::default(),
            short_slot: false,
        };
        let local = [4; 6];
        let mut ba = Agreement::default();
        assert!(!ba.allows_amsdu());
        assert_eq!(
            ba.request(7, [0x10, 2], false, None),
            [3, 0, 7, 2, 16, 0, 0, 0x10, 2]
        );
        let mut data = [0; 99];
        data[0] = 35;
        data[3] = 0x20;
        data[12] = 3;
        data[42] = 6;
        data[64] = ACTION;
        data[68..74].copy_from_slice(&local);
        data[74..86].fill(2);
        data[90..].copy_from_slice(&[3, 1, 7, 0, 0, 2, 8, 0, 0]);
        for (offset, mask) in [
            (12, 1),
            (42, 1),
            (65, 64),
            (68, 1),
            (74, 1),
            (92, 1),
            (95, 4),
        ] {
            let mut bad = data;
            bad[offset] ^= mask;
            ba.receive(&bad, &peer, local, None);
            assert!(matches!(ba, Agreement::Requested { token: 7, .. }));
        }
        ba.receive(&data[..98], &peer, local, None);
        assert!(ba.window().is_none());
        ba.receive(&data, &peer, local, None);
        assert_eq!(ba.window(), Some(32));
        assert!(!ba.allows_amsdu());
        assert!(ba.permits_slot(2, 1 << 99));
        assert!(!ba.permits_slot(2, 1 << 98));
        assert!(!ba.permits_slot(2, 1 << 2));
        let mut teardown = data;
        teardown[0] = 32;
        teardown[90..96].copy_from_slice(&[3, 2, 0, 8, 37, 0]);
        ba.receive(&teardown, &peer, local, None);
        assert_eq!(ba.window(), Some(32));
        teardown[93] = 0;
        ba.receive(&teardown, &peer, local, None);
        ba.receive(&data, &peer, local, None);
        assert!(ba.window().is_none());
        assert!(!ba.allows_amsdu());
        assert!(ba.permits_slot(2, 1 << 98));
        // The peer cannot enable aggregation unilaterally. The
        // agreement ends on recipient teardown.
        data[95] |= 1;
        for requested in [false, true] {
            ba.request(7, [0, 0], requested, None);
            assert!(!ba.allows_amsdu());
            ba.receive(&data, &peer, local, None);
            assert_eq!(ba.window(), Some(32));
            assert_eq!(ba.allows_amsdu(), requested);
            ba.receive(&teardown, &peer, local, None);
            assert!(!ba.allows_amsdu());
        }
        // A peer can impose a finite timeout even though we requested
        // zero. Without a clock we must not treat it as unlimited.
        ba.request(7, [0, 0], true, None);
        data[97..99].copy_from_slice(&257u16.to_le_bytes());
        ba.receive(&data, &peer, local, None);
        assert_eq!(ba.window(), None);
        assert!(!ba.allows_amsdu());
        ba.request(7, [0, 0], true, None);
        let start = Duration::from_secs(5);
        let timeout = Duration::from_micros(257 * 1024);
        ba.receive(&data, &peer, local, Some(start));
        let last = start + timeout - Duration::from_nanos(1);
        assert!(ba.at(Some(last)).allows_amsdu());
        ba.submitted(Some(last));
        assert_eq!(ba.at(Some(start + timeout)).window(), Some(32));
        let end = last + timeout;
        assert_eq!(ba.at(Some(end)).window(), None);
        assert!(!ba.at(Some(end)).allows_amsdu());
        ba.submitted(Some(end));
        assert_eq!(ba.window(), None);
        assert!(!ba.allows_amsdu());
        let ready = end + Duration::from_secs(1);
        assert!(ba.renew(Some(end), [0, 0], 0, 5).is_none());
        assert!(ba.renew(Some(ready), [0, 0], 1, 5).is_none());
        assert_eq!(
            ba.renew(Some(ready), [0x30, 1], 0, COUNT - 2),
            Some([3, 0, 8, 3, 16, 0, 0, 0x30, 1])
        );
        ba.receive(&data, &peer, local, Some(ready));
        assert_eq!(ba.window(), None);
        assert!(ba.renew(Some(ready), [0, 0], 0, 5).is_none());
        data[92] = 8;
        let reply = ready + RESPONSE_INTERVAL - Duration::from_nanos(1);
        ba.receive(&data, &peer, local, Some(reply));
        assert!(ba.allows_amsdu());
        ba.submitted(Some(reply + timeout));
        assert!(
            ba.renew(
                Some(reply + timeout + RESPONSE_INTERVAL),
                [0, 0],
                0,
                COUNT - 1
            )
            .is_none()
        );
        assert!(matches!(ba, Agreement::Idle));
        data[92] = 7;
        data[97..99].fill(0);
        // A late response must not restart aggregation after the request timed out.
        ba.request(7, [0, 0], true, Some(start));
        let due = start + Duration::from_secs(1);
        assert!(matches!(ba, Agreement::Requested {deadline: Some(t), ..} if t == due));
        ba.receive(&data, &peer, local, Some(due));
        assert_eq!(ba.window(), None);
        assert!(!ba.allows_amsdu());
        for (status, policy, size) in [(37, 2, 16), (0, 0, 16), (0, 2, 0), (0, 2, 17)] {
            ba.request(7, [0, 0], true, None);
            data[93..97].copy_from_slice(&[status, 0, policy, size]);
            ba.receive(&data, &peer, local, None);
            assert!(matches!(ba, Agreement::Idle));
            assert!(!ba.allows_amsdu());
        }
    }
}
