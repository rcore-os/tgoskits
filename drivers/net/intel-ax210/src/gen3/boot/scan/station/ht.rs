//! HT20 single-stream and WMM admission parameters for one BSS.

const TGG_PROTECT: u32 = 1 << 3;
const HT_PROTECT: u32 = (1 << 23) | (1 << 24);

#[derive(Clone, Copy, Default)]
pub(super) struct Elements {
    rx_mcs: Option<u8>,
    operation: bool,
    unsupported_basic_mcs: bool,
    protection: u32,
    ambiguous: bool,
    wmm_seen: bool,
    wmm: Option<Wmm>,
}

impl Elements {
    // The caller has already validated the primary channel.
    pub(super) fn include(&mut self, id: u8, value: &[u8]) {
        match id {
            45 if value.len() == 26 && self.rx_mcs.is_none() => self.rx_mcs = Some(value[3]),
            42 if value.len() == 1 && value[0] & 2 != 0 => self.protection |= TGG_PROTECT,
            61 if value.len() == 22 && !self.operation => {
                self.operation = true;
                // Only MCS 0..7 can be required of this single-stream receiver.
                self.unsupported_basic_mcs = value[7..16].iter().any(|&byte| byte != 0);
                if matches!(value[2] & 3, 1 | 3) {
                    self.protection |= HT_PROTECT;
                }
            }
            45 | 61 => self.ambiguous = true,
            221 if value.starts_with(&[0, 0x50, 0xf2, 2, 1]) => {
                self.wmm = if self.wmm_seen {
                    None
                } else {
                    Wmm::parse(value)
                };
                self.wmm_seen = true;
            }
            _ => {}
        }
    }

    pub(super) fn rx_mcs(self) -> Option<u8> {
        self.rx_mcs.filter(|_| self.operation && !self.ambiguous)
    }

    pub(super) fn wmm_parameters(self) -> bool {
        self.wmm.is_some()
    }

    pub(super) fn edca(&self) -> Option<&[u8; 32]> {
        self.wmm
            .as_ref()
            .filter(|wmm| wmm.admitted)
            .map(|wmm| &wmm.params)
    }

    pub(super) fn eligible_mcs(self) -> Option<u8> {
        self.rx_mcs()
            .filter(|&mask| !self.unsupported_basic_mcs && self.edca().is_some() && mask & 1 != 0)
    }

    pub(super) fn narrow(&mut self, reply: Self) {
        self.rx_mcs = self
            .eligible_mcs()
            .zip(reply.eligible_mcs())
            .map(|(a, b)| a & b);
        self.protection |= reply.protection;
        // Only the association response specifies the final contention windows.
        self.wmm = self.edca().and(reply.wmm);
    }
}

// WMM Parameter v1 has one record per AC in any order. TID 0 cannot
// use AC_BE when the AP requires admission control.
#[derive(Clone, Copy)]
struct Wmm {
    admitted: bool,
    params: [u8; 32],
}

impl Wmm {
    fn parse(value: &[u8]) -> Option<Self> {
        let mut params = [0; 32];
        if value.len() != 24 || value[5] != 1 {
            return None;
        }
        let mut categories = 0u8;
        let mut admitted = false;
        for ac in value[8..].as_chunks::<4>().0 {
            if ac[0] & 0xf == 0 || ac[1] & 0xf > ac[1] >> 4 {
                return None;
            }
            let category = (ac[0] >> 5) & 3;
            if category == 0 {
                admitted = ac[0] & 0x10 == 0;
            }
            categories |= 1 << category;
            // ACI orders BE before BK. MAC_CONTEXT and Gen2 FIFOs use BK first.
            let index = usize::from([1u8, 0, 2, 3][usize::from(category)]);
            let record = &mut params[index * 8..][..8];
            let window = |exp: u8| ((1u16 << exp) - 1u16).to_le_bytes();
            record[..2].copy_from_slice(&window(ac[1] & 15));
            record[2..4].copy_from_slice(&window(ac[1] >> 4));
            record[4] = ac[0] & 15;
            record[5] = 1 << (index + 1);
            let txop = u16::from_le_bytes([ac[2], ac[3]]).checked_mul(32)?;
            record[6..].copy_from_slice(&txop.to_le_bytes());
        }
        (categories == 0xf).then_some(Self { admitted, params })
    }
}

/// The response can only narrow the mode proposed in the request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Legacy,
    Wmm,
    Ht20,
}

impl Mode {
    pub(super) fn limit(self, peer: &Elements) -> Self {
        match self {
            Self::Legacy => Self::Legacy,
            _ if peer.edca().is_none() => Self::Legacy,
            Self::Ht20 if peer.eligible_mcs().is_some() => Self::Ht20,
            _ => Self::Wmm,
        }
    }

