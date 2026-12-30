//! PCI ownership and firmware preparation for Intel AX210 wireless endpoints.

use alloc::{boxed::Box, sync::Arc};

use dma_api::DeviceDma;
use intel_ax210::{
    firmware,
    gen3::{Prepared, ScanInterrupt, ScanMode, ScanRequest, ScanWait, StationBand, StationPower},
};
use log::info;
use pcie::CommandRegister;
use rdrive::{
    DriverGeneric,
    probe::{
        OnProbeError,
        pci::{FnOnProbe, ProbePci},
    },
};

mod queues;

crate::model_register!(
    name: "Intel AX210 wireless identification",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci {
        on_probe: probe as FnOnProbe
    }],
);

fn probe(mut probe: ProbePci<'_>) -> Result<(), OnProbeError> {
    let endpoint = probe.endpoint_mut();
    if !intel_ax210::matches_pci(endpoint.vendor_id(), endpoint.device_id()) {
        return Err(OnProbeError::NotMatch);
    }
    let address = endpoint.address();
    let bar = endpoint
        .bar_mmio(0)
        .filter(|bar| {
            bar.start != 0 && bar.start.is_multiple_of(4) && bar.len() >= intel_ax210::CSR_BYTES
        })
        .ok_or_else(|| OnProbeError::other("AX210: missing or invalid memory BAR0"))?;
    let regs = axklib::mmio::ioremap(bar.start.into(), intel_ax210::CSR_BYTES)
        .map_err(|err| OnProbeError::other(alloc::format!("AX210 {address}: map BAR0: {err}")))?;

    let enable = !endpoint.command().contains(CommandRegister::MEMORY_ENABLE);
    if enable {
        endpoint.update_command(|cmd| cmd | CommandRegister::MEMORY_ENABLE);
        if !endpoint.command().contains(CommandRegister::MEMORY_ENABLE) {
            return Err(OnProbeError::other(
                "AX210: BAR0 memory decoding unavailable",
            ));
        }
    }
    let identity = intel_ax210::identify(&regs);
    if enable {
        endpoint.update_command(|cmd| cmd & !CommandRegister::MEMORY_ENABLE);
    }
    let chip =
        identity.map_err(|err| OnProbeError::other(alloc::format!("AX210 {address}: {err}")))?;
    info!(
        "Intel AX210 {address}: subsystem={:04x}:{:04x} TY/GF rev={:#x} radio={:#x} rf_kill={}",
        endpoint.subsystem_vendor_id(),
        endpoint.subsystem_id(),
        chip.revision,
        chip.radio,
        chip.rf_kill
    );
    let dma = crate::pci::device_dma(&probe, u64::MAX)?;
    let irq = crate::pci::resolve_intx_binding(probe.info())?;
    let registration = Registration {
        irq,
        endpoint: Some(probe.take_endpoint()),
        attempted: false,
        dma,
        revision: chip.revision as u16,
    };
    probe.into_platform_device().register(registration);
    Ok(())
}

struct Registration {
    irq: Option<crate::BindingIrq>,
    endpoint: Option<pcie::Endpoint>,
    attempted: bool,
    dma: DeviceDma,
    revision: u16,
}

impl DriverGeneric for Registration {
    fn name(&self) -> &str {
        "Intel AX210 TY/GF"
    }
}

/// OS hook installing a fixed-CPU interrupt action for the duration of a scan.
pub type BindScan =
    fn(crate::BindingIrq, Arc<ScanInterrupt>) -> Result<Box<dyn ScanWait>, OnProbeError>;

/// Bootstrap policy for an unconfigured radio.
pub enum Startup<'a> {
    /// Verify firmware and release the device.
    Diagnostic,
    /// Register an offline station for later control requests.
    Idle,
    /// Perform an explicit scan, diagnostic or station association.
    Scan(&'a [u8], ScanMode),
}

