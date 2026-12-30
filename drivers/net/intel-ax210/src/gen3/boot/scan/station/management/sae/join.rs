//! Continue only the association returned by the completed SAE exchange.
//! Persistent mode transfers the complete association to the queue owner.

mod bip;
pub(in super::super) mod live;
mod query;
mod rekey;

use core::time::Duration;

use wpa_core::{
    Action, Association, AssociationId, EntropyError, NonceSource, Submission, Supplicant,
};
use zeroize::Zeroizing;

use super::{
    super::{
        ASSOC, Management,
        ccmp::{ManagementKey, Port},
        departure, eapol_key, management_frame, peer_departure, response,
    },
    BootError, Box, Candidate, ERRORS, INT, MPDU, Nic, Prepared, ScanRequest, ScanWait, TxResponse,
};

pub(super) struct Target {
    pub association: Association,
    pub local: [u8; 6],
    pub end: Duration,
}

#[derive(Default, Clone, Copy)]
pub(in crate::gen3::boot::scan) struct Report {
    pub aid: u16,
    pub m2_submitted: bool,
    pub m3_verified: bool,
    pub installed: bool,
    pub acknowledged: bool,
    pub data_frames: u32,
    pub rekeys: u32,
    pub lan_verified: Option<bool>,
}

// One fresh SNonce per attempt. The library handles identical M1 retries.
// If the authenticator changes its challenge, start a fresh transaction.
struct OnceNonce(Option<Zeroizing<[u8; 32]>>);

impl NonceSource for OnceNonce {
    fn fill_nonce(&mut self, out: &mut [u8; 32]) -> Result<(), EntropyError> {
        *out = *self.0.take().ok_or(EntropyError)?;
        Ok(())
    }
}

struct Keys {
    port: Option<Box<Port>>,
    m4_slot: Option<u8>,
    query: query::Query,
    pairwise: Option<ManagementKey>,
    group: Option<bip::GroupKey>,
    state: Box<Supplicant<OnceNonce>>,
    id: AssociationId,
    report: Report,
}

impl Keys {
    fn disconnected(&mut self, data: &[u8], ap: &Candidate, local: [u8; 6]) -> bool {
        let Some((header, body, pad)) = departure(data, ap) else {
            return false;
        };
        if header[1] & 0x40 != 0 {
            return header[4..10] == local
                && self
                    .pairwise
                    .as_mut()
                    .is_some_and(|key| key.receive(header, body, pad, |_| ()).is_some());
        }
        if header[4..10] == local {
            return !self.report.m3_verified && self.pairwise.is_none() && header[1] & !0x08 == 0;
        }
        self.group
            .as_mut()
            .is_some_and(|key| key.verify_departure(header, &body[pad..]))
    }

    fn handle_query(
        &mut self,
        now: Duration,
        data: &[u8],
        ap: &Candidate,
        local: [u8; 6],
        send: impl FnOnce(&[u8; 44]) -> Result<(), BootError>,
    ) -> Option<Result<(), BootError>> {
        let key = self.pairwise.as_mut()?;
        let (header, body, pad) = management_frame(data, ap)?;
        if header[4..10] != local {
            return None;
        }
        if header[0] != 0xd0 {
            // Cleartext class 2/3 errors suggest a peer state mismatch.
            if header[1] & 0x40 == 0
                && matches!(&body[pad..], [6 | 7, 0, ..])
                && self.group.is_some()
                && self.state.ready()
            {
                self.query.begin(now);
            }
            return None;
        }
        if header[1] & 0x40 == 0 {
            return None;
        }
        let (action, transaction) = key.receive(header, body, pad, |plain| match plain {
            [8, action @ (0 | 1), lo, hi] => Some((*action, [*lo, *hi])),
            _ => None,
        })??;
        if action == 1 {
            self.query.response(now, transaction);
            return None;
        }
        Some(
            key.query_frame(ap.bssid, local, true, transaction)
                .ok_or(BootError::Sae)
                .and_then(|frame| send(&frame)),
        )
    }

    fn poll_query(
        &mut self,
        now: Duration,
        waiter: &mut dyn ScanWait,
        ap: &Candidate,
        local: [u8; 6],
    ) -> Result<Option<[u8; 44]>, BootError> {
        let Some(id) = self.query.poll(now, |out| waiter.fill_sae_random(out))? else {
            return Ok(None);
        };
        let key = self.pairwise.as_mut().ok_or(BootError::Sae)?;
        key.query_frame(ap.bssid, local, false, id)
            .map(Some)
            .ok_or(BootError::Sae)
    }

    fn start(
        association: Association,
        aid: u16,
        waiter: &mut dyn ScanWait,
        now: u64,
    ) -> Result<Self, BootError> {
        let mut nonce = Zeroizing::new([0; 32]);
        if !waiter.fill_sae_random(&mut nonce) {
            return Err(BootError::Sae);
        }
        let mut state =
            Box::new(Supplicant::new(OnceNonce(Some(nonce))).map_err(|_| BootError::Sae)?);
        let id = state.start(association, now).map_err(|_| BootError::Sae)?;
        Ok(Self {
            port: None,
            m4_slot: None,
            query: query::Query::default(),
            pairwise: None,
            group: None,
            state,
            id,
            report: Report {
                aid,
                ..Report::default()
            },
        })
    }

