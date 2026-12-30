//! API 72 UMAC v15 passive scan for one explicitly selected SSID.
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use super::{BootError, ERRORS, INT, MASK, Nic, PAGE, Prepared, RX, buffer};
use crate::{
    Mmio,
    gen3::{
        DmaError, PrepareError, RX_COUNT, Rings, StationBand, Vec,
        alloc::{boxed::Box, sync::Arc},
    },
};

// (channel, UHB profile index) in firmware table order. Both NVM_GET_INFO
// and MCC_UPDATE include channel 14 and slots for 52..144 that we skip.
const CHANNEL_PROFILES: [(u8, usize); 22] = [
    (1, 0),
    (2, 1),
    (3, 2),
    (4, 3),
    (5, 4),
    (6, 5),
    (7, 6),
    (8, 7),
    (9, 8),
    (10, 9),
    (11, 10),
    (12, 11),
    (13, 12),
    (36, 14),
    (40, 15),
    (44, 16),
    (48, 17),
    (149, 42),
    (153, 43),
    (157, 44),
    (161, 45),
    (165, 46),
];
const SCAN_LEN: usize = 1940;
// Command queue zero already contains three bootstrap descriptors.
const SCAN_START: usize = 3;
const SCAN_COMMANDS: [(u8, u8, usize); 4] = [
    (1, 0x98, 4),
    (1, 0xc8, 28),
    (1, 0x0c, 12),
    (1, 0x0d, SCAN_LEN),
];
const COMPLETE: u8 = 0x0f;
const MPDU: u8 = 0xc1;

/// Interrupt-only endpoint. The registered action owns no DMA descriptors.
pub struct ScanInterrupt {
    pub(super) bar: Arc<Mmio>,
    armed: AtomicBool,
    pending: AtomicU32,
    pub(super) failed: AtomicBool,
}

impl ScanInterrupt {
    /// Bind a validated CSR window with interrupt delivery initially disabled.
    pub fn new(bar: Arc<Mmio>) -> Result<Self, BootError> {
        if bar.size() < super::BOOT_BYTES || !bar.as_ptr().cast::<u32>().is_aligned() {
            return Err(BootError::Unavailable);
        }
        Ok(Self {
            bar,
            armed: AtomicBool::new(false),
            pending: AtomicU32::new(0),
            failed: AtomicBool::new(false),
        })
    }

    /// Check a shared line, mask the source and acknowledge its latched RX causes.
    /// The caller publishes a notification only when this returns true.
    pub fn handle(&self) -> bool {
        if !self.armed.load(Ordering::Acquire) {
            return false;
        }
        let cause = u32::from_le(self.bar.read(INT));
        if cause == u32::MAX || cause & (RX | ERRORS) == 0 {
            return false;
        }
        self.bar.write(MASK, 0u32);
        // Preserve the error bits for the bootstrap command owner. An
        // error-only IRQ must not acknowledge a concurrent RX arrival.
        if cause & RX != 0 {
            self.bar.write(INT, RX.to_le());
            self.bar.write(0x010, ((1u32 << 30) | (3 << 16)).to_le());
        }
        let _flush: u32 = self.bar.read(MASK);
        self.armed.store(false, Ordering::Release);
        self.pending
            .fetch_or(cause & (RX | ERRORS), Ordering::Release);
        true
    }

    /// Consume a notification published by the fixed-owner hard action.
    pub fn take_notice(&self) -> bool {
        self.pending.swap(0, Ordering::AcqRel) != 0
    }

    // The running station keeps a fault latched through retirement. The
    // control owner consumes stale causes before booting the next image.
    pub(super) fn station_errors(&self) -> u32 {
        self.pending.load(Ordering::Acquire) & ERRORS
    }

    /// A failed stop permanently prevents DMA reuse on this endpoint.
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// Arm the source and close the race with a concurrent interrupt.
    pub fn rearm_control(&self) -> bool {
        self.arm();
        if self.pending.load(Ordering::Acquire) != 0 {
            self.disarm();
            return true;
        }
        false
    }

    /// Mask the source while the owner advances a control transaction.
    pub fn disarm(&self) {
        self.armed.store(false, Ordering::Release);
        self.bar.write(MASK, 0u32);
        let _: u32 = self.bar.read(MASK);
    }
    /// Enable delivery for a blocking bootstrap wait.
    pub fn arm(&self) {
        self.armed.store(true, Ordering::Release);
        self.bar.write(MASK, (RX | ERRORS).to_le());
    }
}

/// Synchronously observe a verified RX MPDU in two slices, excluding DMA padding.
/// The callback runs in the receive path and must not block or retain the slices.
/// The last arguments are the validated RX channel and strongest chain signal in dBm.
pub type FrameObserver = fn(&[u8], &[u8], u8, Option<i8>);

/// A fixed-owner wait that unregisters and drains its IRQ action on drop.
pub trait ScanWait: Send {
    /// Consume one IRQ event, returning false on timeout or scheduler failure.
    fn poll_wait(&mut self, irq: &ScanInterrupt) -> core::task::Poll<bool>;

    /// Transfer a single-use SAE password for the explicit SAE request only.
    /// Return the number of bytes written (1..=63) and clear the source.
    /// The driver clears the destination on both success and failure.
    #[cfg(any(feature = "sae-auth", test))]
    fn take_sae_password(&mut self, _ssid: &[u8], _destination: &mut [u8; 63]) -> Option<usize> {
        None
    }

    /// Fill the entire buffer with fresh CSPRNG output on every call.
    /// Return false if entropy is unavailable. No fallback is used.
    #[cfg(any(feature = "sae-auth", test))]
    fn fill_sae_random(&mut self, _bytes: &mut [u8; 32]) -> bool {
        false
    }

