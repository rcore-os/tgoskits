//! Select one infrastructure BSS and bind an unassociated station to its PHY.
use super::{BootError, Nic, Plan, Prepared, SaeCompatibility};

mod ht;
mod power;
mod rate;

const BIND_START: usize = super::SCAN_START + super::SCAN_COMMANDS.len();
const ADD_STA: usize = BIND_START + 4;
const RESERVE: usize = ADD_STA + 2;
const ACTIVATE: usize = RESERVE + 1;

#[cfg(any(feature = "sae-auth", test))]
#[derive(Clone)]
struct SecurityElements {
    rsn: crate::gen3::Vec<u8>,
    extension: Option<crate::gen3::Vec<u8>>,
}

#[derive(Clone)]
pub(super) struct Candidate {
    pub(super) bssid: [u8; 6],
    interval: u16,
    pub(super) gp2: u32,
    tsf: u64,
    pub(super) dtim: Option<(u8, u8)>,
    pub(super) channel: u8,
    pub(super) psk_ccmp: bool,
    pub(super) sae: SaeCompatibility,
    #[cfg(any(feature = "sae-auth", test))]
    security: Option<SecurityElements>,
    rates: rate::Supported,
    short_slot: bool,
}

fn unicast(addr: &[u8; 6]) -> bool {
    addr[0] & 1 == 0 && *addr != [0; 6]
}

impl Candidate {
    pub(super) fn ht20_rx_mcs(&self) -> Option<u8> {
        self.rates.ht.rx_mcs()
    }

    pub(super) fn wmm_parameters(&self) -> bool {
        self.rates.ht.wmm_parameters()
    }

    pub(super) fn common_ht20_mcs(&self, plan: &Plan) -> Option<u8> {
        self.rates
            .ht
            .eligible_mcs()
            .filter(|_| plan.allows_ht20(self.channel))
    }

    fn configure_mac_rates(&self, mac: &mut [u8; 148]) {
        (mac[32], mac[36]) = self.rates.ack_rates(self.channel);
        mac[48] = if self.short_slot { 1 << 4 } else { 0 };
    }

    fn dtim_clocks(&self, count: u8) -> (u32, u64) {
        // Each TU is 1024 us. Only the 32-bit device clock discards
        // whole GP2 periods; the beacon TSF needs the full offset.
        let offset = u64::from(count) * u64::from(self.interval) * 1024;
        (
            self.gp2.wrapping_add(offset as u32),
            self.tsf.wrapping_add(offset),
        )
    }

    pub(super) fn joinable_for(&self, mode: super::ScanMode) -> bool {
        // The live SAE handoff requires an associated MAC with DTIM timing.
        #[cfg(any(feature = "sae-auth", test))]
        if mode == super::ScanMode::SaeStation && self.dtim.is_none() {
            return false;
        }
        self.rates.can_start(self.channel)
            && if mode.is_sae() {
                matches!(
                    self.sae,
                    SaeCompatibility::HashToElement | SaeCompatibility::HuntingAndPecking
                )
            } else {
                self.psk_ccmp
            }
    }