/// Run the boot diagnostic or transfer a connected station to its queue owner.
/// The entropy callback seeds the OS random stream and returns one fresh nonce.
///
/// # Safety
/// The image must be a trusted board firmware file. It runs with PCI DMA access.
pub unsafe fn check_loader(
    ucode: Box<[u8]>,
    pnvm: Box<[u8]>,
    startup: Startup<'_>,
    bind: BindScan,
    seed_entropy: fn([u8; 32]) -> [u8; 32],
) -> Result<(intel_ax210::gen3::InitReport, Option<super::TakenNetDevice>), OnProbeError> {
    // SAFETY: Forward the caller's trusted firmware and retain the default policy.
    unsafe {
        check_loader_with_power(
            ucode,
            pnvm,
            startup,
            bind,
            seed_entropy,
            StationPower::default(),
        )
    }
}

/// Station settings retained across manual and automatic reconnects.
#[derive(Clone, Copy, Debug, Default)]
pub struct StationPolicy {
    /// Restrict association without expanding regulatory permissions.
    pub band: StationBand,
    /// Power policy for authenticated stations.
    pub power: StationPower,
}

impl StationPolicy {
    fn apply(self, prepared: &mut Prepared) {
        prepared.set_station_band(self.band);
        prepared.set_station_power(self.power);
    }
}

/// Apply a power policy while allowing all supported station bands.
///
/// # Safety
/// The same firmware trust requirements as [`check_loader`] apply.
pub unsafe fn check_loader_with_power(
    ucode: Box<[u8]>,
    pnvm: Box<[u8]>,
    startup: Startup<'_>,
    bind: BindScan,
    seed_entropy: fn([u8; 32]) -> [u8; 32],
    power: StationPower,
) -> Result<(intel_ax210::gen3::InitReport, Option<super::TakenNetDevice>), OnProbeError> {
    let policy = StationPolicy {
        power,
        ..StationPolicy::default()
    };
    // SAFETY: The same trusted firmware is forwarded unchanged for PCI DMA.
    unsafe { check_loader_with_policy(ucode, pnvm, startup, bind, seed_entropy, policy) }
}

