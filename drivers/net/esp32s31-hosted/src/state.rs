//! ESP-Hosted Wi-Fi control and data state.

use alloc::{
    boxed::Box,
    collections::VecDeque,
    string::{String, ToString},
    vec::Vec,
};

use wifi_wpa2::{HandshakeAction, HandshakeKeys, Wpa2Handshake, WpaError};

use crate::{
    protocol::{
        ApInfo, AssocEvent, AuthEvent, BootError, BootInfo, CAPABILITY_CHECKSUM_ENABLED,
        CMD_ADD_KEY, CMD_AP_CONFIG, CMD_DEINIT_INTERFACE, CMD_DISCONNECT, CMD_INIT_INTERFACE,
        CMD_RESPONSE_BUSY, CMD_RESPONSE_SUCCESS, CMD_SCAN_REQUEST, CMD_SET_DEFAULT_KEY,
        CMD_STA_ASSOC, CMD_STA_AUTH, CMD_STA_SET_AUTHORIZED, CommandResponse, DEFAULT_RX_BUF_SIZE,
        DISCONNECT_TYPE_DEAUTH, DisconnectEvent, ETH_HEADER_LEN, EVENT_ASSOC_RX, EVENT_AUTH_RX,
        EVENT_SCAN_RESULT, EVENT_STA_DISCONNECT, IF_AP, IF_INTERNAL, IF_STA, PKT_CMD_RESPONSE,
        PKT_DATA, PKT_EAPOL, PKT_EVENT, ParseError, PayloadHeader, RSN_IE_CCMP_PSK, ScanResult,
        WIFI_WPA_ALG_CCMP, build_command_frame_with_reserved, build_frame, cmd_add_key_data,
        cmd_ap_config_data, cmd_disconnect_data, cmd_init_interface_data, cmd_scan_data,
        cmd_set_default_key_data, cmd_sta_assoc_data, cmd_sta_auth_data,
        cmd_sta_set_authorized_data, extract_eapol_ethernet, frame_checksum, parse_assoc_event,
        parse_auth_event, parse_boot_event, parse_command_response, parse_disconnect_event,
        parse_event_header, parse_scan_event, wrap_eapol_ethernet,
    },
    shm::{PushResult, ShmError, ShmTransport},
};