    pub(super) fn parse(frame: &[u8], pad: usize, ssid: &[u8], channel: u8) -> Option<Self> {
        let bssid = frame.get(16..22)?.try_into().ok()?;
        if !unicast(&bssid) || frame[10..16] != bssid {
            return None;
        }
        let fixed = frame.get(24 + pad..36 + pad)?;
        let interval = u16::from_le_bytes([fixed[8], fixed[9]]);
        if interval == 0 {
            return None;
        }
        let mut ies = &frame[36 + pad..];
        let mut dtim = None;
        let mut tim_seen = false;
        let mut matched = false;
        let mut rates = rate::Supported::default();
        let mut rsn = None;
        let mut rsnxe = None;
        let mut duplicate_extension = false;
        while !ies.is_empty() {
            let (header, rest) = ies.split_at_checked(2)?;
            let (value, next) = rest.split_at_checked(usize::from(header[1]))?;
            match header[0] {
                0 if matched || value != ssid => return None,
                0 => matched = true,
                5 => {
                    dtim = match value {
                        [count, period, _, _, ..]
                            if !tim_seen && frame[0] == 0x80 && count < period =>
                        {
                            Some((*count, *period))
                        }
                        _ => None,
                    };
                    tim_seen = true;
                }
                48 if rsn.is_some() => return None,
                // Borrow complete elements during parsing. SAE
                // validation needs their IDs and original length fields.
                48 => rsn = Some(&ies[..2 + value.len()]),
                244 => {
                    duplicate_extension |= rsnxe.replace(&ies[..2 + value.len()]).is_some();
                }
                id => rates.include_element(id, value, channel)?,
            }
            ies = next;
        }
        let security = rsn.filter(|_| fixed[10] & 0x13 == 0x11);
        matched.then(|| Self {
            bssid,
            rates,
            sae: check_sae(security.filter(|_| !duplicate_extension), rsnxe),
            #[cfg(any(feature = "sae-auth", test))]
            security: security
                .filter(|_| !duplicate_extension)
                .map(|ie| SecurityElements {
                    rsn: ie.to_vec(),
                    extension: rsnxe.map(<[u8]>::to_vec),
                }),
            short_slot: channel > 13 || fixed[11] & 4 != 0,
            channel,
            interval,
            gp2: 0,
            tsf: u64::from_le_bytes(fixed[..8].try_into().unwrap()),
            dtim,
            psk_ccmp: security.is_some_and(|ie| psk_ccmp(&ie[2..])),
        })
    }
}

#[cfg(not(any(feature = "sae-preflight", test)))]
fn check_sae(_: Option<&[u8]>, _: Option<&[u8]>) -> SaeCompatibility {
    SaeCompatibility::Unchecked
}

#[cfg(any(feature = "sae-preflight", test))]
fn check_sae(rsn: Option<&[u8]>, extension: Option<&[u8]>) -> SaeCompatibility {
    use wpa_core::{Mode, PweMethod};

    let Some(rsn) = rsn else {
        return SaeCompatibility::Incompatible;
    };
    // The first RSNXE capability octet follows its ID and length. Select
    // one method before validation, never retry with a weaker mode.
    let h2e = extension
        .and_then(|ie| ie.get(2))
        .is_some_and(|bits| bits & 0x20 != 0);
    let (method, result) = if h2e {
        (PweMethod::Direct, SaeCompatibility::HashToElement)
    } else {
        (PweMethod::Loop, SaeCompatibility::HuntingAndPecking)
    };
    match Mode::Wpa3(method).validate_ap(rsn, extension) {
        Ok(()) => result,
        Err(_) => SaeCompatibility::Incompatible,
    }
}

fn suites<'a>(data: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (count, rest) = data.split_at_checked(2)?;
    let len = usize::from(u16::from_le_bytes([count[0], count[1]])) * 4;
    let (list, tail) = rest.split_at_checked(len)?;
    *data = tail;
    Some(list)
}

fn psk_ccmp(data: &[u8]) -> bool {
    let Some(mut rest) = data.strip_prefix(&[1, 0, 0, 15, 172, 4]) else {
        return false;
    };
    let (Some(pairwise), Some(akm)) = (suites(&mut rest), suites(&mut rest)) else {
        return false;
    };
    // RSN capabilities may be absent, but never truncated. This station
    // does not negotiate protected management frames (MFPR is bit 6).
    const MFPR: u8 = 1 << 6;
    let compatible = match rest {
        [] => true,
        [low, _, ..] => low & MFPR == 0,
        [_] => false,
    };
    compatible
        && pairwise.as_chunks::<4>().0.contains(&[0, 15, 172, 4])
        && akm.as_chunks::<4>().0.contains(&[0, 15, 172, 2])
}

pub(in crate::gen3::boot) fn device_address(nic: &Nic<'_>) -> Result<[u8; 6], BootError> {
    // TY uses the 22000 CSR base. Prefer the OEM strap, then the OTP.
    for base in [0x388, 0x380] {
        let [a, b, c, d] = u32::from_le(nic.bar.read(base)).to_be_bytes();
        let [_, _, e, f] = u32::from_le(nic.bar.read(base + 4)).to_be_bytes();
        let address = [a, b, c, d, e, f];
        if unicast(&address) {
            return Ok(address);
        }
    }
    Err(BootError::Address)
}