/// Apply the station policy to initial firmware and every reconnect attempt.
///
/// # Safety
/// The image must be a trusted board firmware file. It runs with PCI DMA access.
pub unsafe fn check_loader_with_policy(
    ucode: Box<[u8]>,
    pnvm: Box<[u8]>,
    startup: Startup<'_>,
    bind: BindScan,
    seed_entropy: fn([u8; 32]) -> [u8; 32],
    policy: StationPolicy,
) -> Result<(intel_ax210::gen3::InitReport, Option<super::TakenNetDevice>), OnProbeError> {
    let target = match startup {
        Startup::Scan(ssid, mode) => Some((ssid, mode)),
        _ => None,
    };
    let devices = rdrive::get_list::<Registration>();
    let [device] = devices.as_slice() else {
        return Err(OnProbeError::other("expected one AX210 endpoint"));
    };
    let (dma, revision, irq) = {
        let registration = device
            .lock()
            .map_err(|_| OnProbeError::other("AX210 registration busy"))?;
        (
            registration.dma.clone(),
            registration.revision,
            registration.irq.clone(),
        )
    };
    let prepare = if target.is_some() {
        Prepared::for_scan
    } else {
        Prepared::new
    };
    let image =
        firmware::runtime(&ucode).map_err(|_| OnProbeError::other("AX210 invalid firmware"))?;
    let mut prepared = prepare(&dma, revision, &image)
        .map_err(|err| OnProbeError::other(alloc::format!("AX210 Gen3: {err}")))?;
    policy.apply(&mut prepared);
    info!(
        "AX210 Gen3 DMA preflight passed: {} bytes",
        prepared.bytes()
    );
    #[cfg(not(feature = "intel-ax210-startup"))]
    let profile: Option<rd_net::WifiTransaction> = None;
    #[cfg(feature = "intel-ax210-startup")]
    let profile = if matches!(target, Some((_, ScanMode::Station | ScanMode::Associate))) {
        super::startup_config::transaction()
            .map_err(|_| OnProbeError::other("invalid AX210 station configuration"))?
    } else {
        None
    };
    if target.is_some_and(|(_, mode)| mode.is_sae()) {
        // Seed the shared Wi-Fi CSPRNG before creating a timed IRQ binding.
        // SAE needs independent draws, not a reused WPA2 connection nonce.
        let _seed_draw = zeroize::Zeroizing::new(station_nonce(seed_entropy)?);
    }
    let credentials = match (target, profile.as_ref()) {
        (Some((ssid, _)), Some(transaction)) => {
            Some(station_credentials(ssid, transaction, seed_entropy)?)
        }
        _ => None,
    };
    let mut endpoint = {
        let mut registration = device
            .lock()
            .map_err(|_| OnProbeError::other("AX210 registration busy"))?;
        if registration.attempted {
            return Err(OnProbeError::other("AX210 startup already attempted"));
        }
        registration.attempted = true;
        registration
            .endpoint
            .take()
            .ok_or_else(|| OnProbeError::other("AX210 endpoint missing"))?
    };
    // SAFETY: Only this invocation owns the registered endpoint, and the image
    // and prepared mappings belong to that endpoint's trusted boot path.
    let result = unsafe {
        boot(
            &mut endpoint,
            prepared,
            target,
            &pnvm,
            irq.clone(),
            bind,
            credentials,
        )
    };
    let result = match result {
        Ok((report, running)) if running.is_some() || matches!(startup, Startup::Idle) => {
            let (station, original, mac, line, bar) = if let Some((station, original)) = running {
                if let Some(stats) = station.stats() {
                    info!("AX210 station dtim_power_save={}", stats.dtim_power_save);
                }
                let mac = station.address();
                let line = station.interrupt();
                let bar = station.mapping();
                (Some(station), original, mac, line, bar)
            } else {
                // The diagnostic restored PCI Command after confirming DMA
                // shutdown. Mapping the window here performs no register I/O.
                let mac = report
                    .address
                    .ok_or_else(|| OnProbeError::other("AX210 missing permanent address"))?;
                let bar = map_bar(&mut endpoint)?;
                let line = Arc::new(
                    ScanInterrupt::new(bar.clone())
                        .map_err(|_| OnProbeError::other("AX210 interrupt BAR"))?,
                );
                let _ = station_nonce(seed_entropy)?;
                (None, endpoint.command(), mac, line, bar)
            };
            // A boot-only SAE session retains no credentials. Consume a
            // single disconnect on loss instead of scheduling a WPA2 retry.
            let profile = profile.or_else(|| {
                station
                    .as_ref()
                    .map(|_| rd_net::WifiTransaction::disconnect())
            });
            let device = queues::Device {
                mac,
                line,
                firmware: Arc::new(queues::Firmware {
                    policy,
                    bar,
                    ucode,
                    pnvm,
                    dma: dma.clone(),
                    revision,
                }),
                station,
                profile,
                pending: None,
                original: Some(original),
                transitioning: false,
                endpoint,
            };
            return Ok((
                report,
                Some(super::TakenNetDevice {
                    name: "wlan0",
                    prepared_device: Box::new(device),
                    dma,
                    irq_sources: alloc::vec![crate::BindingIrqBinding {
                        source_id: 0,
                        irq: irq.ok_or_else(|| OnProbeError::other("AX210 missing binding"))?
                    }],
                }),
            ));
        }
        Ok((report, _)) => Ok((report, None)),
        Err(e) => Err(e),
    };
    device
        .lock()
        .map_err(|_| OnProbeError::other("AX210 registration busy"))?
        .endpoint = Some(endpoint);
    result
}

fn map_bar(endpoint: &mut pcie::Endpoint) -> Result<Arc<intel_ax210::Mmio>, OnProbeError> {
    use intel_ax210::gen3::BOOT_BYTES;
    let bar = endpoint
        .bar_mmio(0)
        .filter(|b| b.len() >= BOOT_BYTES)
        .ok_or_else(|| OnProbeError::other("AX210 BAR0 too small for RX"))?;
    let regs = axklib::mmio::ioremap(bar.start.into(), BOOT_BYTES)
        .map_err(|err| OnProbeError::other(alloc::format!("AX210 boot map: {err}")))?;
    Ok(Arc::new(regs))
}

type BootResult = (
    intel_ax210::gen3::InitReport,
    Option<(intel_ax210::gen3::Station, CommandRegister)>,
);