    /// Read the monotonic clock shared with poll_sae_until.
    #[cfg(any(feature = "sae-auth", test))]
    fn sae_now(&self) -> Option<core::time::Duration> {
        None
    }

    /// Nonblocking monotonic clock for the station owner after the bootstrap
    /// waiter and its interrupt binding are released. Without a clock the
    /// station cannot use a timed Block Ack agreement. When SAE is enabled
    /// this must share the epoch of sae_now.
    fn station_clock(&self) -> Option<fn() -> core::time::Duration> {
        None
    }

    /// Wake on a scan interrupt or at this absolute monotonic deadline.
    /// Return false on cancellation, overall scan timeout or wait failure.
    #[cfg(any(feature = "sae-auth", test))]
    fn poll_sae_until(
        &mut self,
        _irq: &ScanInterrupt,
        _deadline: core::time::Duration,
    ) -> core::task::Poll<bool> {
        core::task::Poll::Ready(false)
    }

    /// Optional sink for target beacons and authenticated local unicast data.
    fn frame_observer(&self) -> Option<FrameObserver> {
        None
    }

    /// Override the default three-beacon sample.
    fn monitor_limit(&self) -> Option<core::num::NonZeroU8> {
        None
    }

    /// Called once after binding the listener, before the first beacon wait.
    /// Waiters may start a separate bounded deadline for this phase.
    fn begin_monitor(&mut self, _target: u8) {}

    /// Non-sensitive data queue completion counters for the one-shot check.
    fn progress(&mut self, _tx: u8, _received: usize, _accepted: usize) {}

    /// Start a bounded OS-provided Ethernet check after a verified handshake.
    fn begin_check(
        &mut self,
        _local: [u8; 6],
        _seed: u64,
    ) -> Option<crate::gen3::alloc::vec::Vec<u8>> {
        None
    }

    /// Deliver an authenticated Ethernet frame to the diagnostic in task context.
    fn check_frame(
        &mut self,
        _frame: crate::gen3::alloc::vec::Vec<u8>,
    ) -> Option<crate::gen3::alloc::vec::Vec<u8>> {
        None
    }

    /// True after the OS observed the expected peer exchange.
    fn verified(&self) -> bool {
        false
    }
}

/// Mutually exclusive actions after the passive scan.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ScanMode {
    /// Check the target without submitting any management frames.
    Passive,
    /// Try association on an allowed channel.
    Associate,
    /// Transfer the authenticated link to a long-lived owner.
    Station,
    /// Perform SAE authentication with the selected BSS, then stop before
    /// association. Supply the password and CSPRNG via ScanWait, never a PMK.
    #[cfg(any(feature = "sae-auth", test))]
    Sae,
    /// Continue an SAE exchange through association and EAPOL M3 validation.
    /// Stop before M4 and key installation. No data port is opened.
    #[cfg(any(feature = "sae-auth", test))]
    SaeAssociate,
    /// Submit M4 and install transient software keys without publishing a link.
    #[cfg(any(feature = "sae-auth", test))]
    SaeKeys,
    /// Run the OS's isolated Ethernet check after the SAE M4 acknowledgment.
    #[cfg(any(feature = "sae-auth", test))]
    SaeLan,
    /// Keep an authenticated SAE link running under the network queue owner.
    #[cfg(any(feature = "sae-auth", test))]
    SaeStation,
    /// Bind a receive-only listener and sample the selected AP's beacons.
    Monitor,
}

impl ScanMode {
    /// Whether this request needs SAE entropy and a separate password.
    pub fn is_sae(self) -> bool {
        match self {
            #[cfg(any(feature = "sae-auth", test))]
            Self::Sae | Self::SaeAssociate | Self::SaeKeys | Self::SaeLan | Self::SaeStation => {
                true
            }
            Self::Passive | Self::Associate | Self::Station | Self::Monitor => false,
        }
    }

    /// Whether the caller must take ownership of a running station.
    pub fn persistent(self) -> bool {
        #[cfg(any(feature = "sae-auth", test))]
        if self == Self::SaeStation {
            return true;
        }
        self == Self::Station
    }

    fn active(self) -> bool {
        self.is_sae() || matches!(self, Self::Associate | Self::Station)
    }
}

/// Single-use secret input supplied by the OS for the selected SSID.
pub struct Credentials {
    pmk: zeroize::Zeroizing<[u8; 32]>,
    nonce: zeroize::Zeroizing<[u8; 32]>,
}

impl Credentials {
    /// Use an independently generated, fresh nonce for each association.
    pub fn new(pmk: [u8; 32], nonce: [u8; 32]) -> Self {
        Self {
            pmk: zeroize::Zeroizing::new(pmk),
            nonce: zeroize::Zeroizing::new(nonce),
        }
    }
}

/// Resources for a single interrupt-driven scan.
pub struct ScanRequest<'a> {
    /// Optional station credentials. Without them stop at the first EAPOL message.
    pub credentials: Option<Credentials>,
    /// Action selected by the caller.
    pub mode: ScanMode,
    /// Exact SSID to match.
    pub ssid: &'a [u8],
    /// Interrupt endpoint for this device.
    pub irq: Arc<ScanInterrupt>,
    /// One-shot binding owned for the duration of this request.
    pub waiter: Box<dyn ScanWait>,
}

mod station;
pub(in crate::gen3) use station::Management;
pub(super) use station::device_address;

/// Compatibility of the selected target with SAE and required PMF.
/// This describes advertised parameters only, never authentication success.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SaeCompatibility {
    /// No target selected or the optional check is disabled.
    #[default]
    Unchecked,
    /// Missing, malformed or unsupported security parameters.
    Incompatible,
    /// SAE using hunting and pecking.
    HuntingAndPecking,
    /// SAE using hash-to-element.
    HashToElement,
}

