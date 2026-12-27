//! Wire protocol shared by ESP-Hosted shared-memory frames and control commands.
//!
//! Frame layout, command payloads, event bodies, and boot TLVs mirror the
//! ESP32-S31 ESP-Hosted firmware ABI documented by the vendor tree. All
//! multi-byte fields are little-endian unless stated otherwise.

use alloc::{vec, vec::Vec};

pub const SHM_SIZE: usize = 0xd000;
pub const SHM_MAGIC: u32 = 0x4d48_5345; // "ESHM"
pub const SHM_VERSION: u32 = 2;

pub const SHM_CTRL: usize = 0x0000;
pub const SHM_MAGIC_OFF: usize = 0x00;
pub const SHM_VERSION_OFF: usize = 0x04;
pub const SHM_HOST_REQ_OFF: usize = 0x08;
pub const SHM_TO_HOST_CTRL: usize = 0x0100;
pub const SHM_TO_FW_CTRL: usize = 0x0200;
pub const SHM_HEAD_OFF: usize = 0x00;
pub const SHM_TAIL_OFF: usize = 0x40;
pub const SHM_WAIT_OFF: usize = 0x80;
pub const SHM_TO_FW_DATA: usize = 0x1000;
pub const SHM_TO_FW_SIZE: usize = 0x4000;
pub const SHM_TO_HOST_DATA: usize = 0x5000;
pub const SHM_TO_HOST_SIZE: usize = 0x8000;

pub const SHM_REQ_READY_REPLAY: u32 = 1 << 0;
/// Firmware receive-frame limit used when the boot event omits its RX size.
pub const DEFAULT_RX_BUF_SIZE: u32 = 8192;

pub const DOORBELL_FROM_CPU_1: usize = 0x0;
pub const DOORBELL_FROM_CPU_2: usize = 0x4;

pub const IF_STA: u8 = 0;
pub const IF_AP: u8 = 1;
pub const IF_INTERNAL: u8 = 3;

pub const PKT_DATA: u8 = 0;
pub const PKT_CMD_REQUEST: u8 = 1;
pub const PKT_CMD_RESPONSE: u8 = 2;
pub const PKT_EVENT: u8 = 3;
pub const PKT_EAPOL: u8 = 4;

pub const PAYLOAD_HEADER_LEN: usize = 12;
pub const MAX_PAYLOAD_OFFSET: usize = PAYLOAD_HEADER_LEN + 4;
pub const COMMAND_HEADER_LEN: usize = 8;

pub const CMD_INIT_INTERFACE: u8 = 1;
pub const CMD_SCAN_REQUEST: u8 = 4;
pub const CMD_DISCONNECT: u8 = 6;
pub const CMD_DEINIT_INTERFACE: u8 = 7;
pub const CMD_ADD_KEY: u8 = 8;
pub const CMD_SET_DEFAULT_KEY: u8 = 10;
pub const CMD_STA_AUTH: u8 = 11;
pub const CMD_STA_ASSOC: u8 = 12;
pub const CMD_AP_CONFIG: u8 = 24;
pub const CMD_STA_SET_AUTHORIZED: u8 = 32;

pub const CMD_RESPONSE_SUCCESS: u8 = 2;
pub const CMD_RESPONSE_BUSY: u8 = 3;

pub const EVENT_SCAN_RESULT: u8 = 1;
pub const EVENT_STA_DISCONNECT: u8 = 3;
pub const EVENT_AUTH_RX: u8 = 4;
pub const EVENT_ASSOC_RX: u8 = 5;

pub const ESP_INTERNAL_BOOTUP_EVENT: u8 = 1;

pub const BOOTUP_TAG_CAPABILITY: u8 = 0;
pub const BOOTUP_TAG_FW_DATA: u8 = 1;
pub const BOOTUP_TAG_FIRMWARE_CHIP_ID: u8 = 3;
pub const BOOTUP_TAG_RX_BUF_SIZE: u8 = 5;
pub const BOOTUP_TAG_EXT_CAPABILITY: u8 = 6;
pub const BOOTUP_TAG_BASE_MAC_INFO: u8 = 8;

pub const CAPABILITY_CHECKSUM_ENABLED: u32 = 1 << 7;
pub const CAPABILITY_WLAN_USB: u32 = 1 << 9;
pub const EXPECTED_FIRMWARE_CHIP_ID: u8 = 0x20; // ESP32-S31

pub const DISCONNECT_TYPE_DEAUTH: u8 = 0;

