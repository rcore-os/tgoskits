//! Inspect the board's firmware after mounting the root filesystem.
use alloc::{string::String, vec::Vec};

use ax_driver::net::ax210::StationPolicy;
use ax_std::{
    StdResult,
    fs::File,
    io::{Error, Read},
};
use intel_ax210::{
    firmware,
    gen3::{ScanMode, StationBand, StationPower},
};

fn read_image(path: &str, limit: u64) -> StdResult<Vec<u8>> {
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > limit {
        return Err(Error::InvalidInput.into());
    }
    let len = metadata.len() as usize;
    let mut data = Vec::new();
    data.try_reserve_exact(len).map_err(|_| Error::NoMemory)?;
    data.resize(len, 0);
    file.read_exact(&mut data)?;
    Ok(data)
}

// Match init argument grouping. A quoted value may contain spaces or "--".
pub(super) fn kernel_options(line: &str) -> Vec<String> {
    ax_fs_ng::bootargs::tokens(line)
        .into_iter()
        .take_while(|arg| arg != "--")
        .filter(|arg| arg.starts_with("ax210."))
        .collect()
}

fn station_policy(options: &[String]) -> Result<StationPolicy, &'static str> {
    let mut band = None;
    let mut power = None;
    for arg in options {
        let (name, value) = arg.split_once('=').unwrap_or((arg, ""));
        match (name, value) {
            ("ax210.band", "auto") if band.is_none() => band = Some(StationBand::Auto),
            ("ax210.band", "2.4") if band.is_none() => band = Some(StationBand::Ghz2_4),
            ("ax210.band", "5") if band.is_none() => band = Some(StationBand::Ghz5),
            ("ax210.band", _) => {
                return Err("invalid or repeated ax210.band (expected auto, 2.4 or 5)");
            }
            ("ax210.power_save", "off") if power.is_none() => {
                power = Some(StationPower::FirmwareDefault)
            }
            ("ax210.power_save", "dtim") if power.is_none() => power = Some(StationPower::Dtim),
            ("ax210.power_save", _) => {
                return Err("invalid or repeated ax210.power_save (expected off or dtim)");
            }
            _ => {}
        }
    }
    Ok(StationPolicy {
        band: band.unwrap_or_default(),
        power: power.unwrap_or_default(),
    })
}

// Validate the entire request before allocating capture storage or selecting
// a compiled-in station. A bare diagnostic flag must not start a connection.
fn diagnostic_target(options: &[String]) -> Result<Option<(&[u8], ScanMode)>, &'static str> {
    let mut target = None;
    for arg in options {
        let (name, ssid) = arg.split_once('=').unwrap_or((arg, ""));
        let mode = match name {
            #[cfg(feature = "se3588-sae-check")]
            "ax210.sae" => ScanMode::Sae,
            #[cfg(feature = "se3588-sae-check")]
            "ax210.sae_join" => ScanMode::SaeAssociate,
            #[cfg(feature = "se3588-sae-check")]
            "ax210.sae_keys" => ScanMode::SaeKeys,
            #[cfg(feature = "se3588-sae-check")]
            "ax210.sae_lan" => ScanMode::SaeLan,
            #[cfg(feature = "se3588-sae-check")]
            "ax210.sae_station" => ScanMode::SaeStation,
            #[cfg(not(feature = "se3588-sae-check"))]
            "ax210.sae" | "ax210.sae_join" | "ax210.sae_keys" | "ax210.sae_lan"
            | "ax210.sae_station" => {
                return Err("SAE check unavailable");
            }
            "ax210.scan" => ScanMode::Passive,
            "ax210.join" => ScanMode::Associate,
            "ax210.monitor" => ScanMode::Monitor,
            _ => continue,
        };
        if target.is_some() {
            return Err("conflicting or repeated diagnostic targets");
        }
        if !(1..=32).contains(&ssid.len()) {
            return Err("diagnostic SSID must contain 1 to 32 bytes");
        }
        target = Some((ssid.as_bytes(), mode));
    }
    Ok(target)
}