    fn advance(
        &mut self,
        input: Option<&[u8]>,
        now: u64,
        send: impl FnOnce(&[u8]) -> Result<(), BootError>,
    ) -> Result<(), BootError> {
        if let Some(key) = input {
            // Group updates are accepted only through the protected port.
            if key.get(6).is_none_or(|flags| flags & 8 == 0) {
                return Ok(());
            }
            self.state
                .receive(self.id, key, now)
                .map_err(|_| BootError::Sae)?;
        } else {
            self.state.tick(now).map_err(|_| BootError::Sae)?;
        }
        let Some((id, action)) = self.state.pending() else {
            return Ok(());
        };
        // Leave M4 pending until the caller selects the key installation mode.
        if let Action::Transmit(packet) = action {
            match packet.get(5..7) {
                Some([0x01, 0x08]) => {
                    let sent = send(packet);
                    let result = if sent.is_ok() {
                        Submission::Submitted
                    } else {
                        Submission::Failed
                    };
                    let confirmed = self.state.confirm(id, result, now);
                    sent?;
                    confirmed.map_err(|_| BootError::Sae)?;
                    self.report.m2_submitted = true;
                    return Ok(());
                }
                Some([0x03, 0x08]) if self.report.m2_submitted => {
                    self.report.m3_verified = true;
                    return Ok(());
                }
                _ => {}
            }
        }
        let _ = self.state.confirm(id, Submission::Failed, now);
        Err(BootError::Sae)
    }

    fn complete(
        &mut self,
        ap: &Candidate,
        local: [u8; 6],
        clock: impl Fn() -> Result<u64, BootError>,
        send: impl FnOnce(&[u8]) -> Result<u8, BootError>,
    ) -> Result<(), BootError> {
        let Some((id, Action::Transmit(packet))) = self.state.pending() else {
            return Err(BootError::Sae);
        };
        if !self.report.m3_verified || packet.get(5..7) != Some(&[3, 8]) {
            let _ = self.state.confirm(id, Submission::Failed, clock()?);
            return Err(BootError::Sae);
        }
        let slot = match send(packet) {
            Ok(slot) => slot,
            Err(error) => {
                let _ = self.state.confirm(id, Submission::Failed, clock()?);
                return Err(error);
            }
        };
        self.m4_slot = Some(slot);
        self.state
            .confirm(id, Submission::Submitted, clock()?)
            .map_err(|_| BootError::Sae)?;
        // A repeated M3 can request another M4 but must never reset replay state.
        if !self.report.installed {
            for step in 0..3 {
                let (id, action) = self.state.pending().ok_or(BootError::Sae)?;
                let installed = match (step, action) {
                    (0, Action::Install(key)) if self.port.is_none() => {
                        if let (Ok(management), Ok(tk)) =
                            (ManagementKey::try_from(key), key.bytes().try_into())
                        {
                            self.port = Some(Box::new(Port::pairwise(tk, local, ap)));
                            self.pairwise = Some(management);
                            true
                        } else {
                            false
                        }
                    }
                    (1, Action::Install(key)) => self
                        .port
                        .as_mut()
                        .is_some_and(|port| port.install_group(key).is_some()),
                    (2, Action::InstallIgtk(key)) if self.group.is_none() => {
                        self.group = Some(key.into());
                        true
                    }
                    _ => false,
                };
                let result = if installed {
                    Submission::Submitted
                } else {
                    Submission::Failed
                };
                self.state
                    .confirm(id, result, clock()?)
                    .map_err(|_| BootError::Sae)?;
                if !installed {
                    return Err(BootError::Sae);
                }
            }
        }
        if !self.state.ready() {
            return Err(BootError::Sae);
        }
        self.report.installed = true;
        Ok(())
    }

    fn completion(&mut self, slot: u8, status: u8) {
        if self.m4_slot == Some(slot) && status == 1 {
            self.report.acknowledged = true;
        }
    }

    fn check_data(&mut self, data: &[u8]) -> Option<crate::gen3::Vec<u8>> {
        if !self.state.ready() {
            return None;
        }
        let frame = self.port.as_mut()?.receive_session(data)?;
        if frame.get(12..14)? == [0x88, 0x8e] {
            return Some(frame);
        }
        self.report.data_frames = self.report.data_frames.saturating_add(1);
        self.report.lan_verified.and(Some(frame))
    }

    fn can_start_lan(&self) -> bool {
        self.report.installed
            && self.report.acknowledged
            && self.state.ready()
            && self.query.deadline().is_none()
            && self.report.lan_verified.is_none()
    }

    fn start_lan(
        &mut self,
        local: [u8; 6],
        waiter: &mut dyn ScanWait,
        send: impl FnOnce(&mut Port, &[u8]) -> Result<(), BootError>,
    ) -> Result<(), BootError> {
        if !self.can_start_lan() {
            return Err(BootError::Sae);
        }
        let mut random = Zeroizing::new([0; 32]);
        if !waiter.fill_sae_random(&mut random) {
            return Err(BootError::Sae);
        }
        let seed = u64::from_le_bytes(random[..8].try_into().unwrap());
        let first = waiter
            .begin_check(local, seed)
            .ok_or(BootError::ScanConfig)?;
        send(self.port.as_deref_mut().ok_or(BootError::Sae)?, &first)?;
        self.report.lan_verified = Some(false);
        Ok(())
    }

    fn receive_lan(
        &mut self,
        frame: crate::gen3::Vec<u8>,
        waiter: &mut dyn ScanWait,
        send: impl FnOnce(&mut Port, &[u8]) -> Result<(), BootError>,
    ) -> Result<(), BootError> {
        if self.report.lan_verified != Some(false) || !self.state.ready() {
            return Ok(());
        }
        if let Some(reply) = waiter.check_frame(frame) {
            send(self.port.as_deref_mut().ok_or(BootError::Sae)?, &reply)?;
        }
        self.report.lan_verified = Some(waiter.verified());
        Ok(())
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        let _ = self.state.cancel(self.id);
    }
}

enum Phase {
    Associating(Option<Box<Association>>),
    Associated(Keys),
}

impl Phase {
    fn disconnected(&mut self, data: &[u8], ap: &Candidate, local: [u8; 6]) -> bool {
        match self {
            Self::Associating(_) => peer_departure(data, ap, local).is_some(),
            Self::Associated(keys) => keys.disconnected(data, ap, local),
        }
    }