pub const RX_DATA_QUEUE_LIMIT: usize = 64;
pub const CONTROL_TX_LIMIT: usize = 8;
pub const RETRY_DELAY_NANOS: u64 = 20_000_000;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EspError {
    #[error("invalid Wi-Fi configuration: {0}")]
    InvalidConfig(&'static str),
    #[error("shared-memory transport error: {0:?}")]
    Shm(ShmError),
    #[error("firmware boot event rejected: {0}")]
    Boot(BootError),
    #[error("protocol parse error: {0}")]
    Parse(ParseError),
    #[error("WPA2 handshake failed: {0}")]
    Wpa(WpaError),
    #[error("firmware command {cmd} failed with status {status}")]
    Command { cmd: u8, status: u8 },
    #[error("access point not found for requested SSID")]
    AccessPointNotFound,
    #[error("requested security does not match the scanned access point")]
    SecurityMismatch,
    #[error("access point requires a WPA2-PSK passphrase")]
    PassphraseRequired,
    #[error("authentication rejected with status {0}")]
    AuthRejected(u16),
    #[error("association rejected with status {0}")]
    AssocRejected(u16),
    #[error("station disconnected (reason {0})")]
    Disconnected(u8),
    #[error("operation timed out")]
    Timeout,
    #[error("requested operation is not valid in the current state")]
    InvalidState,
    #[error("frame exceeds the shared-memory ring limit")]
    FrameTooLarge,
    #[error("missing connection entropy for WPA2")]
    MissingEntropy,
}

impl From<ParseError> for EspError {
    fn from(value: ParseError) -> Self {
        Self::Parse(value)
    }
}

impl From<ShmError> for EspError {
    fn from(value: ShmError) -> Self {
        Self::Shm(value)
    }
}

impl From<WpaError> for EspError {
    fn from(value: WpaError) -> Self {
        Self::Wpa(value)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Unknown,
    Station,
    AccessPoint,
}

enum Op {
    Connect(Box<ConnectOp>),
    AccessPoint(Box<AccessPointOp>),
    Disconnect(DisconnectOp),
}

struct ConnectOp {
    ssid: Vec<u8>,
    secured: bool,
    pmk: Option<[u8; 32]>,
    entropy: Option<[u8; 32]>,
    stage: ConnectStage,
    expected_seq: u16,
    scan_best: Option<ApInfo>,
    scan_done: bool,
    scan_collecting: bool,
    ap: Option<ApInfo>,
    auth_event: Option<AuthEvent>,
    assoc_event: Option<AssocEvent>,
    handshake: Option<Wpa2Handshake>,
    keys: Option<HandshakeKeys>,
    assoc_ok: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectStage {
    SendInit,
    WaitInitResp,
    SendScan,
    WaitScanResp,
    WaitScanDone,
    SendAuth,
    WaitAuthResp,
    WaitAuthEvent,
    SendAssoc,
    WaitAssocResp,
    WaitAssocEvent,
    WaitHandshake,
    SendM4,
    AddPairwiseKey,
    WaitPairwiseKeyResp,
    AddGroupKey,
    WaitGroupKeyResp,
    SendDefaultKey,
    WaitDefaultKeyResp,
    SendAuthorize,
    WaitAuthorizeResp,
}

#[derive(Debug)]
struct AccessPointOp {
    ssid: Vec<u8>,
    channel: u8,
    stage: AccessPointStage,
    expected_seq: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AccessPointStage {
    SendInit,
    WaitInitResp,
    SendConfig,
    WaitConfigResp,
    WaitReady,
}

#[derive(Debug)]
struct DisconnectOp {
    if_type: u8,
    command: u8,
    data: Vec<u8>,
    reserved: u8,
    stage: DisconnectStage,
    expected_seq: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DisconnectStage {
    Send,
    WaitResp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepAction {
    Complete,
    Wait { retry_at: Option<u64> },
}

enum StageFlow {
    Continue,
    Wait(Option<u64>),
    Complete,
}

enum CommandOutcome {
    Pending,
    Busy(u64),
    Response(u8),
}

pub struct CoreState {
    transport: ShmTransport,
    boot: Option<BootInfo>,
    boot_error: Option<BootError>,
    started: bool,
    mode: Mode,
    connected: bool,
    current_ssid: Option<Vec<u8>>,
    current_bssid: Option<[u8; 6]>,
    last_error: Option<String>,
    rx_data: VecDeque<Vec<u8>>,
    control_tx: VecDeque<Vec<u8>>,
    op: Option<Op>,
    deadline_nanos: u64,
    retry_at: Option<u64>,
    op_error: Option<EspError>,
    response: Option<CommandResponse>,
    next_seq: u16,
    control_timeout_nanos: u64,
    ap_ready_delay_nanos: u64,
    frame_size: usize,
}

impl CoreState {
    pub fn new(
        transport: ShmTransport,
        control_timeout_nanos: u64,
        ap_ready_delay_nanos: u64,
        frame_size: usize,
    ) -> Self {
        Self {
            transport,
            boot: None,
            boot_error: None,
            started: false,
            mode: Mode::Unknown,
            connected: false,
            current_ssid: None,
            current_bssid: None,
            last_error: None,
            rx_data: VecDeque::new(),
            control_tx: VecDeque::new(),
            op: None,
            deadline_nanos: 0,
            retry_at: None,
            op_error: None,
            response: None,
            next_seq: 1,
            control_timeout_nanos,
            ap_ready_delay_nanos,
            frame_size,
        }
    }

    pub fn active_deadline_nanos(&self) -> u64 {
        self.deadline_nanos
    }

    pub fn mac_address(&self) -> [u8; 6] {
        self.boot
            .as_ref()
            .map(|boot| boot.base_mac)
            .unwrap_or([0x02, 0, 0, 0, 0, 1])
    }

    pub fn max_frame_len(&self) -> usize {
        self.transport.max_frame_len()
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    pub fn link_mode(&self) -> Mode {
        self.mode
    }

    pub fn has_pending_work(&self) -> bool {
        self.transport.has_incoming() || !self.control_tx.is_empty()
    }

    pub fn take_rx_frame(&mut self) -> Option<Vec<u8>> {
        self.rx_data.pop_front()
    }

    pub fn push_tx_frame(&mut self, if_type: u8, payload: &[u8]) -> PushResult {
        let frame = build_frame(if_type, 0, PKT_DATA, payload);
        self.transport.push_frame(&frame)
    }

    /// Reads frames already queued in the host ring and parses the boot event.
    pub fn poll_boot_once(&mut self, monotonic_nanos: fn() -> u64) {
        self.pump(64);
        if self.boot.is_some() || self.boot_error.is_some() {
            return;
        }
        self.transport.request_ready_replay();
        let deadline = monotonic_nanos().saturating_add(self.control_timeout_nanos);
        loop {
            self.pump(64);
            if self.boot.is_some() || self.boot_error.is_some() {
                return;
            }
            if monotonic_nanos() >= deadline {
                return;
            }
            core::hint::spin_loop();
        }
    }

    pub fn boot_result(&mut self) -> Result<(), EspError> {
        if let Some(error) = self.boot_error {
            return Err(EspError::Boot(error));
        }
        if self.boot.is_none() {
            return Err(EspError::Boot(BootError::Malformed(
                "boot event was not received",
            )));
        }
        Ok(())
    }

    /// Consumes up to `max_frames` frames from the host ring.
    pub fn pump(&mut self, max_frames: usize) {
        for _ in 0..max_frames {
            match self.transport.pop_frame() {
                Ok(Some(frame)) => self.dispatch_frame(frame),
                Ok(None) => break,
                Err(error) => {
                    log::warn!("[wifi] shared-memory ring corruption: {error:?}");
                    break;
                }
            }
        }
        self.flush_control_tx();
    }

    fn flush_control_tx(&mut self) {
        while let Some(frame) = self.control_tx.front() {
            match self.transport.push_frame(frame) {
                PushResult::Pushed { .. } => {
                    self.control_tx.pop_front();
                }
                PushResult::Full => break,
                PushResult::TooLarge => {
                    self.control_tx.pop_front();
                }
            }
        }
    }

    fn dispatch_frame(&mut self, frame: Vec<u8>) {
        let (header, payload) = match PayloadHeader::parse(&frame) {
            Ok(parts) => parts,
            Err(error) => {
                log::warn!("[wifi] dropping malformed payload header: {error:?}");
                return;
            }
        };
        let checksum_valid = frame_checksum(&frame) == header.checksum;
        if self.transport.checksum_enabled() && !checksum_valid {
            log::warn!("[wifi] dropping frame with invalid checksum");
            return;
        }
        match header.packet_type {
            PKT_EVENT => self.handle_event(header, payload, checksum_valid),
            PKT_CMD_RESPONSE => match parse_command_response(payload) {
                Ok(response) => {
                    if let Some(previous) = self.response.replace(response) {
                        log::warn!(
                            "[wifi] replacing unread command response {} seq {} with {} seq {}",
                            previous.cmd_code,
                            previous.seq,
                            self.response.as_ref().map_or(0, |r| r.cmd_code),
                            self.response.as_ref().map_or(0, |r| r.seq)
                        );
                    }
                }
                Err(error) => {
                    log::warn!("[wifi] invalid command response: {error:?}");
                }
            },
            PKT_DATA => self.handle_data(header, payload),
            PKT_EAPOL if header.if_type == IF_STA => {
                if let Some(eapol) = extract_eapol_ethernet(payload) {
                    self.handle_eapol(eapol);
                }
            }
            _ => {}
        }
    }

    fn handle_event(&mut self, header: PayloadHeader, payload: &[u8], checksum_valid: bool) {
        let event = match parse_event_header(payload) {
            Ok(event) => event,
            Err(_) => return,
        };
        if header.if_type == IF_INTERNAL {
            if event.event_code == crate::protocol::ESP_INTERNAL_BOOTUP_EVENT {
                match parse_boot_event(payload) {
                    Ok(boot) => {
                        let checksum_enabled = boot.capabilities & CAPABILITY_CHECKSUM_ENABLED != 0;
                        if (checksum_enabled || header.checksum != 0) && !checksum_valid {
                            let error = BootError::Malformed("checksum mismatch");
                            log::error!("[wifi] rejected firmware boot event: {error}");
                            self.boot = None;
                            self.boot_error = Some(error);
                            return;
                        }
                        self.transport.set_checksum_enabled(checksum_enabled);
                        self.transport
                            .set_rx_buf_size(boot.rx_buf_size.unwrap_or(DEFAULT_RX_BUF_SIZE));
                        log::info!(
                            "[wifi] ESP-Hosted firmware {} caps={:#x} ext={:#x} mac={:02x?} \
                             checksum={}",
                            boot.firmware.display(),
                            boot.capabilities,
                            boot.ext_capabilities.unwrap_or(0),
                            boot.base_mac,
                            checksum_enabled
                        );
                        self.boot_error = None;
                        self.boot = Some(boot);
                    }
                    Err(error) => {
                        log::error!("[wifi] rejected firmware boot event: {error}");
                        self.boot = None;
                        self.boot_error = Some(error);
                    }
                }
            }
            return;
        }
        match event.event_code {
            EVENT_SCAN_RESULT => self.handle_scan_event(payload),
            EVENT_AUTH_RX => match parse_auth_event(payload) {
                Ok(auth) => {
                    if let Some(Op::Connect(connect)) = self.op.as_mut()
                        && connect.ap.as_ref().is_some_and(|ap| ap.bssid == auth.bssid)
                    {
                        connect.auth_event = Some(auth);
                    }
                }
                Err(error) => {
                    log::warn!("[wifi] invalid auth event: {error:?}");
                }
            },
            EVENT_ASSOC_RX => match parse_assoc_event(payload) {
                Ok(assoc) => {
                    if let Some(Op::Connect(connect)) = self.op.as_mut()
                        && connect
                            .ap
                            .as_ref()
                            .is_some_and(|ap| ap.bssid == assoc.bssid)
                    {
                        connect.assoc_event = Some(assoc);
                    }
                }
                Err(error) => {
                    log::warn!("[wifi] invalid association event: {error:?}");
                }
            },
            EVENT_STA_DISCONNECT => match parse_disconnect_event(payload) {
                Ok(disconnect) => self.handle_disconnect_event(disconnect),
                Err(error) => {
                    log::warn!("[wifi] invalid disconnect event: {error:?}");
                }
            },
            _ => {}
        }
    }

    fn handle_scan_event(&mut self, payload: &[u8]) {
        let result = match parse_scan_event(payload) {
            Ok(result) => result,
            Err(error) => {
                log::warn!("[wifi] invalid scan event: {error:?}");
                return;
            }
        };
        let Some(Op::Connect(connect)) = self.op.as_mut() else {
            return;
        };
        if !connect.scan_collecting {
            return;
        }
        match result {
            ScanResult::Done => connect.scan_done = true,
            ScanResult::Ap(ap) => {
                if !ap.ssid.is_empty()
                    && ap.ssid == connect.ssid
                    && (1..=14).contains(&ap.channel)
                    && connect
                        .scan_best
                        .as_ref()
                        .is_none_or(|best| ap.rssi > best.rssi)
                {
                    log::info!(
                        "[wifi] scan: ssid={:?} bssid={:02x?} channel={} rssi={} privacy={} rsn={}",
                        String::from_utf8_lossy(&ap.ssid),
                        ap.bssid,
                        ap.channel,
                        ap.rssi,
                        ap.privacy,
                        ap.wpa2_psk_ccmp
                    );
                    connect.scan_best = Some(ap);
                }
            }
        }
    }

    fn handle_disconnect_event(&mut self, event: DisconnectEvent) {
        self.connected = false;
        self.current_bssid = None;
        log::warn!(
            "[wifi] station disconnected: reason={} subtype={} seq={}",
            event.reason,
            event.subtype,
            event.disconnect_seq
        );
        if matches!(self.op, Some(Op::Connect(_))) {
            self.op_error = Some(EspError::Disconnected(event.reason));
        }
    }

    fn handle_data(&mut self, header: PayloadHeader, payload: &[u8]) {
        if header.if_type != IF_STA && header.if_type != IF_AP {
            return;
        }
        if payload.len() < ETH_HEADER_LEN || payload.len() > self.frame_size {
            return;
        }
        if self.rx_data.len() >= RX_DATA_QUEUE_LIMIT {
            return;
        }
        self.rx_data.push_back(payload.to_vec());
    }

    fn handle_eapol(&mut self, eapol: &[u8]) {
        let local_mac = self.mac_address();
        let Some(Op::Connect(connect)) = self.op.as_mut() else {
            return;
        };
        let Some(handshake) = connect.handshake.as_mut() else {
            return;
        };
        let action = handshake.process(eapol);
        if let Err(error) = &action {
            log::error!("[wifi] WPA2 handshake failed: {error}");
        }
        self.apply_eapol_action(local_mac, action);
    }

    fn apply_eapol_action(
        &mut self,
        local_mac: [u8; 6],
        action: Result<HandshakeAction, WpaError>,
    ) {
        match action {
            Ok(HandshakeAction::SendM2(frame) | HandshakeAction::RetransmitM4(frame)) => {
                self.queue_eapol_reply(local_mac, &frame);
            }
            Ok(HandshakeAction::InstallKeys(keys)) => {
                if let Some(Op::Connect(connect)) = self.op.as_mut() {
                    log::info!("[wifi] WPA2 M3 verified; installing PTK and GTK");
                    connect.keys = Some(keys);
                }
            }
            Err(error) => self.op_error = Some(EspError::Wpa(error)),
        }
    }

    fn queue_eapol_reply(&mut self, local_mac: [u8; 6], eapol: &[u8]) {
        let Some(Op::Connect(connect)) = self.op.as_mut() else {
            return;
        };
        let Some(ap) = connect.ap.as_ref() else {
            self.op_error = Some(EspError::InvalidState);
            return;
        };
        let ethernet = wrap_eapol_ethernet(ap.bssid, local_mac, eapol);
        let outer = build_frame(IF_STA, 0, PKT_EAPOL, &ethernet);
        if self.control_tx.len() < CONTROL_TX_LIMIT {
            self.control_tx.push_back(outer);
        } else {
            self.op_error = Some(EspError::InvalidState);
        }
    }

    fn take_response(&mut self, code: u8, seq: u16) -> Option<CommandResponse> {
        let response = self.response.take()?;
        if response.cmd_code == code && response.seq == seq {
            Some(response)
        } else {
            log::warn!(
                "[wifi] ignoring stale command response code={} seq={} while waiting for code={} \
                 seq={}",
                response.cmd_code,
                response.seq,
                code,
                seq
            );
            None
        }
    }

    fn try_send_command(
        &mut self,
        if_type: u8,
        cmd: u8,
        reserved: u8,
        data: &[u8],
    ) -> Result<Option<u16>, EspError> {
        let seq = self.next_seq;
        let frame = build_command_frame_with_reserved(if_type, cmd, seq, reserved, data);
        match self.transport.push_frame(&frame) {
            PushResult::Pushed { .. } => {
                let next = seq.wrapping_add(1);
                self.next_seq = if next == 0 { 1 } else { next };
                Ok(Some(seq))
            }
            PushResult::Full => Ok(None),
            PushResult::TooLarge => Err(EspError::FrameTooLarge),
        }
    }

    fn try_send_eapol(&mut self, if_type: u8, frame: &[u8]) -> Result<bool, EspError> {
        let outer = build_frame(if_type, 0, PKT_EAPOL, frame);
        match self.transport.push_frame(&outer) {
            PushResult::Pushed { .. } => Ok(true),
            PushResult::Full => Ok(false),
            PushResult::TooLarge => Err(EspError::FrameTooLarge),
        }
    }

    /// Starts one control transaction and performs its first step.
    pub fn start_operation(
        &mut self,
        op_input: OpInput,
        now_nanos: u64,
    ) -> Result<StepAction, EspError> {
        let timeout = self.control_timeout_nanos;
        self.deadline_nanos = now_nanos.saturating_add(timeout);
        self.retry_at = None;
        self.op_error = None;
        let op = match op_input {
            OpInput::Connect { ssid, pmk, entropy } => {
                let secured = pmk.is_some();
                Op::Connect(Box::new(ConnectOp {
                    ssid,
                    secured,
                    pmk,
                    entropy,
                    stage: ConnectStage::SendInit,
                    expected_seq: 0,
                    scan_best: None,
                    scan_done: false,
                    scan_collecting: false,
                    ap: None,
                    auth_event: None,
                    assoc_event: None,
                    handshake: None,
                    keys: None,
                    assoc_ok: false,
                }))
            }
            OpInput::AccessPoint { ssid, channel } => Op::AccessPoint(Box::new(AccessPointOp {
                ssid,
                channel,
                stage: AccessPointStage::SendInit,
                expected_seq: 0,
            })),
            OpInput::Disconnect => {
                if !self.started {
                    return Ok(StepAction::Complete);
                }
                let (if_type, command, reserved, data) = if self.mode == Mode::AccessPoint {
                    (IF_AP, CMD_DEINIT_INTERFACE, 0, Vec::new())
                } else {
                    let mac = self.current_bssid.unwrap_or([0; 6]);
                    (
                        IF_STA,
                        CMD_DISCONNECT,
                        DISCONNECT_TYPE_DEAUTH,
                        cmd_disconnect_data(3, mac),
                    )
                };
                Op::Disconnect(DisconnectOp {
                    if_type,
                    command,
                    data,
                    reserved,
                    stage: DisconnectStage::Send,
                    expected_seq: 0,
                })
            }
        };
        self.op = Some(op);
        match self.step(now_nanos) {
            Step::Complete => Ok(StepAction::Complete),
            Step::Wait { retry_at } => Ok(StepAction::Wait { retry_at }),
            Step::Failed(error) => Err(error),
        }
    }

    pub fn step(&mut self, now_nanos: u64) -> Step {
        if self.op.is_some() && now_nanos >= self.deadline_nanos {
            self.op = None;
            self.retry_at = None;
            let error = EspError::Timeout;
            self.last_error = Some(error.to_string());
            return Step::Failed(error);
        }
        if let Some(error) = self.op_error.take() {
            self.op = None;
            self.retry_at = None;
            self.last_error = Some(error.to_string());
            return Step::Failed(error);
        }
        if let Some(retry_at) = self.retry_at {
            if now_nanos < retry_at {
                return Step::Wait {
                    retry_at: Some(retry_at),
                };
            }
            self.retry_at = None;
        }
        let Some(mut op) = self.op.take() else {
            return Step::Complete;
        };
        match self.advance_op(&mut op, now_nanos) {
            Ok(StepAction::Wait { retry_at }) => {
                self.op = Some(op);
                self.retry_at = retry_at;
                Step::Wait { retry_at }
            }
            Ok(StepAction::Complete) => Step::Complete,
            Err(error) => {
                self.retry_at = None;
                self.last_error = Some(error.to_string());
                Step::Failed(error)
            }
        }
    }

    fn advance_op(&mut self, op: &mut Op, now_nanos: u64) -> Result<StepAction, EspError> {
        match op {
            Op::Connect(connect) => self.advance_connect(connect, now_nanos),
            Op::AccessPoint(ap) => self.advance_access_point(ap, now_nanos),
            Op::Disconnect(disconnect) => self.advance_disconnect(disconnect, now_nanos),
        }
    }

    fn begin_command(
        &mut self,
        if_type: u8,
        command: u8,
        reserved: u8,
        data: &[u8],
        expected_seq: &mut u16,
    ) -> Result<bool, EspError> {
        match self.try_send_command(if_type, command, reserved, data)? {
            Some(seq) => {
                *expected_seq = seq;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn poll_command<S: Copy>(
        &mut self,
        command: u8,
        expected_seq: u16,
        now_nanos: u64,
        stage: &mut S,
        send_stage: S,
    ) -> Result<CommandOutcome, EspError> {
        let Some(response) = self.take_response(command, expected_seq) else {
            return Ok(CommandOutcome::Pending);
        };
        match response.status {
            CMD_RESPONSE_SUCCESS => Ok(CommandOutcome::Response(CMD_RESPONSE_SUCCESS)),
            CMD_RESPONSE_BUSY => {
                *stage = send_stage;
                Ok(CommandOutcome::Busy(
                    now_nanos.saturating_add(RETRY_DELAY_NANOS),
                ))
            }
            status => Ok(CommandOutcome::Response(status)),
        }
    }

    fn advance_connect(
        &mut self,
        connect: &mut ConnectOp,
        now_nanos: u64,
    ) -> Result<StepAction, EspError> {
        for _ in 0..32 {
            let flow = match connect.stage {
                ConnectStage::SendInit
                | ConnectStage::WaitInitResp
                | ConnectStage::SendScan
                | ConnectStage::WaitScanResp
                | ConnectStage::WaitScanDone => {
                    self.advance_connect_discovery(connect, now_nanos)?
                }
                ConnectStage::SendAuth
                | ConnectStage::WaitAuthResp
                | ConnectStage::WaitAuthEvent
                | ConnectStage::SendAssoc
                | ConnectStage::WaitAssocResp
                | ConnectStage::WaitAssocEvent => {
                    self.advance_connect_association(connect, now_nanos)?
                }
                ConnectStage::WaitHandshake
                | ConnectStage::SendM4
                | ConnectStage::AddPairwiseKey
                | ConnectStage::WaitPairwiseKeyResp
                | ConnectStage::AddGroupKey
                | ConnectStage::WaitGroupKeyResp
                | ConnectStage::SendDefaultKey
                | ConnectStage::WaitDefaultKeyResp
                | ConnectStage::SendAuthorize
                | ConnectStage::WaitAuthorizeResp => {
                    self.advance_connect_keys(connect, now_nanos)?
                }
            };
            match flow {
                StageFlow::Continue => {}
                StageFlow::Wait(retry_at) => return Ok(StepAction::Wait { retry_at }),
                StageFlow::Complete => return Ok(StepAction::Complete),
            }
        }
        Err(EspError::InvalidState)
    }

    fn advance_connect_discovery(
        &mut self,
        connect: &mut ConnectOp,
        now_nanos: u64,
    ) -> Result<StageFlow, EspError> {
        match connect.stage {
            ConnectStage::SendInit => {
                let data = cmd_init_interface_data();
                if !self.begin_command(
                    IF_STA,
                    CMD_INIT_INTERFACE,
                    0,
                    &data,
                    &mut connect.expected_seq,
                )? {
                    return Ok(StageFlow::Wait(None));
                }
                connect.stage = ConnectStage::WaitInitResp;
                Ok(StageFlow::Continue)
            }
            ConnectStage::WaitInitResp => match self.poll_command(
                CMD_INIT_INTERFACE,
                connect.expected_seq,
                now_nanos,
                &mut connect.stage,
                ConnectStage::SendInit,
            )? {
                CommandOutcome::Pending => Ok(StageFlow::Wait(None)),
                CommandOutcome::Busy(retry_at) => Ok(StageFlow::Wait(Some(retry_at))),
                CommandOutcome::Response(CMD_RESPONSE_SUCCESS) => {
                    self.started = true;
                    connect.stage = ConnectStage::SendScan;
                    Ok(StageFlow::Continue)
                }
                CommandOutcome::Response(status) => Err(EspError::Command {
                    cmd: CMD_INIT_INTERFACE,
                    status,
                }),
            },
            ConnectStage::SendScan => {
                connect.scan_best = None;
                connect.scan_done = false;
                connect.scan_collecting = true;
                let data = cmd_scan_data(&connect.ssid);
                if !self.begin_command(
                    IF_STA,
                    CMD_SCAN_REQUEST,
                    0,
                    &data,
                    &mut connect.expected_seq,
                )? {
                    return Ok(StageFlow::Wait(None));
                }
                connect.stage = ConnectStage::WaitScanResp;
                Ok(StageFlow::Continue)
            }
            ConnectStage::WaitScanResp => match self.poll_command(
                CMD_SCAN_REQUEST,
                connect.expected_seq,
                now_nanos,
                &mut connect.stage,
                ConnectStage::SendScan,
            )? {
                CommandOutcome::Pending => Ok(StageFlow::Wait(None)),
                CommandOutcome::Busy(retry_at) => {
                    connect.scan_collecting = false;
                    Ok(StageFlow::Wait(Some(retry_at)))
                }
                CommandOutcome::Response(CMD_RESPONSE_SUCCESS) => {
                    connect.stage = ConnectStage::WaitScanDone;
                    if connect.scan_done {
                        Ok(StageFlow::Continue)
                    } else {
                        Ok(StageFlow::Wait(None))
                    }
                }
                CommandOutcome::Response(status) => {
                    connect.scan_collecting = false;
                    Err(EspError::Command {
                        cmd: CMD_SCAN_REQUEST,
                        status,
                    })
                }
            },
            ConnectStage::WaitScanDone => {
                if !connect.scan_done {
                    return Ok(StageFlow::Wait(None));
                }
                connect.scan_collecting = false;
                let Some(ap) = connect.scan_best.take() else {
                    return Err(EspError::AccessPointNotFound);
                };
                let local_mac = self.mac_address();
                if connect.secured {
                    let pmk = connect.pmk.take().ok_or(EspError::InvalidState)?;
                    if !ap.wpa2_psk_ccmp || ap.rsn_ie.is_none() {
                        return Err(EspError::SecurityMismatch);
                    }
                    let entropy = connect.entropy.take().ok_or(EspError::MissingEntropy)?;
                    connect.handshake = Some(Wpa2Handshake::new(pmk, ap.bssid, local_mac, entropy));
                } else if ap.privacy || ap.rsn_ie.is_some() {
                    return Err(EspError::PassphraseRequired);
                }
                log::info!(
                    "[wifi] connecting to {:?} bssid={:02x?} channel={}",
                    String::from_utf8_lossy(&connect.ssid),
                    ap.bssid,
                    ap.channel
                );
                connect.ap = Some(ap);
                connect.stage = ConnectStage::SendAuth;
                Ok(StageFlow::Continue)
            }
            _ => Err(EspError::InvalidState),
        }
    }

    fn advance_connect_association(
        &mut self,
        connect: &mut ConnectOp,
        now_nanos: u64,
    ) -> Result<StageFlow, EspError> {
        match connect.stage {
            ConnectStage::SendAuth => {
                let ap = connect.ap.as_ref().ok_or(EspError::InvalidState)?;
                let data = cmd_sta_auth_data(ap.bssid, ap.channel, &connect.ssid);
                if !self.begin_command(IF_STA, CMD_STA_AUTH, 0, &data, &mut connect.expected_seq)? {
                    return Ok(StageFlow::Wait(None));
                }
                connect.stage = ConnectStage::WaitAuthResp;
                Ok(StageFlow::Continue)
            }
            ConnectStage::WaitAuthResp => match self.poll_command(
                CMD_STA_AUTH,
                connect.expected_seq,
                now_nanos,
                &mut connect.stage,
                ConnectStage::SendAuth,
            )? {
                CommandOutcome::Pending => Ok(StageFlow::Wait(None)),
                CommandOutcome::Busy(retry_at) => Ok(StageFlow::Wait(Some(retry_at))),
                CommandOutcome::Response(CMD_RESPONSE_SUCCESS) => {
                    connect.stage = ConnectStage::WaitAuthEvent;
                    Ok(StageFlow::Continue)
                }
                CommandOutcome::Response(status) => Err(EspError::Command {
                    cmd: CMD_STA_AUTH,
                    status,
                }),
            },
            ConnectStage::WaitAuthEvent => {
                let Some(event) = connect.auth_event.take() else {
                    return Ok(StageFlow::Wait(None));
                };
                if event.auth_seq != connect.expected_seq {
                    log::warn!(
                        "[wifi] dropping auth event for seq {} (expected {})",
                        event.auth_seq,
                        connect.expected_seq
                    );
                    return Ok(StageFlow::Wait(None));
                }
                if event.status != 0 {
                    return Err(EspError::AuthRejected(event.status));
                }
                connect.stage = ConnectStage::SendAssoc;
                Ok(StageFlow::Continue)
            }
            ConnectStage::SendAssoc => {
                let secured = connect.secured;
                let ie = secured.then_some(RSN_IE_CCMP_PSK.as_slice());
                let data = cmd_sta_assoc_data(ie, secured);
                if !self.begin_command(
                    IF_STA,
                    CMD_STA_ASSOC,
                    0,
                    &data,
                    &mut connect.expected_seq,
                )? {
                    return Ok(StageFlow::Wait(None));
                }
                connect.stage = ConnectStage::WaitAssocResp;
                Ok(StageFlow::Continue)
            }
            ConnectStage::WaitAssocResp => match self.poll_command(
                CMD_STA_ASSOC,
                connect.expected_seq,
                now_nanos,
                &mut connect.stage,
                ConnectStage::SendAssoc,
            )? {
                CommandOutcome::Pending => Ok(StageFlow::Wait(None)),
                CommandOutcome::Busy(retry_at) => Ok(StageFlow::Wait(Some(retry_at))),
                CommandOutcome::Response(CMD_RESPONSE_SUCCESS) => {
                    connect.stage = ConnectStage::WaitAssocEvent;
                    Ok(StageFlow::Continue)
                }
                CommandOutcome::Response(status) => Err(EspError::Command {
                    cmd: CMD_STA_ASSOC,
                    status,
                }),
            },
            ConnectStage::WaitAssocEvent => {
                let Some(event) = connect.assoc_event.take() else {
                    return Ok(StageFlow::Wait(None));
                };
                if event.assoc_seq != connect.expected_seq {
                    log::warn!(
                        "[wifi] dropping assoc event for seq {} (expected {})",
                        event.assoc_seq,
                        connect.expected_seq
                    );
                    return Ok(StageFlow::Wait(None));
                }
                if event.status != 0 {
                    return Err(EspError::AssocRejected(event.status));
                }
                connect.assoc_ok = true;
                if !connect.secured {
                    let ap = connect.ap.as_ref().ok_or(EspError::InvalidState)?;
                    self.finish_station_connect(connect.ssid.clone(), ap.bssid, Mode::Station);
                    return Ok(StageFlow::Complete);
                }
                connect.stage = ConnectStage::WaitHandshake;
                Ok(StageFlow::Continue)
            }
            _ => Err(EspError::InvalidState),
        }
    }

    fn advance_connect_keys(
        &mut self,
        connect: &mut ConnectOp,
        now_nanos: u64,
    ) -> Result<StageFlow, EspError> {
        match connect.stage {
            ConnectStage::WaitHandshake => {
                if !connect.assoc_ok || connect.keys.is_none() {
                    return Ok(StageFlow::Wait(None));
                }
                connect.stage = ConnectStage::SendM4;
                Ok(StageFlow::Continue)
            }
            ConnectStage::SendM4 => {
                self.flush_control_tx();
                if !self.control_tx.is_empty() {
                    return Ok(StageFlow::Wait(None));
                }
                let ap = connect.ap.as_ref().ok_or(EspError::InvalidState)?;
                let keys = connect.keys.as_ref().ok_or(EspError::InvalidState)?;
                let local_mac = self.mac_address();
                let ethernet = wrap_eapol_ethernet(ap.bssid, local_mac, &keys.m4);
                if !self.try_send_eapol(IF_STA, &ethernet)? {
                    return Ok(StageFlow::Wait(None));
                }
                log::info!("[wifi] WPA2 M4 sent to bssid={:02x?}", ap.bssid);
                connect.stage = ConnectStage::AddPairwiseKey;
                Ok(StageFlow::Continue)
            }
            ConnectStage::AddPairwiseKey => {
                let ap = connect.ap.as_ref().ok_or(EspError::InvalidState)?;
                let keys = connect.keys.as_ref().ok_or(EspError::InvalidState)?;
                let data =
                    cmd_add_key_data(WIFI_WPA_ALG_CCMP, 0, &keys.temporal_key, ap.bssid, &[]);
                if !self.begin_command(IF_STA, CMD_ADD_KEY, 0, &data, &mut connect.expected_seq)? {
                    return Ok(StageFlow::Wait(None));
                }
                connect.stage = ConnectStage::WaitPairwiseKeyResp;
                Ok(StageFlow::Continue)
            }
            ConnectStage::WaitPairwiseKeyResp => match self.poll_command(
                CMD_ADD_KEY,
                connect.expected_seq,
                now_nanos,
                &mut connect.stage,
                ConnectStage::AddPairwiseKey,
            )? {
                CommandOutcome::Pending => Ok(StageFlow::Wait(None)),
                CommandOutcome::Busy(retry_at) => Ok(StageFlow::Wait(Some(retry_at))),
                CommandOutcome::Response(CMD_RESPONSE_SUCCESS) => {
                    connect.stage = ConnectStage::AddGroupKey;
                    Ok(StageFlow::Continue)
                }
                CommandOutcome::Response(status) => Err(EspError::Command {
                    cmd: CMD_ADD_KEY,
                    status,
                }),
            },
            ConnectStage::AddGroupKey => {
                let keys = connect.keys.as_ref().ok_or(EspError::InvalidState)?;
                let data = cmd_add_key_data(
                    WIFI_WPA_ALG_CCMP,
                    u32::from(keys.group_key_index),
                    &keys.group_key,
                    [0; 6],
                    &[],
                );
                if !self.begin_command(IF_STA, CMD_ADD_KEY, 0, &data, &mut connect.expected_seq)? {
                    return Ok(StageFlow::Wait(None));
                }
                connect.stage = ConnectStage::WaitGroupKeyResp;
                Ok(StageFlow::Continue)
            }
            ConnectStage::WaitGroupKeyResp => match self.poll_command(
                CMD_ADD_KEY,
                connect.expected_seq,
                now_nanos,
                &mut connect.stage,
                ConnectStage::AddGroupKey,
            )? {
                CommandOutcome::Pending => Ok(StageFlow::Wait(None)),
                CommandOutcome::Busy(retry_at) => Ok(StageFlow::Wait(Some(retry_at))),
                CommandOutcome::Response(CMD_RESPONSE_SUCCESS) => {
                    connect.stage = ConnectStage::SendDefaultKey;
                    Ok(StageFlow::Continue)
                }
                CommandOutcome::Response(status) => Err(EspError::Command {
                    cmd: CMD_ADD_KEY,
                    status,
                }),
            },
            ConnectStage::SendDefaultKey => {
                let keys = connect.keys.as_ref().ok_or(EspError::InvalidState)?;
                let data = cmd_set_default_key_data(u32::from(keys.group_key_index));
                if !self.begin_command(
                    IF_STA,
                    CMD_SET_DEFAULT_KEY,
                    0,
                    &data,
                    &mut connect.expected_seq,
                )? {
                    return Ok(StageFlow::Wait(None));
                }
                connect.stage = ConnectStage::WaitDefaultKeyResp;
                Ok(StageFlow::Continue)
            }
            ConnectStage::WaitDefaultKeyResp => match self.poll_command(
                CMD_SET_DEFAULT_KEY,
                connect.expected_seq,
                now_nanos,
                &mut connect.stage,
                ConnectStage::SendDefaultKey,
            )? {
                CommandOutcome::Pending => Ok(StageFlow::Wait(None)),
                CommandOutcome::Busy(retry_at) => Ok(StageFlow::Wait(Some(retry_at))),
                CommandOutcome::Response(CMD_RESPONSE_SUCCESS) => {
                    connect.stage = ConnectStage::SendAuthorize;
                    Ok(StageFlow::Continue)
                }
                CommandOutcome::Response(status) => Err(EspError::Command {
                    cmd: CMD_SET_DEFAULT_KEY,
                    status,
                }),
            },
            ConnectStage::SendAuthorize => {
                let ap = connect.ap.as_ref().ok_or(EspError::InvalidState)?;
                let data = cmd_sta_set_authorized_data(ap.bssid, true);
                if !self.begin_command(
                    IF_STA,
                    CMD_STA_SET_AUTHORIZED,
                    0,
                    &data,
                    &mut connect.expected_seq,
                )? {
                    return Ok(StageFlow::Wait(None));
                }
                connect.stage = ConnectStage::WaitAuthorizeResp;
                Ok(StageFlow::Continue)
            }
            ConnectStage::WaitAuthorizeResp => match self.poll_command(
                CMD_STA_SET_AUTHORIZED,
                connect.expected_seq,
                now_nanos,
                &mut connect.stage,
                ConnectStage::SendAuthorize,
            )? {
                CommandOutcome::Pending => Ok(StageFlow::Wait(None)),
                CommandOutcome::Busy(retry_at) => Ok(StageFlow::Wait(Some(retry_at))),
                CommandOutcome::Response(CMD_RESPONSE_SUCCESS) => {
                    let ap = connect.ap.as_ref().ok_or(EspError::InvalidState)?;
                    self.finish_station_connect(connect.ssid.clone(), ap.bssid, Mode::Station);
                    Ok(StageFlow::Complete)
                }
                CommandOutcome::Response(status) => Err(EspError::Command {
                    cmd: CMD_STA_SET_AUTHORIZED,
                    status,
                }),
            },
            _ => Err(EspError::InvalidState),
        }
    }

    fn finish_station_connect(&mut self, ssid: Vec<u8>, bssid: [u8; 6], mode: Mode) {
        self.mode = mode;
        self.connected = true;
        self.current_ssid = Some(ssid);
        self.current_bssid = Some(bssid);
        self.started = true;
        log::info!("[wifi] station connected bssid={bssid:02x?}");
    }

    fn advance_access_point(
        &mut self,
        ap: &mut AccessPointOp,
        now_nanos: u64,
    ) -> Result<StepAction, EspError> {
        for _ in 0..8 {
            let flow = match ap.stage {
                AccessPointStage::SendInit => {
                    let data = cmd_init_interface_data();
                    if !self.begin_command(
                        IF_AP,
                        CMD_INIT_INTERFACE,
                        0,
                        &data,
                        &mut ap.expected_seq,
                    )? {
                        return Ok(StepAction::Wait { retry_at: None });
                    }
                    ap.stage = AccessPointStage::WaitInitResp;
                    StageFlow::Continue
                }
                AccessPointStage::WaitInitResp => match self.poll_command(
                    CMD_INIT_INTERFACE,
                    ap.expected_seq,
                    now_nanos,
                    &mut ap.stage,
                    AccessPointStage::SendInit,
                )? {
                    CommandOutcome::Pending => StageFlow::Wait(None),
                    CommandOutcome::Busy(retry_at) => StageFlow::Wait(Some(retry_at)),
                    CommandOutcome::Response(CMD_RESPONSE_SUCCESS) => {
                        self.started = true;
                        ap.stage = AccessPointStage::SendConfig;
                        StageFlow::Continue
                    }
                    CommandOutcome::Response(status) => {
                        return Err(EspError::Command {
                            cmd: CMD_INIT_INTERFACE,
                            status,
                        });
                    }
                },
                AccessPointStage::SendConfig => {
                    let data = cmd_ap_config_data(&ap.ssid, ap.channel);
                    if !self.begin_command(IF_AP, CMD_AP_CONFIG, 0, &data, &mut ap.expected_seq)? {
                        return Ok(StepAction::Wait { retry_at: None });
                    }
                    ap.stage = AccessPointStage::WaitConfigResp;
                    StageFlow::Continue
                }
                AccessPointStage::WaitConfigResp => match self.poll_command(
                    CMD_AP_CONFIG,
                    ap.expected_seq,
                    now_nanos,
                    &mut ap.stage,
                    AccessPointStage::SendConfig,
                )? {
                    CommandOutcome::Pending => StageFlow::Wait(None),
                    CommandOutcome::Busy(retry_at) => StageFlow::Wait(Some(retry_at)),
                    CommandOutcome::Response(CMD_RESPONSE_SUCCESS) => {
                        ap.stage = AccessPointStage::WaitReady;
                        StageFlow::Wait(Some(now_nanos.saturating_add(self.ap_ready_delay_nanos)))
                    }
                    CommandOutcome::Response(status) => {
                        return Err(EspError::Command {
                            cmd: CMD_AP_CONFIG,
                            status,
                        });
                    }
                },
                AccessPointStage::WaitReady => {
                    self.mode = Mode::AccessPoint;
                    self.connected = true;
                    self.current_ssid = Some(ap.ssid.clone());
                    self.current_bssid = None;
                    self.started = true;
                    log::info!(
                        "[wifi] open access point ready ssid={:?} channel={}",
                        String::from_utf8_lossy(&ap.ssid),
                        ap.channel
                    );
                    StageFlow::Complete
                }
            };
            match flow {
                StageFlow::Continue => {}
                StageFlow::Wait(retry_at) => return Ok(StepAction::Wait { retry_at }),
                StageFlow::Complete => return Ok(StepAction::Complete),
            }
        }
        Err(EspError::InvalidState)
    }

    fn advance_disconnect(
        &mut self,
        disconnect: &mut DisconnectOp,
        now_nanos: u64,
    ) -> Result<StepAction, EspError> {
        for _ in 0..4 {
            let flow = match disconnect.stage {
                DisconnectStage::Send => {
                    if !self.begin_command(
                        disconnect.if_type,
                        disconnect.command,
                        disconnect.reserved,
                        &disconnect.data,
                        &mut disconnect.expected_seq,
                    )? {
                        return Ok(StepAction::Wait { retry_at: None });
                    }
                    disconnect.stage = DisconnectStage::WaitResp;
                    StageFlow::Continue
                }
                DisconnectStage::WaitResp => match self.poll_command(
                    disconnect.command,
                    disconnect.expected_seq,
                    now_nanos,
                    &mut disconnect.stage,
                    DisconnectStage::Send,
                )? {
                    CommandOutcome::Pending => StageFlow::Wait(None),
                    CommandOutcome::Busy(retry_at) => StageFlow::Wait(Some(retry_at)),
                    CommandOutcome::Response(CMD_RESPONSE_SUCCESS)
                    | CommandOutcome::Response(1) => {
                        self.clear_link();
                        StageFlow::Complete
                    }
                    CommandOutcome::Response(status) => {
                        return Err(EspError::Command {
                            cmd: disconnect.command,
                            status,
                        });
                    }
                },
            };
            match flow {
                StageFlow::Continue => {}
                StageFlow::Wait(retry_at) => return Ok(StepAction::Wait { retry_at }),
                StageFlow::Complete => return Ok(StepAction::Complete),
            }
        }
        Err(EspError::InvalidState)
    }

    fn clear_link(&mut self) {
        self.connected = false;
        self.current_ssid = None;
        self.current_bssid = None;
        self.mode = Mode::Unknown;
    }

    pub fn clear_op(&mut self) {
        self.op = None;
        self.retry_at = None;
        self.op_error = None;
    }
}

pub enum OpInput {
    Connect {
        ssid: Vec<u8>,
        pmk: Option<[u8; 32]>,
        entropy: Option<[u8; 32]>,
    },
    AccessPoint {
        ssid: Vec<u8>,
        channel: u8,
    },
    Disconnect,
}

#[derive(Debug)]
pub enum Step {
    Complete,
    Wait { retry_at: Option<u64> },
    Failed(EspError),
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;
    use crate::protocol::{
        SHM_CTRL, SHM_MAGIC, SHM_MAGIC_OFF, SHM_SIZE, SHM_VERSION, SHM_VERSION_OFF,
    };

    struct TestState {
        _shm: Vec<u32>,
        _doorbell: Vec<u32>,
        state: CoreState,
    }

    impl TestState {
        fn new(control_timeout_nanos: u64, frame_size: usize) -> Self {
            let mut shm = vec![0u32; SHM_SIZE / 4];
            let base = shm.as_mut_ptr() as usize;
            let magic = SHM_MAGIC.to_le_bytes();
            let version = SHM_VERSION.to_le_bytes();
            unsafe {
                let bytes = base as *mut u8;
                core::ptr::copy_nonoverlapping(
                    magic.as_ptr(),
                    bytes.add(SHM_CTRL + SHM_MAGIC_OFF),
                    4,
                );
                core::ptr::copy_nonoverlapping(
                    version.as_ptr(),
                    bytes.add(SHM_CTRL + SHM_VERSION_OFF),
                    4,
                );
            }
            let mut doorbell = vec![0u32; 2];
            let doorbell_base = doorbell.as_mut_ptr() as usize;
            // SAFETY: both vectors stay alive in the harness for the test.
            let transport = unsafe { ShmTransport::new(base, doorbell_base).unwrap() };
            Self {
                _shm: shm,
                _doorbell: doorbell,
                state: CoreState::new(transport, control_timeout_nanos, 0, frame_size),
            }
        }
    }

    fn zero_clock() -> u64 {
        0
    }

    fn decode(hex: &str) -> Vec<u8> {
        assert!(hex.len().is_multiple_of(2));
        (0..hex.len() / 2)
            .map(|index| u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn data_frames_use_the_configured_frame_size() {
        let mut harness = TestState::new(1_000_000_000, 4096);
        let header = PayloadHeader {
            if_type: IF_STA,
            if_num: 0,
            flags: 0,
            packet_type: PKT_DATA,
            reserved1: 0,
            len: 0,
            offset: 12,
            checksum: 0,
            last: 0,
        };
        harness.state.handle_data(header, &vec![0u8; 2049]);
        assert_eq!(
            harness.state.take_rx_frame().map(|frame| frame.len()),
            Some(2049),
            "frames above 2048 must follow the configured DMA size"
        );
        harness.state.handle_data(header, &vec![0u8; 4096]);
        assert_eq!(
            harness.state.take_rx_frame().map(|frame| frame.len()),
            Some(4096)
        );
        harness.state.handle_data(header, &vec![0u8; 4097]);
        assert!(harness.state.take_rx_frame().is_none());
        harness.state.handle_data(header, &[0u8; 13]);
        assert!(harness.state.take_rx_frame().is_none());
    }

    #[test]
    fn boot_poll_honors_the_monotonic_deadline() {
        let mut harness = TestState::new(0, 2048);
        harness.state.poll_boot_once(zero_clock);
        assert!(matches!(
            harness.state.boot_result(),
            Err(EspError::Boot(_))
        ));
    }

    #[test]
    fn retransmitted_m3_resends_m4_after_keys_are_installed() {
        let mut harness = TestState::new(1_000_000_000, 2048);
        let bssid = [0x02, 0, 0, 0, 0, 1];
        let local = [0x02, 0, 0, 0, 0, 2];
        harness.state.boot = Some(crate::protocol::BootInfo {
            base_mac: local,
            ..Default::default()
        });
        let mut pmk = [0u8; 32];
        pmk.copy_from_slice(&decode(
            "f42c6fc52df0ebef9ebb4b90b38a5f902e83fe1b135a70e23aed762e9710a12e",
        ));
        let snonce: [u8; 32] = core::array::from_fn(|index| index as u8 + 32);
        harness.state.op = Some(Op::Connect(Box::new(ConnectOp {
            ssid: b"test".to_vec(),
            secured: true,
            pmk: None,
            entropy: None,
            stage: ConnectStage::WaitHandshake,
            expected_seq: 0,
            scan_best: None,
            scan_done: true,
            scan_collecting: false,
            ap: Some(ApInfo {
                ssid: b"test".to_vec(),
                bssid,
                channel: 1,
                rssi: -40,
                privacy: true,
                rsn_ie: Some(RSN_IE_CCMP_PSK.to_vec()),
                wpa2_psk_ccmp: true,
            }),
            auth_event: None,
            assoc_event: None,
            handshake: Some(Wpa2Handshake::new(pmk, bssid, local, snonce)),
            keys: None,
            assoc_ok: true,
        })));

        let m1 = decode(concat!(
            "0103005f02008a00000000000000000001000102030405060708090a0b0c0d0e",
            "0f101112131415161718191a1b1c1d1e1f000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "000000"
        ));
        let m3 = decode(concat!(
            "010300970213ca00000000000000000002000102030405060708090a0b0c0d0e",
            "0f101112131415161718191a1b1c1d1e1f000000000000000000000000000000",
            "0000000000000000000000000000000000d19b09020241b01069e5f1ad3a64f2",
            "f200383393d1f526159017e0b5cd983239112b93bd43f4ac12073e3052a3f3d5",
            "58345e387b34dfe6329c5b2434d25ca748cf310965b560f3380636"
        ));

        harness.state.handle_eapol(&m1);
        assert_eq!(harness.state.control_tx.len(), 1);
        harness.state.control_tx.clear();

        harness.state.handle_eapol(&m3);
        let m4 = match harness.state.op.as_ref() {
            Some(Op::Connect(connect)) => {
                assert!(connect.handshake.is_some());
                connect
                    .keys
                    .as_ref()
                    .expect("M3 must install keys")
                    .m4
                    .clone()
            }
            _ => panic!("connect op missing"),
        };
        harness.state.control_tx.clear();

        harness.state.handle_eapol(&m3);
        let expected = build_frame(
            IF_STA,
            0,
            PKT_EAPOL,
            &wrap_eapol_ethernet(bssid, local, &m4),
        );
        assert_eq!(harness.state.control_tx.len(), 1);
        assert_eq!(harness.state.control_tx.front(), Some(&expected));
    }
}