/// Result of a completed passive scan. No neighboring network identifiers
/// are retained. The target must match a valid beacon or probe response.
#[derive(Debug, Default)]
pub struct ScanReport {
    /// Target beacons observed after entering listener mode, excluding scan results.
    pub monitor_beacons: Option<u8>,
    /// True only when the listener reached the requested sample count.
    pub monitor_complete: bool,
    /// All RX completions recycled while listening, including non-beacon notifications.
    pub monitor_recycled: usize,
    /// Time between the first and last accepted AP timestamps, in microseconds.
    /// Absent until at least two distinct timestamps have been observed.
    pub monitor_span_us: Option<u64>,
    /// Range of the strongest valid chain reading per target beacon, in dBm.
    pub monitor_signal_dbm: Option<(i8, i8)>,
    /// Largest difference between successive accepted AP timestamps, in microseconds.
    pub monitor_max_gap_us: Option<u64>,
    /// A first EAPOL-Key message arrived after association, before any key installation.
    pub received_m1: bool,
    /// Authenticated M3 and received a positive transmit status for M4.
    pub handshake: bool,
    /// Firmware-allocated management queue, if requested.
    pub queue: Option<u16>,
    /// Association ID from the target AP, before key exchange.
    pub aid: Option<u16>,
    /// Firmware accepted a local, unassociated station bound to the target channel.
    pub bound: bool,
    /// Target offers PSK and CCMP-128 without requiring management frame protection.
    pub psk_ccmp: bool,
    /// SAE preflight for this BSS, independent of WPA2 eligibility.
    pub sae: SaeCompatibility,
    /// The selected peer confirmed SAE and the local confirm was acknowledged.
    /// Neither association nor a data key has been established by this check.
    pub sae_authenticated: bool,
    /// The SAE supplicant submitted its response to the AP's first EAPOL key.
    pub sae_m2_submitted: bool,
    /// The SAE supplicant verified M3. This does not imply M4 or data readiness.
    pub sae_m3_verified: bool,
    /// All data and management keys were installed for this diagnostic only.
    pub sae_keys_installed: bool,
    /// Authenticated IPv4 or ARP frames seen before diagnostic teardown.
    pub sae_data_frames: u32,
    /// Group key updates with a successfully submitted protected reply.
    pub sae_rekeys: u32,
    /// None until the first LAN packet is submitted, then the OS check result.
    pub sae_lan_verified: Option<bool>,
    /// Target's advertised single-stream RX MCS 0..7 bitmap, only when
    /// both HT Capabilities and a matching HT Operation were observed.
    /// This does not imply that the station negotiated HT.
    pub ht20_rx_mcs: Option<u8>,
    /// The selected BSS advertised WMM parameters for all four access categories.
    pub wmm_parameters: bool,
    /// Single-stream MCS intersection after association and channel checks.
    /// This reports eligibility only, not an active HT transmission mode.
    pub ht20_common_mcs: Option<u8>,
    /// Number of hardware RX notifications consumed.
    pub interrupts: usize,
    /// Number of NVM-enabled channels requested.
    pub channels: u8,
    /// Number of intact beacon and probe response frames examined.
    pub frames: usize,
    /// Selected channel. Persistent stations prefer the strongest eligible
    /// observation. Diagnostics retain the first match.
    pub channel: Option<u8>,
    /// Strongest valid RX chain on the selected scan frame, in dBm.
    pub target_signal_dbm: Option<i8>,
}

pub(super) struct Plan {
    tx: u32,
    rx: u32,
    valid: u32,
    active: u32,
    ht20: u32,
}

impl Plan {
    const WIDTH_20: u16 = 1 << 8;

    fn select_band(&mut self, mode: ScanMode, band: StationBand) {
        if !mode.active() || band == StationBand::Auto {
            return;
        }
        for (bit, &(channel, _)) in CHANNEL_PROFILES.iter().enumerate() {
            if !matches!(
                (band, channel),
                (StationBand::Ghz2_4, 1..=13) | (StationBand::Ghz5, 36..=165)
            ) {
                self.valid &= !(1 << bit);
            }
        }
    }

    fn permits_tx(channel: u8, flags: u16) -> bool {
        // iwl-nvm-parse.c: NVM_CHANNEL_* (API 72). A passive scan
        // result alone never authorizes an association.
        const VALID: u16 = 1;
        const IBSS: u16 = 1 << 1;
        const ACTIVE: u16 = 1 << 3;
        const RADAR: u16 = 1 << 4;
        const INDOOR_ONLY: u16 = 1 << 5;
        let required = VALID | ACTIVE;
        if flags & (required | RADAR) != required {
            return false;
        }
        match channel {
            1..=13 => true,
            // No indoor attestation or DFS support. Require both bits
            // used by iwlwifi to clear NO_IR, and explicit 20 MHz support.
            36 | 40 | 44 | 48 | 149 | 153 | 157 | 161 | 165 => {
                flags & (IBSS | Self::WIDTH_20 | INDOOR_ONLY) == IBSS | Self::WIDTH_20
            }
            _ => false,
        }
    }

    fn can_associate(&self, channel: u8) -> bool {
        Self::contains(self.active & self.valid, channel)
    }

    fn allows_ht20(&self, channel: u8) -> bool {
        Self::contains(self.active & self.valid & self.ht20, channel)
    }

    fn contains(mask: u32, channel: u8) -> bool {
        CHANNEL_PROFILES
            .iter()
            .enumerate()
            .any(|(bit, &(c, _))| c == channel && mask & (1 << bit) != 0)
    }