    fn finish(self) -> Result<Report, BootError> {
        match self {
            Self::Associating(_) => Err(BootError::Management {
                subtype: ASSOC,
                tx: 0xff,
                status: 0xffff,
            }),
            Self::Associated(keys) if keys.query.deadline().is_some() => Err(BootError::Sae),
            Self::Associated(mut keys) => Ok(core::mem::take(&mut keys.report)),
        }
    }
}

impl Management {
    fn submit_query(
        &mut self,
        nic: &Nic<'_>,
        ap: &Candidate,
        frame: &[u8; 44],
    ) -> Result<(), BootError> {
        let mut packet = [0; 32 + 44];
        packet[32..].copy_from_slice(frame);
        packet[54..56].copy_from_slice(&self.control.sequence());
        self.control
            .submit(nic, &mut packet, frame.len(), true, |_| {
                ap.rates.initial_rate()
            })
    }
}

fn submitted(first: u8, next: u8, slot: u8) -> bool {
    // Bootstrap never occupies the entire ring. The producer may start at
    // any firmware-supplied index, including the last slot.
    if first <= next {
        (first..next).contains(&slot)
    } else {
        slot >= first || slot < next
    }
}

impl Prepared {
    pub(super) async fn sae_associate(
        &mut self,
        nic: &Nic<'_>,
        cursor: &mut usize,
        request: &mut ScanRequest<'_>,
        ap: &mut Candidate,
        target: Target,
    ) -> Result<Report, BootError> {
        let Target {
            association,
            local,
            end,
        } = target;
        let tx = self.management.as_mut().ok_or(BootError::ScanConfig)?;
        let clock = |waiter: &dyn ScanWait| waiter.sae_now().ok_or(BootError::Sae);
        if clock(request.waiter.as_ref())? >= end {
            return Err(BootError::Sae);
        }
        let first_slot = tx.control.index();
        tx.send_association(nic, ap, local, request.ssid, association.station_ies())?;
        let mut phase = Phase::Associating(Some(Box::new(association)));
        let mut status = 0xff;
        for _ in 0..self.rings.receive.len() {
            let before = clock(request.waiter.as_ref())?;
            if before >= end {
                return phase.finish();
            }
            let mut deadline = end.min(before.saturating_add(Duration::from_millis(250)));
            if let Phase::Associated(keys) = &phase
                && let Some(due) = keys.query.deadline()
            {
                deadline = deadline.min(due);
            }
            if !core::future::poll_fn(|_| request.waiter.poll_sae_until(&request.irq, deadline))
                .await
            {
                return Err(BootError::Sae);
            }
            let cause = nic.read(INT)?;
            if cause & ERRORS != 0 {
                return Err(BootError::Fault {
                    command: 0x1c,
                    interrupt: cause,
                    index: *cursor,
                });
            }
            let head = self.rings.head();
            if head < *cursor || head > self.rings.receive.len() {
                return Err(BootError::Notification(head));
            }
            let tx = self.management.as_mut().ok_or(BootError::ScanConfig)?;
            while *cursor < head {
                let now = clock(request.waiter.as_ref())?;
                if now >= end {
                    return phase.finish();
                }
                let ms = now.as_millis() as u64;
                let index = *cursor;
                *cursor += 1;
                self.rings.packet(index, |group, cmd, seq, data| {
                    if group > 1 {
                        return None;
                    }
                    if cmd == 0x1c {
                        let reply = TxResponse::single(tx.control.id, seq, data)?;
                        if submitted(first_slot, tx.control.index(), reply.index) {
                            status = reply.status;
                            if let Phase::Associated(keys) = &mut phase {
                                keys.completion(reply.index, status);
                            }
                            if !matches!(status, 1 | 2) {
                                return Some(Err(BootError::Management {
                                    subtype: ASSOC,
                                    tx: status,
                                    status: 0xffff,
                                }));
                            }
                        }
                        return None;
                    }
                    if cmd != MPDU {
                        return None;
                    }
                    if phase.disconnected(data, ap, local) {
                        return Some(Err(BootError::Sae));
                    }
                    match &mut phase {
                        Phase::Associating(config) => {
                            let (code, aid) = response(data, ASSOC, ap, local)?;
                            if code != 0 {
                                return Some(Err(BootError::Management {
                                    subtype: ASSOC,
                                    tx: status,
                                    status: code,
                                }));
                            }
                            let keys =
                                Keys::start(*config.take()?, aid, request.waiter.as_mut(), ms);
                            Some(keys.map(|keys| phase = Phase::Associated(keys)))
                        }
                        Phase::Associated(keys) => {
                            if let Some(result) = keys.handle_query(now, data, ap, local, |frame| {
                                tx.submit_query(nic, ap, frame)
                            }) {
                                return Some(result);
                            }
                            let Some(key) = eapol_key(data, ap, local) else {
                                let frame = keys.check_data(data)?;
                                if frame.get(12..14)? != [0x88, 0x8e] {
                                    return Some(keys.receive_lan(
                                        frame,
                                        request.waiter.as_mut(),
                                        |port, reply| {
                                            tx.send_data(nic, reply, None, Some((port, ap)))
                                        },
                                    ));
                                }
                                return Some(keys.rekey(
                                    &frame,
                                    || {
                                        let time = clock(request.waiter.as_ref())?;
                                        (time < end)
                                            .then_some(time.as_millis() as u64)
                                            .ok_or(BootError::Sae)
                                    },
                                    |port, reply| tx.send_data(nic, reply, None, Some((port, ap))),
                                ));
                            };
                            Some(keys.advance(Some(key), ms, |pdu| {
                                tx.send_control(nic, 8, ap, local, pdu)
                            }))
                        }
                    }
                })?;
                if let Phase::Associated(keys) = &mut phase
                    && keys.report.m3_verified
                    && keys.state.pending().is_some()
                {
                    if !matches!(
                        request.mode,
                        crate::gen3::ScanMode::SaeKeys
                            | crate::gen3::ScanMode::SaeLan
                            | crate::gen3::ScanMode::SaeStation
                    ) {
                        return phase.finish();
                    }
                    keys.complete(
                        ap,
                        local,
                        || {
                            let time = clock(request.waiter.as_ref())?;
                            (time < end)
                                .then_some(time.as_millis() as u64)
                                .ok_or(BootError::Sae)
                        },
                        |pdu| {
                            let slot = tx.control.index();
                            tx.send_control(nic, 8, ap, local, pdu)?;
                            Ok(slot)
                        },
                    )?;
                }
            }
            let now = clock(request.waiter.as_ref())?;
            if now >= end {
                return phase.finish();
            }
            if let Phase::Associated(keys) = &mut phase {
                if let Some(frame) = keys.poll_query(now, request.waiter.as_mut(), ap, local)? {
                    tx.submit_query(nic, ap, &frame)?;
                }
                keys.advance(None, now.as_millis() as u64, |pdu| {
                    tx.send_control(nic, 8, ap, local, pdu)
                })?;
                if matches!(
                    request.mode,
                    crate::gen3::ScanMode::SaeLan | crate::gen3::ScanMode::SaeStation
                ) && keys.can_start_lan()
                {
                    // Activation consumes command replies. Drain the current RX
                    // batch before handing the shared cursor to the firmware.
                    self.start_data(nic, cursor, ap, keys.report.aid, request.mode)?;
                    if clock(request.waiter.as_ref())? >= end {
                        return phase.finish();
                    }
                    let tx = self.management.as_mut().ok_or(BootError::ScanConfig)?;
                    if request.mode.persistent() {
                        return tx.handoff(phase, request, ap, local, *cursor);
                    }
                    tx.control.begin_lan();
                    keys.start_lan(local, request.waiter.as_mut(), |port, frame| {
                        tx.send_data(nic, frame, None, Some((port, ap)))
                    })?;
                }
                if keys.report.lan_verified == Some(true) && keys.query.deadline().is_none() {
                    return phase.finish();
                }
            }
        }
        Err(BootError::Notification(*cursor))
    }
}