pub(super) fn check_files(options: &[String]) -> Option<ax_driver::net::TakenNetDevice> {
    let policy = match station_policy(options) {
        Ok(policy) => policy,
        Err(reason) => {
            log::warn!("AX210 {reason}");
            return None;
        }
    };
    let target = match diagnostic_target(options) {
        Ok(target) => target,
        Err(reason) => {
            log::warn!("AX210 invalid startup request: {reason}");
            return None;
        }
    };
    log::info!(
        "AX210 station band={:?} power={:?}",
        policy.band,
        policy.power
    );
    let capture = options.iter().find_map(|arg| match arg.as_str() {
        "ax210.pcap=1" => Some(false),
        "ax210.pcap=radiotap" => Some(true),
        _ => None,
    });
    if let Some(radiotap) = capture
        && ax_driver::net::ax210_pcap::enable(starry::clock::wall_time, radiotap).is_err()
    {
        log::warn!("AX210 capture buffer unavailable");
    }
    let ucode = match read_image("/lib/firmware/iwlwifi-ty-a0-gf-a0-72.ucode", 4 << 20) {
        Ok(data) => data,
        Err(err) => {
            log::warn!("AX210 ucode read failed: {err}");
            return None;
        }
    };
    let pnvm = match read_image("/lib/firmware/iwlwifi-ty-a0-gf-a0.pnvm", 1 << 20) {
        Ok(data) => data,
        Err(err) => {
            log::warn!("AX210 PNVM read failed: {err}");
            return None;
        }
    };
    match firmware::runtime(&ucode).and_then(|image| Ok((image, firmware::candidates(&pnvm)?))) {
        Ok((image, candidates)) => {
            #[cfg(feature = "se3588-wifi-startup")]
            let target = target.or_else(|| {
                option_env!("STARRY_WIFI_SSID")
                    .filter(|s| !s.is_empty())
                    .map(|s| (s.as_bytes(), ScanMode::Station))
            });
            log::info!(
                "AX210 firmware files: 72.{:08x} sections={:?} PNVM candidates={}",
                image.build,
                image.sections.each_ref().map(|group| group.blocks().len()),
                candidates
            );
            use ax_driver::net::ax210::Startup;
            let startup = match target {
                Some((ssid, mode)) => Startup::Scan(ssid, mode),
                None if cfg!(feature = "se3588-wifi") => Startup::Idle,
                None => Startup::Diagnostic,
            };
            // SAFETY: This board diagnostic runs before userspace, using the
            // board administrator's firmware on the trusted system partition.
            match unsafe {
                ax_driver::net::ax210::check_loader_with_policy(
                    ucode.into_boxed_slice(),
                    pnvm.into_boxed_slice(),
                    startup,
                    bind_scan,
                    ax_net::seed_wifi_entropy,
                    policy,
                )
            } {
                Ok((report, device)) => {
                    log::info!(
                        "AX210 ALIVE verified: PNVM blocks={} status={:#x} NVM={:#x} profiles={} \
                         DMA {}",
                        report.blocks,
                        report.pnvm_status,
                        report.version,
                        report.profiles,
                        if device.is_some() && report.scan.is_some() {
                            "active"
                        } else {
                            "stopped"
                        }
                    );
                    if let Some(scan) = report.scan {
                        if let Some(count) = scan.monitor_beacons {
                            log::info!(
                                "AX210 listener: target_beacons={count} channel={} tx_queue=false \
                                 signal_dbm={:?} max_gap_us={:?} span_us={:?} complete={} \
                                 recycled={}",
                                scan.channel.unwrap_or(0),
                                scan.monitor_signal_dbm,
                                scan.monitor_max_gap_us,
                                scan.monitor_span_us,
                                scan.monitor_complete,
                                scan.monitor_recycled
                            );
                        }
                        log::info!(
                            "AX210 passive scan: channels={} frames={} target_channel={} \
                             interrupts={} bound={} psk_ccmp={} queue={} aid={} m1={} \
                             boot_entropy={} handshake={} ap_ht20_rx_mcs={:?} ap_wmm={} \
                             ht20_common_mcs={:?} ap_sae={:?} sae_authenticated={} \
                             sae_m2_submitted={} sae_m3_verified={} sae_keys_installed={} \
                             sae_data_frames={} sae_rekeys={} sae_lan_verified={:?}",
                            scan.channels,
                            scan.frames,
                            scan.channel.unwrap_or(0),
                            scan.interrupts,
                            scan.bound,
                            scan.psk_ccmp,
                            scan.queue.unwrap_or(0),
                            scan.aid.unwrap_or(0),
                            scan.received_m1,
                            starry::platform::boot::boot_entropy().is_some(),
                            scan.handshake,
                            scan.ht20_rx_mcs,
                            scan.wmm_parameters,
                            scan.ht20_common_mcs,
                            scan.sae,
                            scan.sae_authenticated,
                            scan.sae_m2_submitted,
                            scan.sae_m3_verified,
                            scan.sae_keys_installed,
                            scan.sae_data_frames,
                            scan.sae_rekeys,
                            scan.sae_lan_verified
                        );
                    }
                    device
                }
                Err(err) => {
                    log::warn!("AX210 startup failed: {err:?}");
                    None
                }
            }
        }
        Err(err) => {
            log::warn!("AX210 firmware files rejected: {err}");
            None
        }
    }
}