    // NVM_GET_INFO v4, with the UHB channel ordering from iwl-nvm-parse.c.
    pub(super) fn from_nvm(data: &[u8], profiles: u32) -> Self {
        let mut valid = 0;
        let mut active = 0;
        let mut ht20 = 0;
        const BAND_2_4: u8 = 1;
        const BAND_5: u8 = 1 << 1;
        const HT: u8 = 1 << 2;
        let sku = data[8];
        // Legacy TX requires antenna A. HT can also use B when both are available.
        let chains = data[12] & 1 != 0 && data[16] & 3 != 0;
        for (bit, &(channel, profile)) in CHANNEL_PROFILES.iter().enumerate() {
            if profile >= profiles as usize {
                break;
            }
            let band = if channel <= 13 { BAND_2_4 } else { BAND_5 };
            if sku & band == 0 {
                continue;
            }
            let offset = profile * 4;
            let flags = u16::from_le_bytes([data[28 + offset], data[29 + offset]]);
            if flags & 1 != 0 {
                valid |= 1 << bit;
                if chains && Self::permits_tx(channel, flags) {
                    active |= 1 << bit;
                    if sku & HT != 0 && flags & Self::WIDTH_20 != 0 {
                        ht20 |= 1 << bit;
                    }
                }
            }
        }
        Self {
            tx: u32::from(data[12] & 3),
            rx: u32::from(data[16] & 3),
            valid,
            active,
            ht20,
        }
    }

    // MCC_UPDATE with GET_CURRENT returns a variable-length channel table.
    // Only retain channels enabled by both the device and the current domain.
    fn restrict(&mut self, data: &[u8]) -> Result<(), BootError> {
        let word = |at| {
            data.get(at..at + 4)
                .and_then(|b| b.try_into().ok())
                .map(u32::from_le_bytes)
        };
        let status = word(0).unwrap_or(u32::MAX);
        let count = word(16).unwrap_or(0) as usize;
        if status > 1 || !(1..=110).contains(&count) || data.len() != 20 + 4 * count {
            return Err(BootError::Regulatory {
                status,
                length: data.len(),
            });
        }
        for (bit, &(channel, profile)) in CHANNEL_PROFILES.iter().enumerate() {
            let offset = 20 + 4 * profile;
            let flags = word(offset).unwrap_or(0) as u16;
            if flags & Self::WIDTH_20 == 0 {
                self.ht20 &= !(1 << bit);
            }
            if !Self::permits_tx(channel, flags) {
                self.active &= !(1 << bit);
            }
            if flags & 1 == 0 {
                self.valid &= !(1 << bit);
            }
        }
        if self.valid == 0 {
            return Err(BootError::ScanConfig);
        }
        Ok(())
    }

    fn includes(&self, channel: u8) -> bool {
        Self::contains(self.valid, channel)
    }

    fn request(&self, dst: &mut [u8]) {
        // iwl_scan_req_umac_v15: UID 0, high scan priority, PASS_ALL and
        // FORCE_PASSIVE. Leave directed SSIDs and probe templates empty.
        dst[4] = 6;
        dst[8..10].copy_from_slice(&0x0802u16.to_le_bytes());
        dst[12..17].copy_from_slice(&[10, 10, 2, 8, 10]);
        dst[18..20].copy_from_slice(&300u16.to_le_bytes());
        dst[36] = 6;
        dst[40..42].fill(110);
        dst[45] = self.valid.count_ones() as u8;
        dst[46..48].copy_from_slice(&[10, 2]);
        for (slot, channel) in CHANNEL_PROFILES
            .into_iter()
            .enumerate()
            .filter_map(|(bit, (channel, _))| (self.valid & (1 << bit) != 0).then_some(channel))
            .enumerate()
        {
            let pos = 48 + 8 * slot;
            dst[pos + 4..pos + 7].copy_from_slice(&[channel, u8::from(channel < 14), 1]);
        }
        dst[586] = 1; // one iteration, no periodic scan
    }
}