#[cfg(test)]
mod tests {
    use core::task::Poll;

    use wpa_core::{AuthFrameRx, Sae, SaeStatus};

    use super::*;
    use crate::gen3::{ScanInterrupt, Vec, alloc::vec};

    const AP: [u8; 6] = [6, 0xde, 0xca, 0xfb, 0xad, 2];
    const LOCAL: [u8; 6] = [2, 0xca, 0x11, 0xab, 0x1e, 1];

    fn vector(key: &str) -> Vec<u8> {
        let hex = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/sae-h2e.txt"
        ))
        .lines()
        .filter_map(|line| line.split_once(' '))
        .find(|(name, _)| *name == key)
        .unwrap()
        .1;
        (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
            .collect()
    }

    struct Inputs;

    impl ScanWait for Inputs {
        fn station_clock(&self) -> Option<fn() -> Duration> {
            Some(|| Duration::from_millis(16))
        }
        fn poll_wait(&mut self, _: &ScanInterrupt) -> Poll<bool> {
            unreachable!()
        }
        fn fill_sae_random(&mut self, out: &mut [u8; 32]) -> bool {
            out.copy_from_slice(&vector("snonce"));
            true
        }
    }

    fn from_ap(subtype: u8, body: &[u8]) -> Vec<u8> {
        let mut rx = vec![0; 64 + 24];
        rx[12] = 3;
        rx[42] = 11;
        rx[64] = subtype;
        rx[68..74].copy_from_slice(&LOCAL);
        rx[74..80].copy_from_slice(&AP);
        rx[80..86].copy_from_slice(&AP);
        if subtype == 8 {
            rx[65] = 2;
            rx.extend_from_slice(&[0xaa, 0xaa, 3, 0, 0, 0, 0x88, 0x8e]);
        }
        rx.extend_from_slice(body);
        let len = (rx.len() - 64) as u16;
        rx[..2].copy_from_slice(&len.to_le_bytes());
        rx
    }

    fn through_m3() -> (Phase, Candidate) {
        use super::super::super::{Mode, association_body};
        let ssid = vector("h2e_ssid");
        let mut draws = ["h2e_sta_rand", "h2e_sta_mask"].into_iter();
        let mut sae = Sae::new(
            LOCAL,
            AP,
            &ssid,
            &vector("h2e_password"),
            &vector("h2e_ie"),
            Some(&[244, 1, 32]),
            &mut |out: &mut [u8; 32]| {
                out.copy_from_slice(&vector(draws.next().unwrap()));
                Ok(())
            },
        )
        .unwrap();
        let _commit = sae.initiate_sae();
        let _confirm = sae.handle_frame(
            AP,
            AuthFrameRx {
                seq: 1,
                status_code: 126,
                body: &vector("h2e_ap_commit"),
            },
        );
        let accepted = sae.handle_frame(
            AP,
            AuthFrameRx {
                seq: 2,
                status_code: 0,
                body: &vector("h2e_ap_confirm"),
            },
        );
        assert_eq!(accepted.status, SaeStatus::Accepted);
        let config = sae.take_association().unwrap();
        let mut body = [0; 128];
        let len =
            association_body(&mut body, 11, Mode::Legacy, &ssid, config.station_ies()).unwrap();
        assert_eq!(&body[6..6 + ssid.len()], ssid);
        assert!(body[..len].ends_with(&vector("h2e_station")));

        let mut beacon = vec![0; 36];
        beacon[10..16].copy_from_slice(&AP);
        beacon[16..22].copy_from_slice(&AP);
        beacon[32] = 100;
        beacon[34] = 0x11;
        beacon.extend_from_slice(&[0, ssid.len() as u8]);
        beacon.extend_from_slice(&ssid);
        beacon.extend_from_slice(&vector("h2e_ie"));
        beacon.extend_from_slice(&[244, 1, 32]);
        let mut ap = Candidate::parse(&beacon, 0, &ssid, 11).unwrap();
        let mut reply = from_ap(0x10, &[0x11, 4, 0, 0, 7, 0xc0]);
        reply[86] = 1;
        assert!(response(&reply, ASSOC, &mut ap, LOCAL).is_none());
        reply[86] = 0;
        let (status, aid) = response(&reply, ASSOC, &mut ap, LOCAL).unwrap();
        assert_eq!((status, aid), (0, 7));
        let mut phase = Phase::Associated(Keys::start(config, aid, &mut Inputs, 10).unwrap());
        for subtype in [0xa0, 0xc0] {
            let mut leave = from_ap(subtype, &[3, 0]);
            assert!(phase.disconnected(&leave, &ap, LOCAL));
            leave[68..74].fill(0xff);
            assert!(!phase.disconnected(&leave, &ap, LOCAL));
        }
        let Phase::Associated(keys) = &mut phase else {
            unreachable!()
        };
        let m1 = from_ap(8, &vector("h2e_m1"));
        let key = eapol_key(&m1, &ap, LOCAL).unwrap();
        keys.advance(Some(key), 11, |pdu| {
            assert_eq!(pdu, vector("h2e_m2"));
            Ok(())
        })
        .unwrap();
        assert!(keys.report.m2_submitted);
        assert!(!keys.report.m3_verified);
        let m3 = from_ap(8, &vector("h2e_m3"));
        let key = eapol_key(&m3, &ap, LOCAL).unwrap();
        let mut damaged = key.to_vec();
        damaged[81] ^= 1;
        keys.advance(Some(&damaged), 12, |_| panic!("invalid M3 accepted"))
            .unwrap();
        assert!(!keys.report.m3_verified);
        keys.advance(Some(key), 13, |_| panic!("no M4 before PMF"))
            .unwrap();
        assert!(keys.report.m3_verified);
        assert!(!keys.state.ready());
        (phase, ap)
    }

    #[test]
    fn sae_association_and_m2_use_the_same_station_ies_and_stop_before_m4() {
        let (Phase::Associated(keys), _) = through_m3() else {
            unreachable!()
        };
        assert!(matches!(
            keys.state.pending(),
            Some((_, Action::Transmit(_)))
        ));
    }

    fn with_management_keys() -> (Phase, Candidate) {
        let (mut phase, ap) = through_m3();
        assert!(!phase.disconnected(&from_ap(0xc0, &[3, 0]), &ap, LOCAL));
        let Phase::Associated(keys) = &mut phase else {
            unreachable!()
        };
        keys.complete(
            &ap,
            LOCAL,
            || Ok(14),
            |pdu| {
                assert_eq!(pdu, vector("h2e_m4"));
                Ok(5)
            },
        )
        .unwrap();
        assert!(keys.report.installed);
        assert!(keys.state.ready());
        assert!(!phase.disconnected(&from_ap(0xc0, &[3, 0]), &ap, LOCAL));
        (phase, ap)
    }

    #[test]
    fn failed_m4_submission_never_installs_keys() {
        let (Phase::Associated(mut keys), ap) = through_m3() else {
            unreachable!()
        };
        let result = keys.complete(&ap, LOCAL, || Ok(14), |_| Err(BootError::ScanConfig));
        assert!(matches!(result, Err(BootError::ScanConfig)));
        assert!(!keys.state.ready() && !keys.report.installed);
        assert!(keys.port.is_none() && keys.pairwise.is_none() && keys.group.is_none());
    }

    #[test]
    fn sae_keys_check_m4_slot_and_apply_group_rsc_before_receiving_data() {
        assert!(submitted(126, 1, 0));
        assert!(submitted(126, 1, 127));
        assert!(!submitted(126, 1, 1));
        assert!(!submitted(126, 1, 125));
        let (Phase::Associated(mut keys), _) = with_management_keys() else {
            unreachable!()
        };
        keys.completion(4, 1);
        keys.completion(5, 2);
        assert!(!keys.report.acknowledged);
        keys.completion(5, 1);
        assert!(keys.report.acknowledged);

        // Independent AESCCM test vectors with SNAP and an ARP EtherType.
        let data = |pn: u32, group: bool, ciphertext: [u8; 17]| {
            let [a, b, c, d] = pn.to_le_bytes();
            let mut body = vec![a, b, 0, if group { 0x60 } else { 0x20 }, c, d, 0, 0];
            body.extend_from_slice(&ciphertext);
            let mut rx = from_ap(0x08, &[]);
            rx.truncate(88);
            rx[0] = 24 + body.len() as u8;
            rx[65] = 0x42;
            if group {
                rx[68..74].fill(0xff);
            }
            rx.extend_from_slice(&body);
            rx
        };
        let unicast = data(
            1,
            false,
            [
                81, 216, 10, 254, 113, 244, 233, 54, 18, 44, 235, 99, 244, 21, 191, 147, 39,
            ],
        );
        let stale = data(
            0x123456,
            true,
            [
                60, 219, 238, 145, 31, 38, 252, 164, 95, 73, 27, 11, 29, 22, 167, 32, 244,
            ],
        );
        let fresh = data(
            0x123457,
            true,
            [
                60, 253, 234, 102, 189, 221, 64, 29, 184, 57, 49, 171, 32, 195, 190, 236, 234,
            ],
        );
        assert!(keys.check_data(&stale).is_none());
        assert_eq!(keys.report.data_frames, 0);
        for frame in [&unicast, &unicast, &fresh, &fresh] {
            assert!(keys.check_data(frame).is_none());
        }
        assert_eq!(keys.report.data_frames, 2);
    }

    fn protected_rx(name: &str) -> Vec<u8> {
        let mpdu = vector(name);
        let mut rx = vec![0; 64];
        rx[..2].copy_from_slice(&(mpdu.len() as u16).to_le_bytes());
        rx[12] = 3;
        rx[42] = 11;
        rx.extend_from_slice(&mpdu);
        rx
    }

    #[test]
    fn handoff_requires_m4_ack_and_keeps_the_authenticated_replay_window() {
        let (phase, mut ap) = with_management_keys();
        ap.dtim = Some((0, 1));
        assert!(live::Live::new(phase, &mut Inputs, &ap, LOCAL, 9).is_err());
        let (Phase::Associated(mut keys), _) = with_management_keys() else {
            unreachable!()
        };
        keys.completion(5, 1);
        let first = protected_rx("rx_gtk1");
        keys.check_data(&first);
        assert_eq!(keys.report.data_frames, 1);
        let key = keys.pairwise.as_mut().unwrap();
        key.query_frame(AP, LOCAL, false, [1, 2]).unwrap();
        // Independent AES-CCM vector for reason 8 with management PN 2.
        let leave = key.leave(AP, LOCAL).unwrap();
        assert_eq!(&leave[24..32], &[2, 0, 0, 32, 0, 0, 0, 0]);
        assert_eq!(&leave[32..], &[4, 66, 207, 48, 9, 51, 205, 9, 84, 207]);
        let mut live =
            live::Live::new(Phase::Associated(keys), &mut Inputs, &ap, LOCAL, 9).unwrap();
        assert_eq!(live.cursor, 9);
        assert!(!live.can_send(1 << 7, 7));
        assert!(!live.reclaim(7));
        assert!(live.can_send(0, 7));
        let port = live.port().unwrap();
        assert!(port.receive_session(&first).is_none());
        assert!(port.receive_session(&protected_rx("rx_gtk2")).is_some());
    }

    #[test]
    fn lan_check_waits_for_m4_and_uses_the_authenticated_port_in_both_directions() {
        use super::super::super::Tid;

        #[derive(Default, Clone, Copy)]
        struct Check {
            started: bool,
            received: usize,
        }
        impl ScanWait for Check {
            fn poll_wait(&mut self, _: &ScanInterrupt) -> Poll<bool> {
                unreachable!()
            }
            fn fill_sae_random(&mut self, out: &mut [u8; 32]) -> bool {
                out.fill(0x23);
                true
            }
            fn begin_check(&mut self, local: [u8; 6], seed: u64) -> Option<Vec<u8>> {
                assert!(!self.started);
                assert_eq!(local, LOCAL);
                assert_eq!(seed, u64::from_le_bytes([0x23; 8]));
                self.started = true;
                Some([&[0xff; 6][..], &local, &[8, 0, 1]].concat())
            }
            fn check_frame(&mut self, frame: Vec<u8>) -> Option<Vec<u8>> {
                assert!(self.started);
                assert_eq!(frame[12..], [8, 6, 1]);
                self.received += 1;
                (self.received == 1).then(|| [&AP[..], &LOCAL, &[8, 6, 1]].concat())
            }
            fn verified(&self) -> bool {
                self.received == 2
            }
        }

        let (Phase::Associated(mut keys), _) = with_management_keys() else {
            unreachable!()
        };
        let mut check = Check::default();
        let mut sent = 0;
        let mut transmit = |port: &mut Port, frame: &[u8]| {
            let mut packet = [0; 128];
            port.protect(frame, None, &mut packet, Tid::Management)
                .unwrap();
            sent += 1;
            assert_eq!(packet[24], sent);
            assert_eq!(packet[..2], [8, 0x41]);
            Ok(())
        };
        keys.completion(4, 1);
        assert!(keys.start_lan(LOCAL, &mut check, &mut transmit).is_err());
        assert!(!check.started);
        keys.completion(5, 1);
        keys.start_lan(LOCAL, &mut check, &mut transmit).unwrap();
        assert!(!keys.can_start_lan());
        assert_eq!(keys.report.lan_verified, Some(false));
        for name in ["rx_gtk1", "rx_gtk2"] {
            let rx = protected_rx(name);
            let frame = keys.check_data(&rx).unwrap();
            assert!(keys.check_data(&rx).is_none());
            keys.receive_lan(frame, &mut check, &mut transmit).unwrap();
        }
        assert_eq!(sent, 2);
        assert_eq!(keys.report.lan_verified, Some(true));
    }

    #[test]
    fn protected_rekey_changes_only_requested_keys_and_seals_the_reply() {
        use super::super::super::Tid;
        for (name, gtk, igtk) in [
            ("rx_rekey", true, true),
            ("rx_only_gtk", true, false),
            ("rx_only_igtk", false, true),
        ] {
            let (mut phase, ap) = with_management_keys();
            let old = protected_rx("rx_igtk");
            assert!(phase.disconnected(&old, &ap, LOCAL));
            let Phase::Associated(keys) = &mut phase else {
                unreachable!()
            };
            assert!(keys.check_data(&protected_rx("rx_gtk1")).is_none());
            assert_eq!(keys.report.data_frames, 1);
            let input = protected_rx(name);
            let mut damaged = input.clone();
            *damaged.last_mut().unwrap() ^= 1;
            assert!(keys.check_data(&damaged).is_none());
            let frame = keys.check_data(&input).unwrap();
            assert_eq!(keys.report.data_frames, 1);
            keys.rekey(
                &frame,
                || Ok(15),
                |port, reply| {
                    let mut out = [0; 256];
                    let len = port
                        .protect(reply, None, &mut out, Tid::Management)
                        .unwrap();
                    assert_eq!(&out[..len], vector("tx_reply"), "{name}");
                    Ok(())
                },
            )
            .unwrap();
            assert!(keys.state.ready());
            assert_eq!(keys.report.rekeys, 1);
            assert!(keys.check_data(&input).is_none());
            keys.rekey(&frame, || Ok(16), |_, _| panic!("replayed EAPOL"))
                .unwrap();
            assert_eq!(keys.report.rekeys, 1);
            for id in ["rx_gtk1", "rx_newgtk0"] {
                assert!(keys.check_data(&protected_rx(id)).is_none());
                assert_eq!(keys.report.data_frames, 1);
            }
            assert!(keys.check_data(&protected_rx("rx_newgtk1")).is_none());
            assert_eq!(keys.report.data_frames, 1 + u32::from(gtk));
            assert!(keys.check_data(&protected_rx("rx_gtk2")).is_none());
            assert_eq!(keys.report.data_frames, 2);
            assert!(!phase.disconnected(&old, &ap, LOCAL));
            assert_eq!(
                phase.disconnected(&protected_rx("rx_igtk2"), &ap, LOCAL),
                !igtk
            );
            assert_eq!(
                phase.disconnected(&protected_rx("rx_newigtk"), &ap, LOCAL),
                igtk
            );
        }
    }

    #[test]
    fn failed_group_reply_closes_the_authenticated_port() {
        let (Phase::Associated(mut keys), _) = with_management_keys() else {
            unreachable!()
        };
        let frame = keys.check_data(&protected_rx("rx_rekey")).unwrap();
        assert!(matches!(
            keys.rekey(&frame, || Ok(15), |_, _| Err(BootError::ScanConfig)),
            Err(BootError::ScanConfig)
        ));
        assert!(!keys.state.ready());
        assert_eq!(keys.report.rekeys, 0);
        assert!(keys.check_data(&protected_rx("rx_newgtk1")).is_none());
        assert_eq!(keys.report.data_frames, 0);
    }

    // Synthetic H2E fixture, independent Python cryptography AESCCM output.
    fn action(pn: u8, encrypted: [u8; 12]) -> Vec<u8> {
        let mut body = vec![pn, 0, 0, 0x20, 0, 0, 0, 0];
        body.extend_from_slice(&encrypted);
        let mut rx = from_ap(0xd0, &body);
        rx[65] = 0x40;
        rx
    }

    #[test]
    fn sa_query_retries_match_earlier_ids_and_expire_without_extension() {
        let (Phase::Associated(mut keys), ap) = with_management_keys() else {
            unreachable!()
        };
        let tu = |n| Duration::from_micros(n * 1024u64);
        let receive = |keys: &mut Keys, now, data: &[u8]| {
            assert!(
                keys.handle_query(now, data, &ap, LOCAL, |_| panic!("not a request"))
                    .is_none()
            );
        };
        let leave = from_ap(0xc0, &[6, 0]);
        let mut broadcast = leave.clone();
        broadcast[68..74].fill(0xff);
        receive(&mut keys, tu(0), &broadcast);
        receive(&mut keys, tu(0), &from_ap(0xa0, &[3, 0]));
        assert_eq!(keys.query.deadline(), None);
        receive(&mut keys, tu(0), &leave);
        let first = keys
            .poll_query(tu(0), &mut Inputs, &ap, LOCAL)
            .unwrap()
            .unwrap();
        assert_eq!(
            first[32..],
            [
                0x3d, 0x66, 0x13, 0xad, 0xb1, 0x98, 0xea, 0x18, 0x91, 0xf2, 0x75, 0x03
            ]
        );
        receive(&mut keys, tu(100), &leave);
        let wrong = action(
            7,
            [
                0xd4, 0x6d, 0x55, 0xd1, 0x27, 0x44, 0x91, 0x31, 0x27, 0xe8, 0x7a, 0xab,
            ],
        );
        receive(&mut keys, tu(199), &wrong);
        assert_eq!(keys.query.deadline(), Some(tu(201)));
        assert!(
            keys.poll_query(tu(200), &mut Inputs, &ap, LOCAL)
                .unwrap()
                .is_none()
        );
        let retry = keys
            .poll_query(tu(201), &mut Inputs, &ap, LOCAL)
            .unwrap()
            .unwrap();
        assert_eq!(
            retry[32..],
            [
                0x04, 0x42, 0x27, 0x22, 0xd5, 0x3b, 0x98, 0xde, 0xfd, 0x44, 0xf0, 0x67
            ]
        );
        let reply = action(
            8,
            [
                0x47, 0x39, 0x05, 0xfa, 0x08, 0xb5, 0x54, 0x20, 0xd4, 0x0e, 0x8a, 0xc3,
            ],
        );
        receive(&mut keys, tu(202), &reply);
        assert_eq!(keys.query.deadline(), None);
        receive(&mut keys, Duration::from_secs(9), &leave);
        assert_eq!(keys.query.deadline(), None);
        let start = Duration::from_secs(10);
        receive(&mut keys, start, &from_ap(0xa0, &[7, 0]));
        for n in [0, 201, 402, 603, 804] {
            assert!(
                keys.poll_query(start + tu(n), &mut Inputs, &ap, LOCAL)
                    .unwrap()
                    .is_some()
            );
        }
        let end = start + tu(1000);
        assert_eq!(keys.query.deadline(), Some(end));
        keys.query.response(end, [0x06, 0xcf]);
        assert!(matches!(
            keys.poll_query(end, &mut Inputs, &ap, LOCAL),
            Err(BootError::Sae)
        ));
    }

    #[test]
    fn sa_query_replies_only_to_fresh_authenticated_requests() {
        let (Phase::Associated(mut keys), ap) = with_management_keys() else {
            unreachable!()
        };
        let first = action(
            7,
            [
                0xd4, 0x6c, 0x0f, 0x1e, 0xb8, 0xbc, 0x9d, 0x9d, 0x79, 0x66, 0xbe, 0xc1,
            ],
        );
        let ignore = |_: &[u8; 44]| panic!("unexpected response");
        for (offset, mask) in [(42, 1), (65, 0x40), (68, 2), (74, 2), (80, 2), (107, 1)] {
            let mut invalid = first.clone();
            invalid[offset] ^= mask;
            assert!(
                keys.handle_query(Duration::ZERO, &invalid, &ap, LOCAL, ignore)
                    .is_none()
            );
        }
        let result = keys.handle_query(Duration::ZERO, &first, &ap, LOCAL, |frame| {
            assert_eq!(frame[..2], [0xd0, 0x40]);
            assert_eq!(frame[4..10], AP);
            assert_eq!(frame[10..16], LOCAL);
            assert_eq!(frame[16..22], AP);
            assert_eq!(frame[24..32], [1, 0, 0, 0x20, 0, 0, 0, 0]);
            assert_eq!(
                frame[32..],
                [
                    0x3d, 0x67, 0xb0, 0x52, 0x4a, 0xe4, 0xf2, 0xdf, 0x98, 0xb4, 0x76, 0xf7
                ]
            );
            Err(BootError::ScanConfig)
        });
        assert!(matches!(result, Some(Err(BootError::ScanConfig))));
        assert!(
            keys.handle_query(Duration::ZERO, &first, &ap, LOCAL, ignore)
                .is_none()
        );
        let reply = action(
            8,
            [
                0x47, 0x39, 0xa6, 0x05, 0xad, 0x85, 0xf3, 0x88, 0xf7, 0xc7, 0x3c, 0x6a,
            ],
        );
        assert!(
            keys.handle_query(Duration::ZERO, &reply, &ap, LOCAL, ignore)
                .is_none()
        );
        let next = action(
            9,
            [
                0xd0, 0xc7, 0xc3, 0x12, 0xc2, 0x24, 0x03, 0x8a, 0x27, 0xae, 0x82, 0x24,
            ],
        );
        keys.handle_query(Duration::ZERO, &next, &ap, LOCAL, |frame| {
            assert_eq!(frame[24..32], [2, 0, 0, 0x20, 0, 0, 0, 0]);
            assert_eq!(
                frame[32..],
                [
                    0x04, 0x43, 0x84, 0xcd, 0x6c, 0xff, 0x49, 0xd8, 0x7b, 0xb8, 0x62, 0x19
                ]
            );
            Ok(())
        })
        .unwrap()
        .unwrap();
    }

    #[test]
    fn protected_unicast_departures_share_one_management_replay_counter() {
        let (mut phase, ap) = with_management_keys();
        // Independent AESCCM vectors from Python cryptography, using the
        // H2E fixture's temporal key and the management nonce prefix.
        let protected = |subtype, pn: u16, payload: &[u8]| {
            let [lo, hi] = pn.to_le_bytes();
            let mut rx = from_ap(subtype, &[lo, hi, 0, 0x20, 0, 0, 0, 0]);
            rx[65] = 0x78;
            rx[86] = 0xf0;
            rx.extend_from_slice(payload);
            rx[0] += payload.len() as u8;
            rx
        };
        let first = protected(
            0xc0,
            1,
            &[0xe1, 0x24, 0xb5, 0x2d, 0x22, 0x67, 0xcd, 0x28, 0x05, 0xcb],
        );
        let mut next = protected(
            0xa0,
            0x2000,
            &[0xe0, 0x83, 0x1e, 0xeb, 0x1b, 0x3c, 0x64, 0xb0, 0x63, 0x73],
        );
        next[0] += 2;
        next[3] = 0x20;
        next.splice(88..88, [1, 1]);
        for (at, mask) in [
            (64, 0x60),
            (65, 0x40),
            (68, 2),
            (86, 1),
            (93, 0x40),
            (98, 1),
            (107, 1),
        ] {
            let mut invalid = next.clone();
            invalid[at] ^= mask;
            assert!(!phase.disconnected(&invalid, &ap, LOCAL), "offset {at}");
        }
        assert!(phase.disconnected(&first, &ap, LOCAL));
        assert!(phase.disconnected(&next, &ap, LOCAL));
        assert!(!phase.disconnected(&next, &ap, LOCAL));
        assert!(!phase.disconnected(&first, &ap, LOCAL));
        let mut extended = protected(
            0xc0,
            0x2002,
            &[
                0xb0, 0x16, 0x8a, 0x94, 0xcd, 0xfc, 0x23, 0xd1, 0x98, 0x59, 0x36, 0xd8, 0x46, 0x40,
            ],
        );
        extended[0] += 2;
        extended[3] = 0x20;
        extended.splice(96..96, [0xff, 0xff]);
        assert!(phase.disconnected(&extended, &ap, LOCAL));
    }

    #[test]
    fn authenticated_broadcast_departure_advances_only_the_installed_ipn() {
        let (mut phase, ap) = with_management_keys();

        // OpenSSL AES-128-CMAC over masked FC, three addresses, reason,
        // MMIE and a zero MIC, using the H2E fixture's synthetic IGTK.
        let broadcast = |ipn: [u8; 3], tag: [u8; 8]| {
            let mut body = vec![3, 0, 76, 16, 4, 0];
            body.extend_from_slice(&ipn);
            body.extend_from_slice(&[0; 3]);
            body.extend_from_slice(&tag);
            let mut rx = from_ap(0xc0, &body);
            rx[68..74].fill(0xff);
            rx
        };
        let initial = broadcast([0x56, 0x34, 0x12], 0xa85afab66da3dd28u64.to_be_bytes());
        assert!(!phase.disconnected(&initial, &ap, LOCAL));
        let mut fresh = broadcast([0, 0x35, 0x12], 0x6acea7269140f730u64.to_be_bytes());
        fresh[65] = 0x38;
        fresh[67] = 1; // Duration is outside the authenticated header.
        fresh[0] += 2;
        fresh[3] = 0x20;
        fresh.splice(88..88, [0xaa, 0xbb]);
        for offset in [64, 68, 90, 92, 93, 94, 96, 109] {
            let mut invalid = fresh.clone();
            invalid[offset] ^= 1;
            assert!(!phase.disconnected(&invalid, &ap, LOCAL), "offset {offset}");
        }
        assert!(phase.disconnected(&fresh, &ap, LOCAL));
        assert!(!phase.disconnected(&fresh, &ap, LOCAL));
    }
}