    pub(super) fn association_ies(self, out: &mut [u8]) -> usize {
        if self == Self::Legacy {
            return 0;
        }
        let mut end = 0;
        if self == Self::Ht20 {
            // HT Capabilities, SMPS disabled, 8 KiB with 16 us spacing.
            // No short GI, greenfield, HT40, STBC or LDPC. RX and TX sets match.
            out[..28].fill(0);
            out[..6].copy_from_slice(&[45, 26, 0x0c, 0, 0x1c, 0xff]);
            out[15] = 65; // RX highest supported rate, Mbit/s
            out[17] = 1; // TX MCS set defined
            end = 28;
        }
        // WMM Information v1, no U-APSD.
        out[end..end + 9].copy_from_slice(&[221, 7, 0, 0x50, 0xf2, 2, 0, 1, 0]);
        end + 9
    }

    pub(super) fn configure(self, peer: &Elements, mac: &mut [u8]) {
        // ERP protects legacy OFDM independently of EDCA and HT admission.
        let mut protection = peer.protection & TGG_PROTECT;
        if self != Self::Legacy
            && let Some(params) = peer.edca()
        {
            mac[56] = 1; // MAC_QOS_FLG_UPDATE_EDCA
            mac[60..92].copy_from_slice(params);
            if self == Self::Ht20 {
                mac[56] |= 2; // MAC_QOS_FLG_TGN
                protection |= peer.protection & HT_PROTECT;
            }
        }
        mac[40..44].copy_from_slice(&protection.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn association_offer_limits_the_response_and_mac_context() {
        let mut ies = [0x55; 38];
        assert_eq!(Mode::Legacy.association_ies(&mut ies), 0);
        assert_eq!(Mode::Wmm.association_ies(&mut ies), 9);
        let wmm_info = [221, 7, 0, 0x50, 0xf2, 2, 0, 1, 0];
        assert_eq!(ies[..9], wmm_info);
        assert_eq!(Mode::Ht20.association_ies(&mut ies), 37);
        assert_eq!(&ies[..6], &[45, 26, 12, 0, 28, 255]);
        assert_eq!(&ies[6..15], &[0; 9]);
        assert_eq!(&ies[15..18], &[65, 0, 1]);
        assert_eq!(&ies[18..28], &[0; 10]);
        assert_eq!(ies[28..37], wmm_info);
        assert_eq!(ies[37], 0x55);

        let mut peer = Elements::default();
        peer.include(45, &ies[2..28]);
        assert_eq!(Mode::Ht20.limit(&peer), Mode::Legacy);
        peer.include(
            221,
            &[
                0, 0x50, 0xf2, 2, 1, 1, 0, 0, 3, 0xa4, 0, 0, 0x23, 0xa4, 0, 0, 0x42, 0x43, 94, 0,
                0x62, 0x32, 47, 0,
            ],
        );
        assert_eq!(Mode::Ht20.limit(&peer), Mode::Wmm);
        let mut operation = [0; 22];
        operation[0] = 6;
        operation[2] = 3; // mixed mode
        let mut scan = peer;
        scan.include(61, &operation);
        scan.include(42, &[2]);
        assert_eq!(Mode::Ht20.limit(&scan), Mode::Ht20);
        assert_eq!(Mode::Legacy.limit(&scan), Mode::Legacy);
        assert_eq!(Mode::Wmm.limit(&scan), Mode::Wmm);

        let mut mac = [0; 148];
        Mode::Ht20.configure(&scan, &mut mac);
        assert_eq!(mac[56], 3);
        assert_eq!(&mac[40..44], &[8, 0, 0x80, 1]);
        operation[7] = 1; // required MCS 8 is outside our RX set
        peer.include(61, &operation);
        scan.narrow(peer);
        assert_eq!(Mode::Ht20.limit(&scan), Mode::Wmm);
        let mut mac = [0; 148];
        Mode::Wmm.configure(&scan, &mut mac);
        assert_eq!(mac[56], 1);
        assert_eq!(&mac[40..44], &[8, 0, 0, 0]);
        scan.narrow(Elements::default());
        assert_eq!(Mode::Ht20.limit(&scan), Mode::Legacy);
        let mut mac = [0; 148];
        Mode::Legacy.configure(&scan, &mut mac);
        assert_eq!(&mac[40..44], &[8, 0, 0, 0]);
        assert_eq!(mac[56], 0);

        // ERP protection applies to 2.4 GHz OFDM only, even when the
        // same element is present in a 5 GHz association response.
        for (channel, expected) in [(6, 8), (36, 0)] {
            let mut rates = super::super::rate::Supported::default();
            rates.include(&[12], channel);
            let associated = rates.associated(&[42, 1, 2], channel).unwrap();
            let mut mac = [0; 148];
            Mode::Legacy.configure(&associated.ht, &mut mac);
            assert_eq!(&mac[40..44], &[expected, 0, 0, 0]);
        }
    }
}