impl Prepared {
    pub(super) async fn scan(
        &mut self,
        nic: &Nic<'_>,
        cursor: &mut usize,
        mut plan: Plan,
        mut request: ScanRequest<'_>,
    ) -> Result<ScanReport, BootError> {
        plan.select_band(request.mode, self.station_band);
        if (request.mode.is_sae() && request.credentials.is_some())
            || request.ssid.is_empty()
            || request.ssid.len() > 32
            || plan.valid == 0
            || plan.tx == 0
            || plan.rx == 0
        {
            return Err(BootError::ScanConfig);
        }
        let payload = buffer(&self.dma, PAGE, dma_api::DmaDirection::ToDevice)?;

        // TY/GF API 72 does not advertise DQA_SUPPORT (capability 12).
        // Sending DQA_ENABLE_CMD to this firmware causes a software error.
        // Defer PHY creation until the scan selects an operating channel.
        // MCC_SOURCE_GET_CURRENT queries the firmware without forcing a country.
        self.scan_commands = Some(payload);
        for (i, (group, cmd, len)) in SCAN_COMMANDS.into_iter().enumerate() {
            let index = SCAN_START + i;
            let start = i * 64;
            self.descriptor(index, start, len)?;
            let payload = self.scan_commands.as_mut().ok_or(BootError::ScanConfig)?;
            let mut slot = [0u8; 64];
            slot[..4].copy_from_slice(&[cmd, group, index as u8, 0]);
            slot[4..6].copy_from_slice(&(len as u16).to_le_bytes());
            match (group, cmd) {
                (1, 0x98) => slot[8..12].copy_from_slice(&plan.tx.to_le_bytes()),
                (1, 0xc8) => slot[8..11].copy_from_slice(b"ZZ\x10"),
                (1, 0x0c) => {
                    slot[12..16].copy_from_slice(&plan.tx.to_le_bytes());
                    slot[16..20].copy_from_slice(&plan.rx.to_le_bytes());
                }
                _ => {}
            }
            for (offset, byte) in slot.into_iter().enumerate() {
                payload.set_cpu(start + offset, byte);
            }
            if cmd == 0x0d {
                let mut request = [0; SCAN_LEN];
                plan.request(&mut request);
                for (offset, byte) in request.into_iter().enumerate() {
                    payload.set_cpu(start + 8 + offset, byte);
                }
            }
            payload.prepare_for_device(start..start + 8 + len);
            nic.send(index)?;
            self.rings.wait_for(
                nic,
                cursor,
                u16::from_be_bytes([group, cmd]),
                Some(index as u16),
                |data| {
                    if cmd == 0xc8 {
                        plan.restrict(data)
                    } else {
                        Ok(())
                    }
                },
            )?;
        }
        let result = self
            .rings
            .scan_result(nic, cursor, &plan, &mut request)
            .await;
        nic.write(MASK, 0);
        request.irq.armed.store(false, Ordering::Release);

        let (mut report, candidate) = result?;
        if let Some(mut station) = candidate {
            report.psk_ccmp = station.psk_ccmp;
            if station.psk_ccmp || request.mode.is_sae() || request.mode == ScanMode::Monitor {
                let addr = self.bind_station(nic, cursor, &plan, &station, request.mode)?;
                if request.mode == ScanMode::Monitor {
                    let outcome = self
                        .rings
                        .monitor(nic, cursor, &mut request, &station, plan.rx, &mut report)
                        .await;
                    nic.write(MASK, 0);
                    request.irq.armed.store(false, Ordering::Release);
                    outcome?;
                } else if request.mode.active() {
                    let queue = self.allocate_management(
                        nic,
                        cursor,
                        &station,
                        &plan,
                        request.mode == ScanMode::Station,
                    )?;
                    report.queue = Some(queue);
                    #[cfg(any(feature = "sae-auth", test))]
                    if request.mode.is_sae() {
                        let result = self
                            .authenticate_sae(nic, cursor, &mut request, &mut station, addr)
                            .await;
                        nic.write(MASK, 0);
                        request.irq.armed.store(false, Ordering::Release);
                        if let Some(join) = result? {
                            report.aid = Some(join.aid);
                            report.received_m1 = join.m2_submitted;
                            report.sae_m2_submitted = join.m2_submitted;
                            report.sae_m3_verified = join.m3_verified;
                            report.sae_keys_installed = join.installed;
                            report.sae_data_frames = join.data_frames;
                            report.sae_rekeys = join.rekeys;
                            report.sae_lan_verified = join.lan_verified;
                            report.handshake = join.installed && join.acknowledged;
                        }
                        report.sae_authenticated = true;
                        report.bound = true;
                        return Ok(report);
                    }
                    let outcome = self
                        .associate(nic, cursor, &mut request, &mut station, addr)
                        .await;
                    nic.write(MASK, 0);
                    request.irq.armed.store(false, Ordering::Release);
                    let (aid, m1, completed) = outcome?;
                    report.handshake = completed;
                    report.aid = Some(aid);
                    report.ht20_common_mcs = station.common_ht20_mcs(&plan);
                    report.received_m1 = m1;
                }
                report.bound = true;
            }
        }
        Ok(report)
    }

    // Gen3 wide commands carry the first 20 bytes in TB0 and use TB1 for the
    // remaining bytes. Every slot and payload stays pinned until DMA shutdown.
    fn descriptor(&mut self, index: usize, start: usize, len: usize) -> Result<(), BootError> {
        let payload = self.scan_commands.as_ref().ok_or(BootError::ScanConfig)?;
        if start + 8 + len > payload.len() {
            return Err(BootError::ScanConfig);
        }
        let address = payload.dma_addr().as_u64() + start as u64;
        let ring = &mut self.rings.commands;
        let range = index * 256..(index + 1) * 256;
        ring.complete_for_cpu(range.clone());
        let mut tfd = [0u8; 22];
        let first = (len + 8).min(20);
        let rest = len + 8 - first;
        tfd[0] = if rest == 0 { 1 } else { 2 };
        tfd[2..4].copy_from_slice(&(first as u16).to_le_bytes());
        tfd[4..12].copy_from_slice(&address.to_le_bytes());
        if rest != 0 {
            tfd[12..14].copy_from_slice(&(rest as u16).to_le_bytes());
            tfd[14..22].copy_from_slice(&(address + first as u64).to_le_bytes());
        }
        for (offset, byte) in tfd.into_iter().enumerate() {
            ring.set_cpu(index * 256 + offset, byte);
        }

        ring.prepare_for_device(range);
        Ok(())
    }
}