impl Prepared {
    // MAC_CONTEXT_CMD MODIFY after M4. Synchronize the associated station
    // with the AP's TIM and let the host perform both CCMP checks.
    fn activate_station(
        &mut self,
        nic: &Nic<'_>,
        cursor: &mut usize,
        ap: &Candidate,
        aid: u16,
        mode: ht::Mode,
    ) -> Result<(), BootError> {
        let Some((count, period)) = ap.dtim else {
            return Ok(());
        };
        let (dtim_gp2, dtim_tsf) = ap.dtim_clocks(count);
        const START: usize = 3136;
        self.descriptor(ACTIVATE, START, 148)?;
        let buffer = self.scan_commands.as_mut().ok_or(BootError::ScanConfig)?;
        buffer.complete_for_cpu(2560..2716);
        let mut cmd = [0u8; 156];
        for (index, b) in cmd.iter_mut().enumerate() {
            *b = buffer.read_cpu(2560 + index).ok_or(BootError::ScanConfig)?;
        }
        cmd[2] = ACTIVATE as u8;
        let mac = &mut cmd[8..];
        mac[4] = 2;
        mode.configure(&ap.rates.ht, mac);
        mac[100] = 1;
        mac[104..108].copy_from_slice(&dtim_gp2.to_le_bytes());
        mac[108..116].copy_from_slice(&dtim_tsf.to_le_bytes());
        mac[124..128].copy_from_slice(&(u32::from(ap.interval) * u32::from(period)).to_le_bytes());
        mac[136..138].copy_from_slice(&aid.to_le_bytes());
        mac[140..144].copy_from_slice(&ap.gp2.to_le_bytes());
        for (index, b) in cmd.iter().enumerate() {
            buffer.set_cpu(START + index, *b);
        }
        buffer.prepare_for_device(START..START + cmd.len());
        nic.send(ACTIVATE)?;
        self.rings
            .wait_for(nic, cursor, 0x128, Some(ACTIVATE as u16), |_| Ok(()))
    }

    pub(super) fn bind_station(
        &mut self,
        nic: &Nic<'_>,
        cursor: &mut usize,
        plan: &Plan,
        station: &Candidate,
        mode: super::ScanMode,
    ) -> Result<[u8; 6], BootError> {
        // Unused tail of the pinned command page, after the 1940-byte scan.
        // PHY 0, MAC 0, TSF 0. Never mark the station associated here.
        let addr = device_address(nic)?;
        let lmac = u8::from(station.channel >= 14);
        let mut mac = [0u8; 148];
        mac[4] = 1; // ADD
        let listener = mode == super::ScanMode::Monitor;
        mac[8] = if listener { 2 } else { 5 }; // LISTENER or BSS_STA
        mac[16..22].copy_from_slice(&addr);
        mac[24..30].copy_from_slice(&station.bssid);
        station.configure_mac_rates(&mut mac);
        if listener {
            // Keep the station union clear and request beacons only. No
            // promiscuous data, CRC trailer or probe-request filters.
            mac[52] = 0x40;
        } else {
            // A station without DTIM timing may never issue MAC MODIFY.
            if mode.active() {
                ht::Mode::Legacy.configure(&station.rates.ht, &mut mac);
            }
            mac[52] = if mode.active() { 0x5c } else { 0x44 };
            mac[116..118].copy_from_slice(&station.interval.to_le_bytes());
            mac[132] = 10;
        }
        let mut phy = [0u8; 32];
        phy[4] = 1; // ADD the selected channel directly.
        phy[8] = station.channel;
        phy[12] = 1 - lmac;
        phy[16] = lmac;
        let mut rlc = [0u8; 32];
        rlc[4..8].copy_from_slice(&(0x1400 | plan.rx << 1).to_le_bytes());
        let mut binding = [0u8; 28];
        binding[4] = 1;
        binding[12..20].fill(0xff); // unused MAC slots
        binding[24] = lmac;
        for (i, (start, command, body)) in [
            (2752, 0x108u16, phy.as_slice()),
            (2816, 0x508, &rlc),
            (2560, 0x128, &mac),
            (2880, 0x12b, &binding),
        ]
        .into_iter()
        .enumerate()
        {
            let index = BIND_START + i;
            self.descriptor(index, start, body.len())?;
            let buffer = self.scan_commands.as_mut().ok_or(BootError::ScanConfig)?;
            let [cmd, group] = command.to_le_bytes();
            let header = [
                cmd,
                group,
                index as u8,
                0,
                body.len() as u8,
                0,
                0,
                if group == 5 { 2 } else { 0 },
            ];
            for (offset, byte) in header.into_iter().chain(body.iter().copied()).enumerate() {
                buffer.set_cpu(start + offset, byte);
            }
            buffer.prepare_for_device(start..start + 8 + body.len());
            nic.send(index)?;
            self.rings
                .wait_for(nic, cursor, command, Some(index as u16), |data| {
                    if command == 0x12b {
                        let status = data.try_into().map(u32::from_le_bytes).unwrap_or(u32::MAX);
                        if status != 0 {
                            return Err(BootError::Binding(status));
                        }
                    }
                    Ok(())
                })?;
        }
        Ok(addr)
    }
}