// The caller must own this endpoint and supply its trusted, staged firmware.
unsafe fn boot(
    endpoint: &mut pcie::Endpoint,
    prepared: Prepared,
    target: Option<(&[u8], ScanMode)>,
    pnvm: &[u8],
    irq: Option<crate::BindingIrq>,
    bind: BindScan,
    credentials: Option<intel_ax210::gen3::Credentials>,
) -> Result<BootResult, OnProbeError> {
    let regs = map_bar(endpoint)?;
    let original = endpoint.command();
    let master = CommandRegister::BUS_MASTER_ENABLE;
    if original.contains(master) {
        return Err(OnProbeError::other("AX210 bus mastering already active"));
    }

    let request = if let Some((ssid, mode)) = target {
        let binding = irq.ok_or_else(|| OnProbeError::other("AX210 missing INTx binding"))?;
        let irq = Arc::new(
            ScanInterrupt::new(regs.clone())
                .map_err(|_| OnProbeError::other("AX210 interrupt BAR"))?,
        );
        let waiter = bind(binding, irq.clone())?;
        Some(ScanRequest {
            credentials,
            ssid,
            mode,
            irq,
            waiter,
        })
    } else {
        None
    };
    let mut active =
        original | CommandRegister::MEMORY_ENABLE | CommandRegister::INTERRUPT_DISABLE | master;
    // Write only Command, leaving the W1C Status bits zero.
    endpoint.write(4, u32::from(active.bits()));
    let result = if endpoint.command().contains(active) {
        if request.is_some() {
            // Keep the NIC masked until the scan worker has submitted its request.
            regs.write(0x00c, 0u32);
            let _flush: u32 = regs.read(0x00c);
            active.remove(CommandRegister::INTERRUPT_DISABLE);
            endpoint.write(4, u32::from(active.bits()));
        }
        match request {
            Some(request) if request.mode.persistent() => {
                // SAFETY: This registration exclusively holds the endpoint and the
                // firmware's DMA domain. Success moves both into the queue owner,
                // which stops the station before restoring PCI command bits.
                match unsafe { prepared.connect(regs, axklib::time::busy_wait, pnvm, request) } {
                    Ok((report, station)) => return Ok((report, Some((station, original)))),
                    Err(error) => Err(OnProbeError::other(alloc::format!(
                        "AX210 station: {error}"
                    ))),
                }
            }
            _ => {
                // SAFETY: The sole registration owns the BAR and all DMA pages
                // until firmware shutdown and the scan waiter drains its action.
                unsafe { prepared.check_firmware(&regs, axklib::time::busy_wait, pnvm, request) }
                    .map(|report| (report, None))
                    .map_err(|err| OnProbeError::other(alloc::format!("AX210 firmware: {err}")))
            }
        }
    } else {
        Err(OnProbeError::other("AX210 failed to enable PCI DMA"))
    };
    endpoint.write(4, u32::from(original.bits()));
    if endpoint.command().contains(master) {
        return Err(OnProbeError::other("AX210 PCI master still enabled"));
    }
    result
}

fn station_credentials(
    ssid: &[u8],
    transaction: &rd_net::WifiTransaction,
    seed_entropy: fn([u8; 32]) -> [u8; 32],
) -> Result<intel_ax210::gen3::Credentials, OnProbeError> {
    use rd_net::WifiOperation;
    let WifiOperation::Connect {
        ssid: name,
        pmk: Some(pmk),
        ..
    } = transaction.operation()
    else {
        return Err(OnProbeError::other("AX210 requires WPA2"));
    };
    if name.as_bytes() != ssid {
        return Err(OnProbeError::other("AX210 target mismatch"));
    }
    Ok(intel_ax210::gen3::Credentials::new(
        *pmk.bytes(),
        station_nonce(seed_entropy)?,
    ))
}

fn station_nonce(seed_entropy: fn([u8; 32]) -> [u8; 32]) -> Result<[u8; 32], OnProbeError> {
    #[cfg(feature = "rockchip-soc")]
    let nonce = crate::soc::rockchip::trng::se3588_entropy();
    #[cfg(not(feature = "rockchip-soc"))]
    let nonce: Option<zeroize::Zeroizing<[u8; 32]>> = None;
    let nonce = nonce.ok_or_else(|| OnProbeError::other("AX210 station entropy unavailable"))?;
    info!("AX210 station entropy ready");
    Ok(seed_entropy(*nonce))
}