impl Rings {
    // No TX queue and no data delivery. Only count distinct target beacon
    // timestamps received after the listener binding command completed.
    async fn monitor(
        &mut self,
        nic: &Nic<'_>,
        cursor: &mut usize,
        request: &mut ScanRequest<'_>,
        ap: &station::Candidate,
        rx_chains: u32,
        report: &mut ScanReport,
    ) -> Result<(), BootError> {
        let observer = request.waiter.frame_observer();
        let limit = request
            .waiter
            .monitor_limit()
            .map_or(3, core::num::NonZeroU8::get);
        let mut last = None;
        report.monitor_beacons = Some(0);
        // Bootstrap has not published any pages beyond the initial allocation.
        // Recycle only packets consumed by this listener, never the scan prefix.
        let mut write = self.receive.len();
        request.waiter.begin_monitor(limit);
        for _ in 0..RX_COUNT {
            if !core::future::poll_fn(|_| request.waiter.poll_wait(&request.irq)).await {
                break;
            }
            let cause = nic.read(INT)?;
            if cause & ERRORS != 0 {
                return Err(BootError::Fault {
                    command: 0x12b,
                    interrupt: cause,
                    index: *cursor,
                });
            }
            let head = self.head();
            if (head + RX_COUNT - *cursor) % RX_COUNT > self.receive.len() {
                return Err(BootError::Notification(head));
            }
            while *cursor != head {
                let sample = self.packet(*cursor, |group, cmd, _, data| {
                    if group > 1 || cmd != MPDU {
                        return None;
                    }
                    let signal = signal_dbm(data, rx_chains);
                    target_beacon(data, ap, request.ssid, observer, signal)
                        .map(|ts| Ok((ts, signal)))
                })?;
                self.refill(nic.bar, cursor, &mut write)?;
                report.monitor_recycled += 1;
                if let Some((timestamp, signal)) = sample
                    && report.record_beacon(&mut last, timestamp, signal) == limit
                {
                    report.monitor_complete = true;
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    async fn scan_result(
        &mut self,
        nic: &Nic<'_>,
        cursor: &mut usize,
        plan: &Plan,
        request: &mut ScanRequest<'_>,
    ) -> Result<(ScanReport, Option<station::Candidate>), BootError> {
        let mut selection = ScanSelection::default();
        selection.report.channels = plan.valid.count_ones() as u8;
        for _ in 0..self.receive.len() {
            if !core::future::poll_fn(|_| request.waiter.poll_wait(&request.irq)).await {
                nic.write(MASK, 0);
                return Err(BootError::Interrupt {
                    count: selection.report.interrupts,
                    cause: nic.read(INT)?,
                });
            }
            selection.report.interrupts += 1;
            let cause = nic.read(INT)?;
            if cause & ERRORS != 0 {
                return Err(BootError::Startup {
                    interrupt: cause,
                    iml: nic.read(0x12c)?,
                });
            }
            let head = self.head();
            if head < *cursor || head > self.receive.len() {
                return Err(BootError::Notification(head));
            }
            while *cursor < head {
                let index = *cursor;
                *cursor += 1;
                let complete = self.packet(index, |group, cmd, _, data| {
                    if group > 1 {
                        return None;
                    }
                    match cmd {
                        MPDU => selection
                            .try_observe(data, plan, request.ssid, request.mode)
                            .err()
                            .map(Err),
                        COMPLETE if data.len() == 16 && data[..4] == [0; 4] => {
                            Some(if data[6] == 1 {
                                Ok(())
                            } else {
                                Err(BootError::ScanStatus(data[6]))
                            })
                        }
                        _ => None,
                    }
                })?;
                if complete.is_some() {
                    return selection.finish(request.mode);
                }
            }
        }
        Err(BootError::Command {
            command: COMPLETE.into(),
            index: *cursor,
        })
    }
}

fn target_beacon(
    data: &[u8],
    ap: &station::Candidate,
    ssid: &[u8],
    observer: Option<FrameObserver>,
    signal: Option<i8>,
) -> Option<u64> {
    let (desc, frame, pad) = rx_mpdu(data)?;
    if desc[12] & 3 != 3
        || desc[42] != ap.channel
        || frame.get(..2)? != [0x80, 0]
        || frame.get(4..10)? != [0xff; 6]
        || frame.get(16..22)? != ap.bssid
    {
        return None;
    }
    station::Candidate::parse(frame, pad, ssid, ap.channel)?;
    if let Some(observe) = observer {
        observe(&frame[..24], &frame[24 + pad..], ap.channel, signal);
    }
    Some(u64::from_le_bytes(
        frame.get(24 + pad..32 + pad)?.try_into().ok()?,
    ))
}

// RX_MPDU v3 counts the two optional DMA padding bytes in mpdu_len.
// Keep the reported extent intact. Each consumer skips the padding at
// the appropriate header or IV boundary, never reading transport tails.
fn rx_mpdu(data: &[u8]) -> Option<(&[u8], &[u8], usize)> {
    let (desc, body) = data.split_at_checked(64)?;
    let len = usize::from(u16::from_le_bytes([desc[0], desc[1]]));
    let pad = if desc[3] & 0x20 == 0 { 0 } else { 2 };
    Some((desc, body.get(..len)?, pad))
}

// API 72 RX_MPDU v3 stores the chain energies before the channel byte.
fn signal_dbm(data: &[u8], rx_chains: u32) -> Option<i8> {
    let energy = data
        .get(40..42)?
        .iter()
        .copied()
        .enumerate()
        .filter_map(|(chain, energy)| {
            (rx_chains & (1 << chain) != 0 && (1..=127).contains(&energy)).then_some(energy)
        })
        .min()?;
    Some(-(energy as i8))
}

impl ScanReport {
    fn record_beacon(&mut self, last: &mut Option<u64>, timestamp: u64, signal: Option<i8>) -> u8 {
        let count = self.monitor_beacons.get_or_insert(0);
        if let Some(previous) = *last {
            if timestamp <= previous {
                return *count;
            }
            let gap = timestamp - previous;
            // Strictly increasing timestamps bound the sum by the last timestamp.
            *self.monitor_span_us.get_or_insert(0) += gap;
            self.monitor_max_gap_us = Some(self.monitor_max_gap_us.unwrap_or(0).max(gap));
        }
        *last = Some(timestamp);
        if let Some(dbm) = signal {
            let (low, high) = self.monitor_signal_dbm.get_or_insert((dbm, dbm));
            *low = (*low).min(dbm);
            *high = (*high).max(dbm);
        }
        *count += 1;
        *count
    }
}

struct Observation {
    ap: station::Candidate,
    signal: Option<i8>,
}

impl Observation {
    fn same_bss(&self, other: &Self) -> bool {
        self.ap.channel == other.ap.channel && self.ap.bssid == other.ap.bssid
    }

    fn rank(&self) -> (bool, Option<i8>) {
        (self.ap.dtim.is_some(), self.signal)
    }
}

#[derive(Default)]
struct ScanSelection {
    report: ScanReport,
    candidate: Option<Observation>,
    alternates: Vec<Observation>,
}

impl ScanSelection {
    fn finish(self, mode: ScanMode) -> Result<(ScanReport, Option<station::Candidate>), BootError> {
        // A persistent request cannot hand off a station without a peer.
        // Report the miss before binding or starting authentication.
        if mode.persistent() && self.candidate.is_none() {
            return Err(BootError::NoCandidate {
                frames: self.report.frames,
            });
        }
        Ok((self.report, self.candidate.map(|entry| entry.ap)))
    }

    #[cfg(test)]
    fn observe(
        &mut self,
        data: &[u8],
        plan: &Plan,
        ssid: &[u8],
        mode: ScanMode,
    ) -> Option<&station::Candidate> {
        self.try_observe(data, plan, ssid, mode).unwrap()
    }

    fn try_observe(
        &mut self,
        data: &[u8],
        plan: &Plan,
        ssid: &[u8],
        mode: ScanMode,
    ) -> Result<Option<&station::Candidate>, BootError> {
        let Some(observation) = self.observe_frame(data, plan, ssid, mode) else {
            return Ok(None);
        };
        let Some(selected) = Self::select(&mut self.candidate, &mut self.alternates, observation)?
        else {
            return Ok(None);
        };
        let report = &mut self.report;
        let candidate = &selected.ap;
        report.channel = Some(candidate.channel);
        report.target_signal_dbm = selected.signal;
        report.sae = candidate.sae;
        report.ht20_rx_mcs = candidate.ht20_rx_mcs();
        report.wmm_parameters = candidate.wmm_parameters();
        Ok(Some(candidate))
    }

    fn observe_frame(
        &mut self,
        data: &[u8],
        plan: &Plan,
        ssid: &[u8],
        mode: ScanMode,
    ) -> Option<Observation> {
        // RX_MPDU v3, followed by an 802.11 management header and fixed fields.
        let (desc, frame, pad) = rx_mpdu(data)?;
        let channel = desc[42];
        if desc[12] & 3 != 3 || !plan.includes(channel) {
            return None;
        }
        if frame.len() < 36 + pad || !matches!(frame[0], 0x80 | 0x50) {
            return None;
        }
        self.report.frames += 1;
        if self.candidate.is_some() && !mode.persistent() {
            return None;
        }
        let mut candidate = station::Candidate::parse(frame, pad, ssid, channel)?;
        // A passive-only or incompatible AP must not hide an eligible
        // BSS with the same SSID encountered later in the scan.
        if mode.active() && (!plan.can_associate(channel) || !candidate.joinable_for(mode)) {
            return None;
        }
        candidate.gp2 = u32::from_le_bytes(desc[44..48].try_into().ok()?);
        Some(Observation {
            ap: candidate,
            signal: signal_dbm(desc, plan.rx),
        })
    }

    fn select<'a>(
        winner: &'a mut Option<Observation>,
        alternates: &mut Vec<Observation>,
        incoming: Observation,
    ) -> Result<Option<&'a Observation>, BootError> {
        let Some(current) = winner else {
            return Ok(Some(winner.insert(incoming)));
        };
        if current.same_bss(&incoming) {
            if incoming.rank() <= current.rank() {
                return Ok(None);
            }
            // A timed beacon can lower the winning signal. Reconsider peers
            // that previously lost to an untimed probe from this BSS.
            *current = incoming;
            for peer in alternates {
                if peer.signal > current.signal {
                    core::mem::swap(current, peer);
                }
            }
        } else {
            let peer = match alternates.iter_mut().find(|peer| peer.same_bss(&incoming)) {
                Some(peer) if incoming.rank() <= peer.rank() => return Ok(None),
                Some(peer) => {
                    *peer = incoming;
                    peer
                }
                None => {
                    // Only a new eligible BSS needs storage. Reserve before
                    // changing the winner so allocation failure is atomic.
                    alternates
                        .try_reserve(1)
                        .map_err(|_| PrepareError::Dma(DmaError::NoMemory))?;
                    alternates.push_mut(incoming)
                }
            };
            if peer.signal <= current.signal {
                return Ok(None);
            }
            core::mem::swap(current, peer);
        }
        Ok(Some(current))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passive_request_uses_only_enabled_profiles_and_no_probe_template() {
        let mut nvm = [0u8; 468];
        nvm[8] = 3; // Both bands, no HT.
        for index in [5, 13, 14, 15] {
            nvm[28 + index * 4] = 1;
        }
        let mut plan = Plan::from_nvm(&nvm, 15);
        let mut region = [0u8; 20 + 16 * 4];
        region[16] = 16;
        for index in [1, 5, 14, 15] {
            region[20 + index * 4] = 1;
        }
        assert!(plan.restrict(&region[..region.len() - 1]).is_err());
        region[0] = 2;
        assert!(plan.restrict(&region).is_err());
        region[0] = 1;
        plan.restrict(&region).unwrap();
        let mut request = [0u8; SCAN_LEN];
        plan.request(&mut request);
        assert_ne!(request[9] & 8, 0);
        assert_eq!(request[45], 2);
        assert_eq!(&request[52..56], &[6, 1, 1, 0]);
        assert_eq!(&request[60..64], &[36, 0, 1, 0]);
        assert_eq!(request[586], 1);
        assert!(request[596..].iter().all(|byte| *byte == 0));
        for (band, expected) in [(StationBand::Ghz2_4, 6), (StationBand::Ghz5, 36)] {
            let mut limited = Plan::from_nvm(&nvm, 15);
            limited.select_band(ScanMode::Station, band);
            limited.restrict(&region).unwrap();
            let mut request = [0u8; SCAN_LEN];
            limited.request(&mut request);
            assert_eq!(request[45], 1);
            assert_eq!(request[52], expected);
            // A passive-only channel never gains transmit permission.
            assert!(!limited.can_associate(expected));
        }
        region[20 + 5 * 4] = 0;
        let mut lower = Plan::from_nvm(&nvm, 15);
        lower.select_band(ScanMode::Station, StationBand::Ghz2_4);
        assert!(lower.restrict(&region).is_err());
        plan.select_band(ScanMode::Passive, StationBand::Ghz2_4);
        plan.restrict(&region).unwrap();
        assert!(!plan.includes(6));
        assert!(plan.includes(36));
        region[20 + 14 * 4] = 0;
        assert!(plan.restrict(&region).is_err());
    }

    #[test]
    fn station_requires_band_and_chains_even_without_ht20() {
        for (slot, channel, band) in [(5, 6, 1), (14, 36, 2)] {
            let mut nvm = [0u8; 468];
            let mut region = [0u8; 20 + 15 * 4];
            region[16] = 15;
            nvm[28 + slot * 4] = 0x0b;
            region[20 + slot * 4] = 0x0b;
            for (sku, tx, rx, device, domain, association, ht20) in [
                (4 | band, 1, 2, 1, 1, true, true),
                (band, 1, 2, 1, 1, true, false),
                (4 | (3 ^ band), 1, 2, 1, 1, false, false),
                (4 | band, 2, 2, 1, 1, false, false),
                (4 | band, 1, 0, 1, 1, false, false),
                (4 | band, 1, 2, 0, 1, channel == 6, false),
                (4 | band, 1, 2, 1, 0, channel == 6, false),
            ] {
                nvm[8] = sku;
                nvm[12] = tx;
                nvm[16] = rx;
                nvm[29 + slot * 4] = device;
                region[21 + slot * 4] = domain;
                let mut plan = Plan::from_nvm(&nvm, 15);
                let result = plan.restrict(&region);
                assert_eq!(plan.can_associate(channel), association);
                assert_eq!(plan.allows_ht20(channel), ht20);
                assert_eq!(plan.includes(channel), sku & band != 0);
                assert_eq!(result.is_ok(), plan.includes(channel));
            }
        }
    }

    #[test]
    fn upper_band_station_requires_permission_from_both_channel_tables() {
        const ALLOWED: u16 = 0x10b;
        // Slot 13 is channel 14. Slots 18..42 cover 52 through 144.
        for (slot, channel) in [
            (14, 36),
            (15, 40),
            (16, 44),
            (17, 48),
            (42, 149),
            (43, 153),
            (44, 157),
            (45, 161),
            (46, 165),
        ] {
            let mut nvm = [0u8; 468];
            nvm[8] = 6;
            nvm[12] = 1;
            nvm[16] = 1;
            let mut region = [0u8; 20 + 47 * 4];
            region[16] = 47;
            for flags in [ALLOWED, 0x109, 0x103, 0x10a, 0x11b, 0x12b, 0xb] {
                for (device, domain) in [(flags, ALLOWED), (ALLOWED, flags)] {
                    let index = slot * 4;
                    nvm[28 + index..30 + index].copy_from_slice(&device.to_le_bytes());
                    region[20 + index..22 + index].copy_from_slice(&domain.to_le_bytes());
                    let mut plan = Plan::from_nvm(&nvm, 47);
                    let result = plan.restrict(&region);
                    if flags & 1 != 0 {
                        result.unwrap();
                        let mut request = [0u8; SCAN_LEN];
                        plan.request(&mut request);
                        assert_eq!(request[45], 1);
                        assert_eq!(&request[52..56], &[channel, 0, 1, 0]);
                    } else {
                        assert!(matches!(result, Err(BootError::ScanConfig)));
                    }
                    assert_eq!(plan.can_associate(channel), flags == ALLOWED);
                    assert_eq!(plan.allows_ht20(channel), flags == ALLOWED);
                }
            }
        }
    }

    #[test]
    fn match_requires_intact_management_frame_and_exact_ssid_on_selected_channel() {
        let plan = Plan {
            tx: 3,
            rx: 3,
            valid: 1 << 5,
            active: 0,
            ht20: 0,
        };
        let mut selection = ScanSelection::default();
        let mut packet = [0u8; 112];
        packet[..2].copy_from_slice(&45u16.to_le_bytes());
        packet[42] = 6;
        packet[64] = 0x80;
        packet[74] = 2;
        packet[80] = 2;
        packet[96] = 100;
        packet[100..109].copy_from_slice(&[1, 1, 2, 0, 4, b't', b'e', b's', b't']);
        selection.observe(&packet, &plan, b"test", ScanMode::Passive);
        packet[12] = 3;
        packet[42] = 1;
        selection.observe(&packet, &plan, b"test", ScanMode::Passive);
        assert_eq!(selection.report.frames, 0);
        packet[42] = 6;
        selection.observe(&packet, &plan, b"tes", ScanMode::Passive);
        packet[104] = 5;
        selection.observe(&packet, &plan, b"test", ScanMode::Passive);
        assert_eq!(selection.report.channel, None);
        let mut station = ScanSelection::default();
        station.observe(&packet, &plan, b"test", ScanMode::Station);
        assert!(matches!(
            station.finish(ScanMode::Station),
            Err(BootError::NoCandidate { frames: 1 })
        ));
        assert!(matches!(
            ScanSelection::default().finish(ScanMode::Passive),
            Ok((_, None))
        ));
        packet[104] = 4;
        selection.observe(&packet, &plan, b"test", ScanMode::Passive);
        assert_eq!(selection.report.channel, Some(6));
    }
}