pub const WIFI_WPA_ALG_CCMP: u32 = 3;
pub const EAPOL_ETHER_TYPE: u16 = 0x888e;
pub const ETH_HEADER_LEN: usize = 14;
pub const IEEE_MGMT_HEADER_LEN: usize = 24;

pub const RSN_IE_ID: u8 = 0x30;
pub const RSN_IE_CCMP_PSK: [u8; 22] = wifi_wpa2::RSN_IE_CCMP_PSK;

/// ESP-Hosted 16-bit byte-sum checksum over one frame with its checksum field
/// treated as zero.
pub fn frame_checksum(frame: &[u8]) -> u16 {
    let mut sum = 0u16;
    for (index, &byte) in frame.iter().enumerate() {
        if index == 8 || index == 9 {
            continue;
        }
        sum = sum.wrapping_add(u16::from(byte));
    }
    sum
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PayloadHeader {
    pub if_type: u8,
    pub if_num: u8,
    pub flags: u8,
    pub packet_type: u8,
    pub reserved1: u8,
    pub len: u16,
    pub offset: u16,
    pub checksum: u16,
    pub last: u8,
}

impl PayloadHeader {
    /// Parses the outer frame header and returns the declared payload slice.
    pub fn parse(frame: &[u8]) -> Result<(Self, &[u8]), ParseError> {
        if frame.len() < PAYLOAD_HEADER_LEN {
            return Err(ParseError::Truncated);
        }
        let if_byte = frame[0];
        let header = Self {
            if_type: if_byte & 0x0f,
            if_num: if_byte >> 4,
            flags: frame[1],
            packet_type: frame[2],
            reserved1: frame[3],
            len: u16::from_le_bytes([frame[4], frame[5]]),
            offset: u16::from_le_bytes([frame[6], frame[7]]),
            checksum: u16::from_le_bytes([frame[8], frame[9]]),
            last: frame[11],
        };
        let offset = usize::from(header.offset);
        let len = usize::from(header.len);
        if !(PAYLOAD_HEADER_LEN..=MAX_PAYLOAD_OFFSET).contains(&offset)
            || offset.checked_add(len).is_none_or(|end| end > frame.len())
        {
            return Err(ParseError::InvalidPayloadBounds);
        }
        Ok((header, &frame[offset..offset + len]))
    }

    pub fn encode_into(&self, out: &mut [u8]) {
        debug_assert!(out.len() >= PAYLOAD_HEADER_LEN);
        out[0] = self.if_type | (self.if_num << 4);
        out[1] = self.flags;
        out[2] = self.packet_type;
        out[3] = self.reserved1;
        out[4..6].copy_from_slice(&self.len.to_le_bytes());
        out[6..8].copy_from_slice(&self.offset.to_le_bytes());
        out[8..10].copy_from_slice(&self.checksum.to_le_bytes());
        out[10] = 0;
        out[11] = self.last;
    }
}

/// Builds an outer-shared-memory frame with a 12-byte payload header.
pub fn build_frame(if_type: u8, if_num: u8, packet_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![0u8; PAYLOAD_HEADER_LEN + payload.len()];
    let header = PayloadHeader {
        if_type,
        if_num,
        flags: 0,
        packet_type,
        reserved1: 0,
        len: payload.len() as u16,
        offset: PAYLOAD_HEADER_LEN as u16,
        checksum: 0,
        last: 0,
    };
    header.encode_into(&mut frame[..PAYLOAD_HEADER_LEN]);
    frame[PAYLOAD_HEADER_LEN..].copy_from_slice(payload);
    frame
}

/// Builds one command-request frame carrying one command-header reserved byte.
pub fn build_command_frame_with_reserved(
    if_type: u8,
    cmd_code: u8,
    seq: u16,
    reserved1: u8,
    data: &[u8],
) -> Vec<u8> {
    let mut payload = vec![0u8; COMMAND_HEADER_LEN + data.len()];
    payload[0] = cmd_code;
    payload[1] = 0;
    payload[2..4].copy_from_slice(&(data.len() as u16).to_le_bytes());
    payload[4..6].copy_from_slice(&seq.to_le_bytes());
    payload[6] = reserved1;
    payload[COMMAND_HEADER_LEN..].copy_from_slice(data);
    build_frame(if_type, 0, PKT_CMD_REQUEST, &payload)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandResponse {
    pub cmd_code: u8,
    pub status: u8,
    pub seq: u16,
    pub data: Vec<u8>,
}

pub fn parse_command_response(payload: &[u8]) -> Result<CommandResponse, ParseError> {
    if payload.len() < COMMAND_HEADER_LEN {
        return Err(ParseError::Truncated);
    }
    let data_len = usize::from(u16::from_le_bytes([payload[2], payload[3]]));
    let available = payload.len() - COMMAND_HEADER_LEN;
    if data_len > available {
        return Err(ParseError::InvalidCommandLength);
    }
    Ok(CommandResponse {
        cmd_code: payload[0],
        status: payload[1],
        seq: u16::from_le_bytes([payload[4], payload[5]]),
        data: payload[COMMAND_HEADER_LEN..COMMAND_HEADER_LEN + data_len].to_vec(),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventHeader {
    pub event_code: u8,
    pub status: u8,
    pub len: u16,
}

pub fn parse_event_header(payload: &[u8]) -> Result<EventHeader, ParseError> {
    if payload.len() < 4 {
        return Err(ParseError::Truncated);
    }
    Ok(EventHeader {
        event_code: payload[0],
        status: payload[1],
        len: u16::from_le_bytes([payload[2], payload[3]]),
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FirmwareVersion {
    pub project: [u8; 3],
    pub major1: u8,
    pub major2: u8,
    pub minor: u8,
    pub patch1: u8,
    pub patch2: u8,
}

impl FirmwareVersion {
    pub fn display(&self) -> alloc::string::String {
        alloc::format!(
            "{}{} {}.{}.{}.{}",
            char::from(self.project[0]),
            char::from(self.project[1]),
            self.major1,
            self.major2,
            self.minor,
            self.patch1
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BootInfo {
    pub capabilities: u32,
    pub ext_capabilities: Option<u32>,
    pub chip_id: u8,
    pub rx_buf_size: Option<u32>,
    pub base_mac: [u8; 6],
    pub firmware: FirmwareVersion,
    pub reset_reason: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BootError {
    #[error("malformed boot event: {0}")]
    Malformed(&'static str),
    #[error("firmware lacks ESP-WLAN USB capability")]
    MissingWlanCapability,
    #[error("unsupported firmware chip id {0:#x}")]
    UnsupportedChip(u8),
    #[error("invalid base MAC address")]
    InvalidMac,
}

/// Parses one internal boot event payload received in the `to_host` ring.
pub fn parse_boot_event(payload: &[u8]) -> Result<BootInfo, BootError> {
    if payload.len() < 8 {
        return Err(BootError::Malformed("truncated event header"));
    }
    let header = parse_event_header(payload).map_err(|_| BootError::Malformed("event header"))?;
    if header.event_code != ESP_INTERNAL_BOOTUP_EVENT {
        return Err(BootError::Malformed("not a boot event"));
    }
    let tlv_len = usize::from(payload[4]);
    let start = 8usize;
    let end = start
        .checked_add(tlv_len)
        .ok_or(BootError::Malformed("TLV length overflow"))?;
    if end > payload.len() {
        return Err(BootError::Malformed("truncated TLV bytes"));
    }
    let mut cursor = &payload[start..end];
    let mut info = BootInfo::default();
    let mut saw_capability = false;
    let mut saw_fw = false;
    let mut saw_chip = false;
    let mut saw_mac = false;

    while !cursor.is_empty() {
        if cursor.len() < 2 {
            return Err(BootError::Malformed("truncated TLV header"));
        }
        let tag = cursor[0];
        let len = usize::from(cursor[1]);
        if cursor.len() < 2 + len {
            return Err(BootError::Malformed("truncated TLV value"));
        }
        let value = &cursor[2..2 + len];
        cursor = &cursor[2 + len..];
        match tag {
            BOOTUP_TAG_CAPABILITY => {
                if saw_capability {
                    return Err(BootError::Malformed("duplicate capability TLV"));
                }
                saw_capability = true;
                info.capabilities = match len {
                    1 => u32::from(value[0]),
                    2 => u32::from(u16::from_le_bytes([value[0], value[1]])),
                    4 => u32::from_le_bytes([value[0], value[1], value[2], value[3]]),
                    _ => return Err(BootError::Malformed("capability length")),
                };
            }
            BOOTUP_TAG_EXT_CAPABILITY => {
                if len != 4 {
                    return Err(BootError::Malformed("ext capability length"));
                }
                info.ext_capabilities =
                    Some(u32::from_le_bytes([value[0], value[1], value[2], value[3]]));
            }
            BOOTUP_TAG_FIRMWARE_CHIP_ID => {
                if len != 1 {
                    return Err(BootError::Malformed("chip id length"));
                }
                saw_chip = true;
                info.chip_id = value[0];
            }
            BOOTUP_TAG_RX_BUF_SIZE => {
                if len != 4 {
                    return Err(BootError::Malformed("RX buffer size length"));
                }
                info.rx_buf_size =
                    Some(u32::from_le_bytes([value[0], value[1], value[2], value[3]]));
            }
            BOOTUP_TAG_BASE_MAC_INFO => {
                if len != 7 {
                    return Err(BootError::Malformed("base MAC length"));
                }
                let mac = [value[0], value[1], value[2], value[3], value[4], value[5]];
                let count = value[6];
                if mac[0] & 1 != 0 || mac == [0; 6] || !matches!(count, 1 | 2 | 4) {
                    return Err(BootError::InvalidMac);
                }
                info.base_mac = mac;
                saw_mac = true;
            }
            BOOTUP_TAG_FW_DATA => {
                if len != 12 {
                    return Err(BootError::Malformed("firmware data length"));
                }
                info.firmware = FirmwareVersion {
                    project: [value[0], value[1], value[2]],
                    major1: value[3],
                    major2: value[4],
                    minor: value[5],
                    patch1: value[6],
                    patch2: value[7],
                };
                info.reset_reason = u32::from_le_bytes([value[8], value[9], value[10], value[11]]);
                saw_fw = true;
            }
            _ => {}
        }
    }

    if !saw_capability || !saw_fw || !saw_chip || !saw_mac {
        return Err(BootError::Malformed("missing required boot TLV"));
    }
    if info.capabilities & CAPABILITY_WLAN_USB == 0 {
        return Err(BootError::MissingWlanCapability);
    }
    if info.chip_id != EXPECTED_FIRMWARE_CHIP_ID {
        return Err(BootError::UnsupportedChip(info.chip_id));
    }
    if info.rx_buf_size.is_some_and(|size| size < 1536) {
        return Err(BootError::Malformed("RX buffer size too small"));
    }
    Ok(info)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApInfo {
    pub ssid: Vec<u8>,
    pub bssid: [u8; 6],
    pub channel: u8,
    pub rssi: i32,
    pub privacy: bool,
    pub rsn_ie: Option<Vec<u8>>,
    pub wpa2_psk_ccmp: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ScanResult {
    Done,
    Ap(ApInfo),
}

/// Parses one `EVENT_SCAN_RESULT` payload. A zero status is the scan-done
/// marker; a nonzero status carries a beacon/probe response body.
pub fn parse_scan_event(payload: &[u8]) -> Result<ScanResult, ParseError> {
    let header = parse_event_header(payload)?;
    if header.event_code != EVENT_SCAN_RESULT {
        return Err(ParseError::UnexpectedEvent);
    }
    if header.status == 0 {
        return Ok(ScanResult::Done);
    }
    if payload.len() < 28 {
        return Err(ParseError::Truncated);
    }
    let bssid: [u8; 6] = payload[4..10].try_into().expect("slice has six bytes");
    let channel = payload[11];
    let rssi = i32::from_le_bytes([payload[12], payload[13], payload[14], payload[15]]);
    let frame_len = usize::from(u16::from_le_bytes([payload[24], payload[25]]));
    let frame = payload
        .get(
            28..28usize
                .checked_add(frame_len)
                .ok_or(ParseError::Truncated)?,
        )
        .ok_or(ParseError::Truncated)?;
    if frame.len() < 12 {
        return Err(ParseError::Truncated);
    }
    let capability = u16::from_le_bytes([frame[10], frame[11]]);
    let privacy = capability & 0x0010 != 0;
    let mut ssid = Vec::new();
    let mut rsn_ie = None;
    let mut wpa2_psk_ccmp = false;
    let mut cursor = &frame[12..];
    while !cursor.is_empty() {
        if cursor.len() < 2 {
            return Err(ParseError::InvalidInformationElement);
        }
        let id = cursor[0];
        let len = usize::from(cursor[1]);
        if cursor.len() < 2 + len {
            return Err(ParseError::InvalidInformationElement);
        }
        let body = &cursor[2..2 + len];
        if id == 0 {
            ssid = body.to_vec();
        } else if id == RSN_IE_ID {
            let ie = &cursor[..2 + len];
            rsn_ie = Some(ie.to_vec());
            wpa2_psk_ccmp = wifi_wpa2::is_wpa2_psk_ccmp_rsn_ie(ie);
        }
        cursor = &cursor[2 + len..];
    }
    Ok(ScanResult::Ap(ApInfo {
        ssid,
        bssid,
        channel,
        rssi,
        privacy,
        rsn_ie,
        wpa2_psk_ccmp,
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthEvent {
    pub bssid: [u8; 6],
    pub auth_seq: u16,
    pub status: u16,
}

pub fn parse_auth_event(payload: &[u8]) -> Result<AuthEvent, ParseError> {
    let header = parse_event_header(payload)?;
    if header.event_code != EVENT_AUTH_RX || payload.len() < 28 {
        return Err(ParseError::Truncated);
    }
    let bssid: [u8; 6] = payload[4..10].try_into().expect("slice has six bytes");
    let frame_len = usize::from(u16::from_le_bytes([payload[24], payload[25]]));
    let auth_seq = u16::from_le_bytes([payload[26], payload[27]]);
    let frame = payload
        .get(
            28..28usize
                .checked_add(frame_len)
                .ok_or(ParseError::Truncated)?,
        )
        .ok_or(ParseError::Truncated)?;
    if frame.len() < IEEE_MGMT_HEADER_LEN + 6 {
        return Err(ParseError::Truncated);
    }
    let body = &frame[IEEE_MGMT_HEADER_LEN..];
    let status = u16::from_le_bytes([body[4], body[5]]);
    Ok(AuthEvent {
        bssid,
        auth_seq,
        status,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AssocEvent {
    pub bssid: [u8; 6],
    pub assoc_seq: u16,
    pub status: u16,
}

pub fn parse_assoc_event(payload: &[u8]) -> Result<AssocEvent, ParseError> {
    let header = parse_event_header(payload)?;
    if header.event_code != EVENT_ASSOC_RX || payload.len() < 62 {
        return Err(ParseError::Truncated);
    }
    let bssid: [u8; 6] = payload[4..10].try_into().expect("slice has six bytes");
    let assoc_seq = u16::from_le_bytes([payload[46], payload[47]]);
    let frame_len = usize::from(u16::from_le_bytes([payload[48], payload[49]]));
    let frame = payload
        .get(
            62..62usize
                .checked_add(frame_len)
                .ok_or(ParseError::Truncated)?,
        )
        .ok_or(ParseError::Truncated)?;
    if frame.len() < IEEE_MGMT_HEADER_LEN + 4 {
        return Err(ParseError::Truncated);
    }
    let body = &frame[IEEE_MGMT_HEADER_LEN..];
    let status = u16::from_le_bytes([body[2], body[3]]);
    Ok(AssocEvent {
        bssid,
        assoc_seq,
        status,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisconnectEvent {
    pub bssid: [u8; 6],
    pub ssid: [u8; 33],
    pub reason: u8,
    pub disconnect_seq: u16,
    pub subtype: u8,
}

pub fn parse_disconnect_event(payload: &[u8]) -> Result<DisconnectEvent, ParseError> {
    let header = parse_event_header(payload)?;
    if header.event_code != EVENT_STA_DISCONNECT || payload.len() < 46 {
        return Err(ParseError::Truncated);
    }
    let mut ssid = [0u8; 33];
    ssid.copy_from_slice(&payload[10..43]);
    Ok(DisconnectEvent {
        bssid: payload[4..10].try_into().expect("slice has six bytes"),
        ssid,
        reason: payload[43],
        disconnect_seq: u16::from_le_bytes([payload[44], payload[45]]),
        subtype: header.status,
    })
}

pub fn extract_eapol_ethernet(frame: &[u8]) -> Option<&[u8]> {
    if frame.len() < ETH_HEADER_LEN {
        return None;
    }
    if u16::from_be_bytes([frame[12], frame[13]]) != EAPOL_ETHER_TYPE {
        return None;
    }
    Some(&frame[ETH_HEADER_LEN..])
}

pub fn wrap_eapol_ethernet(dst: [u8; 6], src: [u8; 6], eapol: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(ETH_HEADER_LEN + eapol.len());
    frame.extend_from_slice(&dst);
    frame.extend_from_slice(&src);
    frame.extend_from_slice(&EAPOL_ETHER_TYPE.to_be_bytes());
    frame.extend_from_slice(eapol);
    frame
}

pub fn cmd_init_interface_data() -> Vec<u8> {
    Vec::new()
}

pub fn cmd_scan_data(ssid: &[u8]) -> Vec<u8> {
    let mut data = vec![0u8; 44];
    let len = ssid.len().min(32);
    data[8..8 + len].copy_from_slice(&ssid[..len]);
    data
}

pub fn cmd_sta_auth_data(bssid: [u8; 6], channel: u8, ssid: &[u8]) -> Vec<u8> {
    let mut data = vec![0u8; 72];
    data[..6].copy_from_slice(&bssid);
    data[6] = channel;
    data[7] = 0; // WLAN_AUTH_OPEN
    let len = ssid.len().min(32);
    data[8..8 + len].copy_from_slice(&ssid[..len]);
    data
}

pub fn cmd_sta_assoc_data(rsn_ie: Option<&[u8]>, control_port: bool) -> Vec<u8> {
    let ie = rsn_ie.unwrap_or(&[]);
    let mut data = vec![0u8; 4 + ie.len()];
    data[0] = ie.len() as u8;
    data[1] = 0; // not a reassociation
    data[2] = u8::from(control_port);
    data[4..].copy_from_slice(ie);
    data
}

pub fn cmd_disconnect_data(reason_code: u16, mac: [u8; 6]) -> Vec<u8> {
    let mut data = vec![0u8; 8];
    data[..2].copy_from_slice(&reason_code.to_le_bytes());
    data[2..8].copy_from_slice(&mac);
    data
}

pub fn cmd_add_key_data(
    algo: u32,
    index: u32,
    key_data: &[u8],
    mac: [u8; 6],
    seq: &[u8],
) -> Vec<u8> {
    let mut data = vec![0u8; 68];
    data[0..4].copy_from_slice(&algo.to_le_bytes());
    data[4..8].copy_from_slice(&index.to_le_bytes());
    let key_len = key_data.len().min(32);
    data[8..8 + key_len].copy_from_slice(&key_data[..key_len]);
    data[40..44].copy_from_slice(&(key_len as u32).to_le_bytes());
    data[44..50].copy_from_slice(&mac);
    let seq_len = seq.len().min(10);
    data[50..50 + seq_len].copy_from_slice(&seq[..seq_len]);
    data[60..64].copy_from_slice(&(seq_len as u32).to_le_bytes());
    // del=0, set_cur=0, padding=0
    data
}

pub fn cmd_set_default_key_data(index: u32) -> Vec<u8> {
    let mut data = vec![0u8; 68];
    data[4..8].copy_from_slice(&index.to_le_bytes());
    data[65] = 1; // set_cur
    data
}

pub fn cmd_sta_set_authorized_data(bssid: [u8; 6], authorized: bool) -> Vec<u8> {
    let mut data = vec![0u8; 8];
    data[..6].copy_from_slice(&bssid);
    data[6] = u8::from(authorized);
    data
}

pub fn cmd_ap_config_data(ssid: &[u8], channel: u8) -> Vec<u8> {
    let mut data = vec![0u8; 45];
    let len = ssid.len().min(32);
    data[..len].copy_from_slice(&ssid[..len]);
    data[32] = len as u8;
    data[33] = channel;
    data[34] = 0; // WIFI_AUTH_OPEN
    data[35] = 0; // ssid_hidden
    data[36] = 4; // max_connection
    data[37] = 0; // pairwise_cipher
    data[38] = 0; // pmf_cfg
    data[39] = 0; // sae_pwe_h2e
    data[40..42].copy_from_slice(&100u16.to_le_bytes()); // beacon interval
    data[42..44].copy_from_slice(&0u16.to_le_bytes()); // inactivity timeout
    data[44] = 0; // privacy (open)
    data
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    #[error("truncated frame or event")]
    Truncated,
    #[error("invalid payload header or bounds")]
    InvalidPayloadBounds,
    #[error("invalid command response length")]
    InvalidCommandLength,
    #[error("unexpected event code")]
    UnexpectedEvent,
    #[error("malformed information element")]
    InvalidInformationElement,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_default_key_payload_marks_only_the_selected_group_key_current() {
        let payload = cmd_set_default_key_data(2);
        assert_eq!(payload.len(), 68);
        assert_eq!(u32::from_le_bytes(payload[4..8].try_into().unwrap()), 2);
        assert_eq!(payload[65], 1);
        assert!(
            payload
                .iter()
                .enumerate()
                .all(|(index, &byte)| { index == 4 || index == 5 || index == 65 || byte == 0 })
        );
    }
}