mod management;
pub(in crate::gen3) use management::Management;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dtim_keeps_full_tsf_across_a_device_clock_period() {
        let mut beacon = [0u8; 48];
        beacon[0] = 0x80;
        beacon[10] = 2;
        beacon[16] = 2;
        beacon[24..32].copy_from_slice(&17u64.to_le_bytes());
        beacon[32..34].copy_from_slice(&32768u16.to_le_bytes());
        beacon[36..].copy_from_slice(&[0, 4, b't', b'e', b's', b't', 5, 4, 128, 129, 0, 0]);
        let mut ap = Candidate::parse(&beacon, 0, b"test", 11).unwrap();
        ap.gp2 = 99;
        // 128 beacon intervals of 32768 TU span exactly 2^32 microseconds.
        assert_eq!(ap.dtim_clocks(ap.dtim.unwrap().0), (99, (1u64 << 32) + 17));
        ap.gp2 = u32::MAX;
        ap.tsf = u64::MAX;
        ap.interval = 100;
        assert_eq!(ap.dtim_clocks(1), (102399, 102399));

        // Conflicting TIM elements cannot establish a wake schedule.
        let mut ambiguous = beacon.to_vec();
        ambiguous.extend_from_slice(&[5, 4, 0, 1, 0, 0]);
        assert!(
            Candidate::parse(&ambiguous, 0, b"test", 11)
                .unwrap()
                .dtim
                .is_none()
        );
    }

    #[test]
    fn station_prefers_a_timed_beacon_over_an_untimed_response_from_the_same_ap() {
        use super::super::{Plan, ScanMode, ScanSelection};
        let plan = Plan {
            tx: 1,
            rx: 1,
            valid: 1,
            active: 1,
            ht20: 1,
        };
        let mut probe = [0u8; 126];
        probe[0] = 62;
        probe[12] = 3;
        probe[40] = 30;
        probe[42] = 1;
        probe[64] = 0x50;
        probe[74] = 2;
        probe[80] = 2;
        probe[96] = 100;
        probe[98] = 0x11;
        probe[100..].copy_from_slice(&[
            0, 4, b't', b'e', b's', b't', 48, 18, 1, 0, 0, 15, 172, 4, 1, 0, 0, 15, 172, 4, 1, 0,
            0, 15, 172, 2,
        ]);
        let mut beacon = probe.to_vec();
        beacon[0] += 6;
        beacon[40] = 55;
        beacon[64] = 0x80;
        beacon[44] = 99;
        beacon.extend_from_slice(&[5, 4, 1, 2, 0, 0]);
        let mut scan = ScanSelection::default();
        let mode = ScanMode::Station;
        assert!(scan.observe(&probe, &plan, b"test", mode).is_some());
        let selected = scan
            .observe(&beacon, &plan, b"test", mode)
            .expect("timed beacon");
        assert_eq!(selected.dtim, Some((1, 2)));
        assert_eq!(selected.gp2, 99);
        assert!(scan.observe(&probe, &plan, b"test", mode).is_none());
        let mut response = beacon.clone();
        response[64] = 0x50;
        response[40] = 20;
        assert!(scan.observe(&response, &plan, b"test", mode).is_none());
        assert_eq!(scan.report.target_signal_dbm, Some(-55));
        assert_eq!(
            scan.alternates.capacity(),
            0,
            "single BSS allocated peer storage"
        );
        // Resolving timing within one BSS must not discard a better peer.
        let mut other = probe;
        other[74] = 4;
        other[80] = 4;
        other[40] = 40;
        for frames in [
            [probe.as_slice(), other.as_slice(), beacon.as_slice()],
            [beacon.as_slice(), other.as_slice(), probe.as_slice()],
        ] {
            let mut choice = ScanSelection::default();
            for frame in frames {
                choice.observe(frame, &plan, b"test", mode);
            }
            let (report, selected) = choice.finish(mode).unwrap();
            let selected = selected.unwrap();
            assert_eq!(report.target_signal_dbm, Some(-40));
            assert_eq!(selected.bssid[0], 4);
            assert_eq!(selected.dtim, None);
        }
        // A distinct AP must not inherit this beacon's clock.
        probe[74] = 4;
        probe[80] = 4;
        assert!(
            scan.observe(&probe, &plan, b"test", mode)
                .unwrap()
                .dtim
                .is_none()
        );
        assert!(matches!(scan.finish(mode), Ok((_, Some(_)))));
    }

    #[test]
    fn station_requires_matching_channel_and_complete_security_suites() {
        let mut beacon = [0u8; 65];
        beacon[10] = 2;
        beacon[16] = 2;
        beacon[32] = 100;
        beacon[34] = 0x11;
        beacon[36..45].copy_from_slice(&[0, 4, b't', b'e', b's', b't', 3, 1, 11]);
        beacon[45..].copy_from_slice(&[
            48, 18, 1, 0, 0, 15, 172, 4, 1, 0, 0, 15, 172, 4, 1, 0, 0, 15, 172, 2,
        ]);
        let candidate = |data: &[u8]| Candidate::parse(data, 0, b"test", 11);
        let target = candidate(&beacon).unwrap();
        assert!(target.psk_ccmp);
        // A transition BSS can offer both PSK and SAE with optional PMF.
        let mut transition = [0u8; 71];
        transition[..65].copy_from_slice(&beacon);
        transition[46] = 24;
        transition[59] = 2;
        transition[65..].copy_from_slice(&[0, 15, 172, 8, 0x80, 0]);
        assert!(candidate(&transition).unwrap().psk_ccmp);
        assert_eq!(
            candidate(&transition).unwrap().sae,
            SaeCompatibility::HuntingAndPecking
        );
        let mut h2e = transition.to_vec();
        h2e.extend_from_slice(&[244, 1, 0x20]);
        assert_eq!(
            candidate(&h2e).unwrap().sae,
            SaeCompatibility::HashToElement
        );
        h2e[73] = 0x21;
        assert_eq!(candidate(&h2e).unwrap().sae, SaeCompatibility::Incompatible);
        h2e[73] = 0x20;
        h2e.extend_from_slice(&[244, 1, 0x20]);
        assert_eq!(candidate(&h2e).unwrap().sae, SaeCompatibility::Incompatible);
        let mut sae_only = beacon.to_vec();
        sae_only[46] += 2;
        sae_only[64] = 8;
        sae_only.extend_from_slice(&[0xc0, 0]);
        let sae = candidate(&sae_only).unwrap();
        assert_eq!(sae.sae, SaeCompatibility::HuntingAndPecking);
        assert!(sae.joinable_for(super::super::ScanMode::Sae));
        assert!(!sae.joinable_for(super::super::ScanMode::SaeStation));
        let mut timed = sae_only.clone();
        timed[0] = 0x80;
        timed.extend_from_slice(&[5, 4, 0, 1, 0, 0]);
        assert!(
            candidate(&timed)
                .unwrap()
                .joinable_for(super::super::ScanMode::SaeStation)
        );
        assert!(!sae.joinable_for(super::super::ScanMode::Station));
        sae_only[65] = 0x80;
        assert_eq!(
            candidate(&sae_only).unwrap().sae,
            SaeCompatibility::Incompatible
        );
        transition[69] |= 0x40;
        assert!(!candidate(&transition).unwrap().psk_ccmp);
        transition[69] = 0x80;
        transition[46] -= 1;
        assert!(!candidate(&transition[..70]).unwrap().psk_ccmp);
        let mut data = [0u8; 64 + 65];
        data[0] = 65;
        data[12] = 3;
        data[42] = 11;
        data[64..].copy_from_slice(&beacon);
        data[64] = 0x80;
        data[68..74].fill(0xff);
        data[88] = 42;
        // The first matching BSS is passive-only. A later eligible BSS on
        // the same SSID must still be considered for station mode.
        let plan = super::super::Plan {
            tx: 1,
            rx: 1,
            valid: (1 << 10) | (1 << 13),
            active: 1 << 13,
            ht20: 1 << 13,
        };
        let mut scan = super::super::ScanSelection::default();
        let mode = super::super::ScanMode::Station;
        assert!(scan.observe(&data, &plan, b"test", mode).is_none());
        let mut upper = data;
        upper[42] = 36;
        upper[106..109].copy_from_slice(&[1, 1, 2]);
        assert!(scan.observe(&upper, &plan, b"test", mode).is_none());
        upper[108] = 0x8c;
        assert!(
            Candidate::parse(&upper[64..], 0, b"test", 36)
                .unwrap()
                .joinable_for(super::super::ScanMode::Station)
        );
        // A required HT PHY or CCK rate cannot be satisfied by this
        // legacy 5 GHz association. Do not latch the incompatible BSS.
        for basic in [0xff, 0x82] {
            let mut incompatible = upper.to_vec();
            incompatible.extend_from_slice(&[50, 1, basic]);
            incompatible[0] += 3;
            assert!(scan.observe(&incompatible, &plan, b"test", mode).is_none());
        }
        // A 5 GHz beacon can omit DS Parameters. Its HT Operation still
        // identifies the primary channel, even for a legacy station.
        let mut ht = upper.to_vec();
        ht.extend_from_slice(&[61, 22, 40]);
        ht.extend_from_slice(&[0; 21]);
        ht[0] += 24;
        assert!(scan.observe(&ht, &plan, b"test", mode).is_none());
        ht[upper.len() + 2] = 36;
        let mut truncated = ht.clone();
        truncated.pop();
        truncated[upper.len() + 1] -= 1;
        truncated[0] -= 1;
        assert!(scan.observe(&truncated, &plan, b"test", mode).is_none());
        assert_eq!(
            Candidate::parse(&ht[64..], 0, b"test", 36)
                .unwrap()
                .ht20_rx_mcs(),
            None
        );
        let mut cap = [0u8; 28];
        cap[..2].copy_from_slice(&[45, 26]);
        cap[5] = 0x7f;
        cap[6] = 0xff;
        ht.extend_from_slice(&cap);
        let mut wmm = [
            221, 24, 0, 0x50, 0xf2, 2, 1, 1, 0, 0, 0x23, 0xa4, 0, 0, 3, 0xa4, 0, 0, 0x62, 0x32, 47,
            0, 0x42, 0x43, 94, 0,
        ];
        ht.extend_from_slice(&wmm);
        ht[0] += (cap.len() + wmm.len()) as u8;
        let mut ineligible = ht.clone();
        ineligible.extend_from_slice(&[50, 1, 0xff]);
        ineligible[0] += 3;
        assert!(scan.observe(&ineligible, &plan, b"test", mode).is_none());
        assert_eq!(scan.report.ht20_rx_mcs, None);
        assert!(!scan.report.wmm_parameters);
        assert_eq!(scan.report.sae, SaeCompatibility::Unchecked);
        // Both channels are permitted now. A later stronger eligible BSS
        // must replace the earlier one, including its advertised capabilities.
        let dual = super::super::Plan {
            rx: 3,
            active: plan.valid,
            ..plan
        };
        let mut weak = data;
        weak[40] = 78;
        let mut strong = ht.clone();
        strong[40..42].copy_from_slice(&[80, 52]);
        strong[74] = 4;
        strong[80] = 4;
        // An explicit list without a usable legacy rate must not displace
        // a viable 5 GHz peer, even with a much stronger signal.
        let mut unknown = data.to_vec();
        unknown[40] = 20;
        unknown.extend_from_slice(&[1, 1, 0x7e]);
        unknown[0] += 3;
        let mut choice = super::super::ScanSelection::default();
        assert!(choice.observe(&strong, &dual, b"test", mode).is_some());
        assert!(choice.observe(&unknown, &dual, b"test", mode).is_none());
        assert_eq!(choice.report.channel, Some(36));
        // Extended Supported Rates can supply the shared rate.
        unknown.extend_from_slice(&[50, 1, 12]);
        unknown[0] += 3;
        let selected = choice.observe(&unknown, &dual, b"test", mode).unwrap();
        assert_eq!(selected.channel, 11);
        assert_eq!(selected.rates.initial_rate(), 0x4100);
        // The 5 GHz BSS is stronger only on chain B. An inactive chain
        // must not influence the choice or supply a missing reading.
        for (rx, expected, dbm) in [(1, 11, -78), (2, 36, -52)] {
            let single = super::super::Plan { rx, ..dual };
            let mut choice = super::super::ScanSelection::default();
            choice.observe(&weak, &single, b"test", mode);
            assert_eq!(choice.report.target_signal_dbm, (rx == 1).then_some(-78));
            choice.observe(&strong, &single, b"test", mode);
            assert_eq!(choice.report.channel, Some(expected));
            assert_eq!(choice.report.target_signal_dbm, Some(dbm));
        }
        let mut ranked = super::super::ScanSelection::default();
        assert_eq!(
            ranked.observe(&weak, &dual, b"test", mode).unwrap().channel,
            11
        );
        ineligible[40] = 32;
        assert!(ranked.observe(&ineligible, &dual, b"test", mode).is_none());
        let winner = ranked
            .observe(&strong, &dual, b"test", mode)
            .expect("stronger BSS");
        assert_eq!(winner.channel, 36);
        assert_eq!(ranked.report.channel, Some(36));
        assert_eq!(ranked.report.target_signal_dbm, Some(-52));
        assert!(ranked.report.wmm_parameters);
        for energy in [78, 52, 0, 255] {
            weak[40] = energy;
            assert!(ranked.observe(&weak, &dual, b"test", mode).is_none());
        }
        weak[40] = 40;
        // A stronger same-SSID BSS cannot override an explicit band choice.
        use crate::gen3::StationBand;
        for (band, expected) in [
            (StationBand::Auto, 11),
            (StationBand::Ghz5, 36),
            (StationBand::Ghz2_4, 11),
        ] {
            let mut limited = super::super::Plan { ..dual };
            limited.select_band(mode, band);
            let mut selection = super::super::ScanSelection::default();
            selection.observe(&strong, &limited, b"test", mode);
            selection.observe(&weak, &limited, b"test", mode);
            assert_eq!(selection.report.channel, Some(expected));
        }
        assert_eq!(
            ranked.observe(&weak, &dual, b"test", mode).unwrap().channel,
            11
        );
        assert!(!ranked.report.wmm_parameters);
        assert_eq!(ranked.report.ht20_rx_mcs, None);
        let mut diagnostic = super::super::ScanSelection::default();
        let passive = super::super::ScanMode::Passive;
        assert!(diagnostic.observe(&data, &dual, b"test", passive).is_some());
        assert!(
            diagnostic
                .observe(&strong, &dual, b"test", passive)
                .is_none()
        );
        assert_eq!(diagnostic.report.channel, Some(11));
        let mut unmeasured = super::super::ScanSelection::default();
        assert!(unmeasured.observe(&data, &dual, b"test", mode).is_some());
        assert!(unmeasured.observe(&strong, &dual, b"test", mode).is_some());
        assert_eq!(unmeasured.report.channel, Some(36));
        let selected = scan.observe(&ht, &plan, b"test", mode).unwrap().clone();
        assert_eq!(scan.report.sae, SaeCompatibility::Incompatible);
        assert_eq!(scan.report.ht20_rx_mcs, Some(0x7f));
        assert!(scan.report.wmm_parameters);
        let common = |ies: &[u8]| {
            let mut peer = selected.clone();
            peer.rates = peer.rates.associated(ies, peer.channel).unwrap();
            peer.common_ht20_mcs(&plan)
        };
        let mut reply = ht[upper.len()..].to_vec();
        reply[24 + 5] = 0x8f;
        assert_eq!(common(&reply), Some(0x0f));
        // Use the response parameters, in firmware order BK, BE, VI, VO.
        reply[24 + cap.len() + 14] = 4;
        let agreed = selected.rates.associated(&reply, 36).unwrap();
        let edca = agreed.ht.edca().unwrap();
        assert_eq!(&edca[..8], &[15, 0, 255, 3, 3, 2, 0, 0]);
        assert_eq!(&edca[8..16], &[15, 0, 255, 3, 4, 4, 0, 0]);
        assert_eq!(&edca[16..24], &[7, 0, 15, 0, 2, 8, 192, 11]);
        assert_eq!(&edca[24..], &[3, 0, 7, 0, 2, 16, 224, 5]);
        assert_eq!(common(&reply[..24 + cap.len()]), None);
        assert_eq!(common(&[]), None);
        reply[24 + 5] = 0x8e;
        assert_eq!(common(&reply), None);
        reply[24 + 5] = 0x8f;
        reply.extend_from_slice(&wmm);
        assert_eq!(common(&reply), None);
        reply.truncate(reply.len() - wmm.len());
        reply[24 + cap.len() + 14] |= 0x10; // AC_BE requires admission.
        assert_eq!(common(&reply), None);
        // Two HT Operation elements cannot establish one operating mode.
        let mut duplicate = ht.clone();
        duplicate.extend_from_slice(&ht[upper.len()..upper.len() + 24]);
        assert_eq!(
            Candidate::parse(&duplicate[64..], 0, b"test", 36)
                .unwrap()
                .ht20_rx_mcs(),
            None
        );
        wmm[10] = 3;
        let mut invalid = ht.clone();
        invalid[ht.len() - wmm.len()..].copy_from_slice(&wmm);
        assert!(
            !Candidate::parse(&invalid[64..], 0, b"test", 36)
                .unwrap()
                .wmm_parameters()
        );
        ht.extend_from_slice(&cap);
        assert_eq!(
            Candidate::parse(&ht[64..], 0, b"test", 36)
                .unwrap()
                .ht20_rx_mcs(),
            None
        );
        assert_eq!(selected.channel, 36);
        let mut mac = [0; 148];
        selected.configure_mac_rates(&mut mac);
        assert_eq!(mac[48], 0x10);
        target.configure_mac_rates(&mut mac);
        assert_eq!(mac[48], 0);
        let mut short = beacon;
        short[35] |= 4;
        candidate(&short).unwrap().configure_mac_rates(&mut mac);
        assert_eq!(mac[48], 0x10);
        let timestamp =
            |bytes: &[u8]| super::super::target_beacon(bytes, &target, b"test", None, None);
        assert_eq!(timestamp(&data), Some(42));
        let mut conflicting = data.to_vec();
        conflicting.extend_from_slice(&ht[upper.len()..upper.len() + 24]);
        conflicting[0] += 24;
        assert_eq!(timestamp(&conflicting), None);
        let mut report = super::super::ScanReport::default();
        let mut last = None;
        for (ts, energy, count, span) in [
            (42, [0, 255], 1, None),
            (42, [1, 2], 1, None),
            (40, [120, 110], 1, None),
            (100, [80, 50], 2, Some(58)),
            (90, [1, 2], 2, Some(58)),
            (120, [68, 0], 3, Some(78)),
        ] {
            data[88] = ts;
            data[40..42].copy_from_slice(&energy);
            let signal = super::super::signal_dbm(&data, dual.rx);
            assert_eq!(
                report.record_beacon(&mut last, timestamp(&data).unwrap(), signal),
                count
            );
            assert_eq!(report.monitor_span_us, span);
        }
        assert_eq!(report.monitor_max_gap_us, Some(58));
        assert_eq!(report.monitor_signal_dbm, Some((-68, -50)));
        data[64] = 0x50;
        assert_eq!(timestamp(&data), None);
        data[64] = 0x80;
        data[74] = 4;
        data[80] = 4;
        assert_eq!(timestamp(&data), None);
        assert!(candidate(&beacon[..64]).is_none());
        beacon[59] = 2;
        assert!(!candidate(&beacon).unwrap().psk_ccmp);
        beacon[59] = 1;
        beacon[64] = 8;
        assert!(!candidate(&beacon).unwrap().psk_ccmp);
        beacon[44] = 6;
        assert!(candidate(&beacon).is_none());
    }
}