use alloc::{boxed::Box, sync::Arc};
use core::time::Duration;

use ax_driver::probe::OnProbeError;
use ax_runtime::task::{
    sched::CpuSet,
    sync::irq::{IrqWaitCell, IrqWorkerWaiter},
    thread::current::{current_thread_handle, set_current_thread_affinity},
};
use intel_ax210::gen3::{ScanInterrupt, ScanWait};
use starry::irq::{self, IrqPlacement, IrqRequest, IrqReturn, ShareMode};

mod lan;
struct Binding {
    lan: Option<lan::Lan>,
    handle: Option<irq::IrqHandle>,
    previous: Option<CpuSet>,
    event: Arc<IrqWaitCell>,
    waiter: IrqWorkerWaiter,
    deadline: Option<Duration>,
}

impl Drop for Binding {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take()
            && let Err(err) = irq::free_irq(handle)
        {
            log::error!("AX210 IRQ release failed: {err:?}");
        }
        if let Some(previous) = self.previous.take()
            && let Err(err) = set_current_thread_affinity(previous)
        {
            log::error!("AX210 affinity restore failed: {err:?}");
        }
    }
}

impl ScanWait for Binding {
    #[cfg(feature = "se3588-sae-check")]
    fn take_sae_password(&mut self, ssid: &[u8], destination: &mut [u8; 63]) -> Option<usize> {
        use ax_fs_ng::fops::{File, FileTypeExt, OpenOptions};

        // Read the protected profile through the same handle whose owner and
        // mode we check. No secret is passed via the kernel command line.
        let mut options = OpenOptions::new();
        options.read(true);
        let mut file = File::open("/etc/ax210-sae.conf", &options).ok()?;
        let meta = file.get_attr().ok()?;
        if !meta.node_type.is_file() || meta.uid != 0 || !matches!(meta.mode.bits(), 0o400 | 0o600)
        {
            return None;
        }
        let mut profile = zeroize::Zeroizing::new([0u8; 32 + 1 + 63 + 1]);
        let mut remaining = profile.get_mut(..usize::try_from(meta.size).ok()?)?;
        while !remaining.is_empty() {
            let n = file.read(remaining).ok()?;
            if n == 0 {
                return None;
            }
            remaining = remaining.get_mut(n..)?;
        }
        let record = profile.get(..meta.size as usize)?;
        let secret = record.strip_prefix(ssid)?.strip_prefix(b"\n")?;
        let secret = secret.strip_suffix(b"\n").unwrap_or(secret);
        if secret.is_empty() || secret.iter().any(|b| matches!(b, b'\n' | b'\r' | 0)) {
            return None;
        }
        destination.get_mut(..secret.len())?.copy_from_slice(secret);
        Some(secret.len())
    }

    #[cfg(feature = "se3588-sae-check")]
    fn fill_sae_random(&mut self, bytes: &mut [u8; 32]) -> bool {
        let Ok(random) = ax_net::next_wifi_connection_entropy() else {
            return false;
        };
        *bytes = random;
        true
    }

    #[cfg(feature = "se3588-sae-check")]
    fn sae_now(&self) -> Option<Duration> {
        Some(starry::clock::monotonic_time())
    }

    fn station_clock(&self) -> Option<fn() -> Duration> {
        Some(starry::clock::monotonic_time)
    }

    #[cfg(feature = "se3588-sae-check")]
    fn poll_sae_until(
        &mut self,
        irq: &ScanInterrupt,
        deadline: Duration,
    ) -> core::task::Poll<bool> {
        let Some(end) = self.deadline else {
            return core::task::Poll::Ready(false);
        };
        let now = starry::clock::monotonic_time();
        if now >= end {
            return core::task::Poll::Ready(false);
        }
        if now >= deadline {
            return core::task::Poll::Ready(true);
        }
        irq.arm();
        let result = self
            .waiter
            .wait_timeout(&self.event, end.min(deadline) - now);
        irq.disarm();
        core::task::Poll::Ready(result.is_ok() && starry::clock::monotonic_time() < end)
    }

    fn frame_observer(&self) -> Option<intel_ax210::gen3::FrameObserver> {
        ax_driver::net::ax210_pcap::observer()
    }

    fn monitor_limit(&self) -> Option<core::num::NonZeroU8> {
        let options = kernel_options(starry::platform::boot::bootargs()?);
        let value = options
            .iter()
            .find_map(|arg| arg.strip_prefix("ax210.monitor_count="))?;
        value
            .parse()
            .inspect_err(|_| log::warn!("AX210 invalid monitor_count, using default"))
            .ok()
    }

    fn begin_monitor(&mut self, target: u8) {
        let seconds = kernel_options(starry::platform::boot::bootargs().unwrap_or_default())
            .iter()
            .find_map(|arg| arg.strip_prefix("ax210.monitor_secs="))
            .and_then(|value| match value.parse::<u64>() {
                Ok(seconds @ 1..=60) => Some(seconds),
                _ => {
                    log::warn!("AX210 invalid monitor_secs, using default");
                    None
                }
            })
            .unwrap_or(5);
        log::info!("AX210 listener start: requested={target} timeout_s={seconds}");
        self.deadline = Some(starry::clock::monotonic_time() + Duration::from_secs(seconds));
    }

    fn progress(&mut self, tx: u8, received: usize, accepted: usize) {
        log::info!("AX210 data: tx={tx:#x} protected={received} accepted={accepted}");
    }
    fn begin_check(&mut self, local: [u8; 6], seed: u64) -> Option<Vec<u8>> {
        log::info!("AX210 M4 acknowledged, starting DHCP");
        self.lan.insert(lan::Lan::new(local, seed)).step(None)
    }
    fn check_frame(&mut self, frame: Vec<u8>) -> Option<Vec<u8>> {
        self.lan.as_mut()?.step(Some(frame))
    }
    fn verified(&self) -> bool {
        self.lan.as_ref().is_some_and(lan::Lan::verified)
    }

    fn poll_wait(&mut self, irq: &ScanInterrupt) -> core::task::Poll<bool> {
        irq.arm();
        let now = starry::clock::monotonic_time();
        let end = *self.deadline.get_or_insert(now + Duration::from_secs(5));
        core::task::Poll::Ready(
            end > now && matches!(self.waiter.wait_timeout(&self.event, end - now), Ok(false)),
        )
    }
}

fn bind_scan(
    binding: ax_driver::BindingIrq,
    line: Arc<ScanInterrupt>,
) -> Result<Box<dyn ScanWait>, OnProbeError> {
    let id = ax_runtime::irq::resolve_binding_irq(binding)
        .map_err(|e| OnProbeError::other(alloc::format!("AX210 IRQ resolve: {e:?}")))?;
    let current = current_thread_handle().map_err(|_| OnProbeError::other("AX210 no worker"))?;
    let previous = current
        .affinity()
        .map_err(|_| OnProbeError::other("AX210 no affinity"))?;
    let cpu = previous
        .iter()
        .next()
        .ok_or_else(|| OnProbeError::other("AX210 no CPU"))?;
    let mut fixed = CpuSet::empty(starry::percpu::cpu_num());
    if !fixed.insert(cpu) {
        return Err(OnProbeError::other("AX210 invalid CPU"));
    }
    let event = Arc::new(IrqWaitCell::new());
    let mut lease = Binding {
        lan: None,
        handle: None,
        previous: None,
        event: event.clone(),
        waiter: IrqWorkerWaiter::new(current.wake_handle()),
        deadline: None,
    };
    set_current_thread_affinity(fixed)
        .map_err(|e| OnProbeError::other(alloc::format!("AX210 pin worker: {e:?}")))?;
    lease.previous = Some(previous);
    let request = IrqRequest::new(move |_| {
        if !line.handle() {
            return IrqReturn::Unhandled;
        }
        let _ = event.notify();
        IrqReturn::Handled
    })
    .hard_handler()
    .placement(IrqPlacement::Fixed(irq::CpuId(cpu.as_usize())))
    .share_mode(ShareMode::Shared);
    lease.handle = Some(
        irq::request_irq(id, request)
            .map_err(|e| OnProbeError::other(alloc::format!("AX210 IRQ bind: {e:?}")))?,
    );
    log::info!("AX210 RX IRQ bound: {id:?} CPU={}", cpu.as_usize());
    Ok(Box::new(lease))
}
