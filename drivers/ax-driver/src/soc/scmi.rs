use alloc::{format, string::ToString, sync::Arc, vec::Vec};

use arm_scmi_rs::{Scmi, ScmiError, Shmem, Smc};
use ax_sync::RawSpinLock;
use fdt_edit::Phandle;
use log::{info, warn};
use rdif_cpufreq::native::{
    DriverResourceReservation, NativeFirmwareChannel, NativeMmioRange, ScmiMessage, ScmiProxy,
    ScmiProxyError, ScmiResponse, driver_resource_reserved, install_scmi_proxy,
    publish_native_power_resources, reserve_driver_resource,
};

use crate::{
    DriverGeneric, KError,
    mmio::iomap,
    probe::OnProbeError,
    register::ProbeFdt,
    soc::rockchip::native_power::{PlatformManifestInput, build_manifest},
};

const SCMI_CLOCK_PROTOCOL_ID: u32 = 0x14;

type ScmiAgent = Arc<RawSpinLock<Scmi<Smc>>>;

crate::model_register!(
    name: "ARM SCMI SMC",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::CLK,
    probe_kinds: &[
        ProbeKind::Fdt {
            compatibles: &["arm,scmi-smc"],
            on_probe: probe
        }
    ],
);

fn probe(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (info, plat_dev) = probe.into_parts();
    let node_path = info.node.path();
    let compatible = info
        .node
        .as_node()
        .compatibles()
        .next()
        .unwrap_or("arm,scmi-smc")
        .to_string();
    let smc_id = info
        .node
        .as_node()
        .get_property("arm,smc-id")
        .and_then(|prop| prop.get_u32())
        .ok_or_else(|| OnProbeError::other(format!("[{}] has no arm,smc-id", info.node.name())))?;
    let shmem_phandle = info
        .node
        .as_node()
        .get_property("shmem")
        .and_then(|prop| prop.get_u32_iter().next())
        .ok_or_else(|| OnProbeError::other(format!("[{}] has no shmem", info.node.name())))?;
    let shmem_node = info
        .get_by_phandle(Phandle::from(shmem_phandle))
        .ok_or_else(|| {
            OnProbeError::other(format!(
                "[{}] shmem phandle {} cannot be resolved",
                info.node.name(),
                shmem_phandle
            ))
        })?;
    let shmem_reg = shmem_node.regs().into_iter().next().ok_or_else(|| {
        OnProbeError::other(format!(
            "[{}] shmem phandle {} has no reg window",
            info.node.name(),
            shmem_phandle
        ))
    })?;
    let shmem_addr = usize::try_from(shmem_reg.address)
        .map_err(|_| OnProbeError::other("SCMI shmem address overflows usize"))?;
    let shmem_size = usize::try_from(shmem_reg.size.unwrap_or(0))
        .map_err(|_| OnProbeError::other("SCMI shmem size overflows usize"))?;
    if shmem_size == 0 {
        return Err(OnProbeError::other("SCMI shmem window has zero size"));
    }
    let shmem_range = NativeMmioRange::new(shmem_reg.address, shmem_reg.size.unwrap_or(0));

    let clock_child = clock_protocol_child(&info);
    let clock_protocol_path = clock_child.as_ref().map(|child| child.path().to_string());
    let clock_protocol_phandle = clock_child.as_ref().and_then(|child| {
        child
            .node()
            .as_node()
            .get_property("phandle")
            .and_then(|property| property.get_u32())
    });

    let manifest = rdrive::with_fdt(|fdt| {
        build_manifest(PlatformManifestInput {
            fdt,
            scmi_path: &node_path,
            scmi_compatible: &compatible,
            function_id: u64::from(smc_id),
            shmem: shmem_range,
            clock_protocol_path: clock_protocol_path.as_deref(),
        })
    })
    .unwrap_or_else(|| {
        rdif_cpufreq::native::NativePowerResources::unsupported(
            "rdrive FDT snapshot is unavailable for native power resource discovery",
        )
    });
    let manifest_valid = manifest.validate_structure();
    if let Err(error) = &manifest_valid {
        warn!(
            "SCMI: native power resource manifest is structurally incomplete for this platform \
             ({error}); publishing it so VM construction fails closed instead of using raw \
             mappings"
        );
    }
    if let Err(error) = publish_native_power_resources(manifest.clone()) {
        warn!("SCMI: native power resource manifest publication failed: {error}");
    }

    let delegated = rdif_cpufreq::native::cpu_dvfs_driver_reserved();
    if delegated && manifest_valid.is_ok() && manifest.is_supported() {
        let reservation = DriverResourceReservation::FirmwareChannel {
            function_id: u64::from(smc_id),
            shmem: shmem_range,
        };
        let _ = reserve_driver_resource(reservation.clone());
        if driver_resource_reserved(&reservation) {
            info!(
                "SCMI: firmware channel {smc_id:#x} is reserved for the delegated native owner; \
                 skipping host agent initialization"
            );
            return Ok(());
        }
    }
    if delegated {
        info!(
            "SCMI: native CPU DVFS delegation cannot safely relinquish channel {smc_id:#x} ({}); \
             preserving host management for board services",
            manifest
                .unsupported
                .as_deref()
                .unwrap_or("platform handoff is unsupported")
        );
    }

    let shmem_base = iomap(shmem_addr, shmem_size)?;
    let shmem = Shmem {
        address: shmem_base,
        bus_address: shmem_addr,
        size: shmem_size,
    };
    let agent = Arc::new(RawSpinLock::new_initialized(Scmi::new(
        Smc::new(smc_id, None),
        shmem,
    )));
    let protected_clocks = clock_protocol_phandle
        .map(|phandle| {
            rdrive::with_fdt(|fdt| protected_clock_ids(fdt, phandle)).unwrap_or_default()
        })
        .unwrap_or_default();
    let proxy = Arc::new(ScmiHostProxy {
        agent: agent.clone(),
        channel: NativeFirmwareChannel {
            node_path: node_path.clone(),
            compatible: compatible.clone(),
            function_id: u64::from(smc_id),
            shmem: shmem_range,
        },
        protected_clocks,
    });
    if let Err(error) = install_scmi_proxy(proxy) {
        warn!("SCMI: host proxy installation skipped: {error}");
    }

    if let Some(clock_child) = clock_child {
        let clock_path = clock_child.path().to_string();
        let clock_phandle = clock_child.node().as_node().phandle();
        plat_dev
            .register_with_fdt_child(
                ScmiDevice {
                    _agent: agent.clone(),
                },
                clock_child,
                rdif_clk::Clk::new(ScmiClockProvider { agent }),
            )
            .map_err(|error| OnProbeError::other(error.to_string()))?;
        info!(
            "SCMI clock protocol registered: path={clock_path}, phandle={clock_phandle:?}, \
             protocol={:#x}",
            SCMI_CLOCK_PROTOCOL_ID
        );
    } else {
        plat_dev.register(ScmiDevice { _agent: agent });
        warn!("[{}] has no SCMI clock protocol", info.node.name());
    }
    info!(
        "SCMI SMC registered: smc_id={:#x}, shmem_phandle={}, shmem={:#x}+{:#x}",
        smc_id, shmem_phandle, shmem_addr, shmem_size
    );
    Ok(())
}

fn protected_clock_ids(fdt: &fdt_edit::Fdt, protocol_phandle: u32) -> Vec<u32> {
    let mut ids = Vec::new();
    let mut collect = |node_id: fdt_edit::NodeId| {
        let Some(view) = fdt.view_typed(node_id) else {
            return;
        };
        for clock in view.clocks() {
            if clock.phandle.raw() == protocol_phandle
                && let Some(clock_id) = clock.specifier.first().copied()
                && !ids.contains(&clock_id)
            {
                ids.push(clock_id);
            }
        }
    };
    if let Some(cpus_id) = fdt.get_by_path_id("/cpus")
        && let Some(cpus) = fdt.node(cpus_id)
    {
        for cpu in cpus.children() {
            if fdt
                .node(*cpu)
                .is_some_and(|node| node.name().starts_with("cpu@"))
            {
                collect(*cpu);
            }
        }
    }
    // Only platform-owned resources that no guest may control are guarded
    // globally. Other host devices that are passed through to a VM (an MMC
    // root controller, GPU/NPU, USB, etc.) must remain usable by that VM; their
    // SCMI clocks are bounded by the per-VM assigned-device whitelist built
    // from the final guest firmware.
    for node_id in fdt.iter_node_ids() {
        let Some(node) = fdt.node(node_id) else {
            continue;
        };
        let path = fdt.path_of(node_id);
        if path.starts_with("/firmware/scmi") {
            continue;
        }
        let memory_controller = path == "/dmc"
            || path.starts_with("/dmc@")
            || node.compatibles().any(|compatible| {
                compatible.contains("rk3588-dmc") || compatible.contains("memory-controller")
            });
        if memory_controller {
            collect(node_id);
        }
    }
    if let Some(chosen_id) = fdt.get_by_path_id("/chosen")
        && let Some(stdout) = fdt
            .node(chosen_id)
            .and_then(|node| node.get_property("stdout-path"))
            .and_then(|property| property.as_str())
    {
        let path = stdout.split(':').next().unwrap_or(stdout);
        if let Some(node_id) = fdt.get_by_path_id(path) {
            collect(node_id);
        }
    }
    ids.sort_unstable();
    ids.dedup();
    ids
}

struct ScmiHostProxy {
    agent: ScmiAgent,
    channel: NativeFirmwareChannel,
    protected_clocks: Vec<u32>,
}

impl ScmiProxy for ScmiHostProxy {
    fn channel(&self) -> NativeFirmwareChannel {
        self.channel.clone()
    }

    fn is_clock_protected(&self, clock_id: u32) -> bool {
        self.protected_clocks.contains(&clock_id)
    }

    fn transact(&self, message: &ScmiMessage) -> Result<ScmiResponse, ScmiProxyError> {
        let agent = self.agent.lock_irqsave();
        let payload = agent
            .transact_raw(message.header, &message.payload, 128)
            .map_err(|error| match error {
                ScmiError::ProtocolError => {
                    ScmiProxyError::InvalidMessage(format!("host SCMI protocol error: {error:?}"))
                }
                other => {
                    ScmiProxyError::Firmware(format!("host SCMI transaction failed: {other:?}"))
                }
            })?;
        Ok(filter_proxy_response(
            message,
            ScmiResponse {
                header: message.header,
                payload,
            },
        ))
    }
}

/// Rewrites BASE discovery results so the guest observes only the protocol
/// surface this proxy actually services: Clock (0x14), with the Base protocol
/// mandatory and not counted in `num_protocols`.
fn filter_proxy_response(message: &ScmiMessage, mut response: ScmiResponse) -> ScmiResponse {
    const BASE_PROTOCOL: u8 = 0x10;
    const CLOCK_PROTOCOL: u8 = 0x14;
    const PROTOCOL_ATTRIBUTES: u8 = 0x1;
    const DISCOVER_LIST_PROTOCOLS: u8 = 0x6;

    let protocol = ((message.header >> 10) & 0xff) as u8;
    let message_id = (message.header & 0xff) as u8;
    if response.payload.len() < 4 || response.payload[..4] != [0, 0, 0, 0] {
        return response;
    }
    match (protocol, message_id) {
        (BASE_PROTOCOL, PROTOCOL_ATTRIBUTES) if response.payload.len() >= 8 => {
            // struct scmi_msg_resp_base_attributes: num_protocols, num_agents,
            // reserved u16. The guest sees one proxied protocol surface and
            // no discoverable peer agents on the shared physical channel.
            response.payload[4] = 1;
            response.payload[5] = 0;
        }
        (BASE_PROTOCOL, DISCOVER_LIST_PROTOCOLS) => {
            let skip_nonzero = message.payload.len() >= 4
                && u32::from_le_bytes([
                    message.payload[0],
                    message.payload[1],
                    message.payload[2],
                    message.payload[3],
                ]) != 0;
            let mut payload = Vec::with_capacity(12);
            payload.extend_from_slice(&[0, 0, 0, 0]);
            if skip_nonzero {
                payload.extend_from_slice(&0u32.to_le_bytes());
            } else {
                payload.extend_from_slice(&1u32.to_le_bytes());
                payload.extend_from_slice(&[CLOCK_PROTOCOL, 0, 0, 0]);
            }
            response.payload = payload;
        }
        _ => {}
    }
    response
}

fn clock_protocol_child(
    info: &crate::register::FdtInfo<'_>,
) -> Option<rdrive::probe::fdt::FdtChild> {
    info.available_children().into_iter().find(|child| {
        child
            .node()
            .as_node()
            .get_property("reg")
            .and_then(|property| property.get_u32())
            == Some(SCMI_CLOCK_PROTOCOL_ID)
    })
}

/// Returns the current rate of an SCMI clock in hertz.
///
/// `phandle` identifies the SCMI clock-provider node and `clock_id` is the
/// provider-specific clock identifier. Returns `None` if the provider is not
/// available or the query fails.
pub fn clock_rate(phandle: Phandle, clock_id: u32) -> Option<u64> {
    let provider = clock_provider(phandle)?;
    let provider = provider.lock().ok()?;
    provider
        .get_rate(rdif_clk::ClockId::from(clock_id as usize))
        .map_err(|error| {
            warn!(
                "SCMI clock rate get failed: provider={phandle}, clock_id={clock_id:#x}, {error:?}"
            );
        })
        .ok()
}

/// Enables an SCMI clock.
///
/// Returns `Some(())` on success, or `None` if the provider is unavailable or
/// enabling the clock fails.
pub fn enable_clock(phandle: Phandle, clock_id: u32) -> Option<()> {
    let provider = clock_provider(phandle)?;
    let mut provider = provider.lock().ok()?;
    provider
        .enable(rdif_clk::ClockId::from(clock_id as usize))
        .map_err(|error| {
            warn!(
                "SCMI clock enable failed: provider={phandle}, clock_id={clock_id:#x}, {error:?}"
            );
        })
        .ok()
}

/// Sets an SCMI clock rate in hertz.
///
/// Returns `Some(())` on success, or `None` if the provider is unavailable,
/// locked, or rejects the requested rate.
pub fn set_clock_rate(phandle: Phandle, clock_id: u32, rate: u64) -> Option<()> {
    set_clock_rate_checked(phandle, clock_id, rate).ok()
}

/// Preserve the SCMI rejection reason for board-specific flagged rate requests.
pub fn set_clock_rate_checked(phandle: Phandle, clock_id: u32, rate: u64) -> Result<(), KError> {
    let provider =
        clock_provider(phandle).ok_or(KError::Unknown("SCMI clock provider unavailable"))?;
    let mut provider = provider.lock().map_err(|_| KError::Busy)?;
    provider
        .set_rate(rdif_clk::ClockId::from(clock_id as usize), rate)
        .map_err(|error| {
            warn!(
                "SCMI clock rate set failed: provider={phandle}, clock_id={clock_id:#x}, \
                 rate={rate} Hz, {error:?}"
            );
            error
        })
}

fn clock_provider(phandle: Phandle) -> Option<rdrive::Device<rdif_clk::Clk>> {
    let Some(device_id) = rdrive::fdt_phandle_to_device_id(phandle) else {
        warn!("SCMI clock provider phandle {phandle} has no FDT device identity");
        return None;
    };
    rdrive::get::<rdif_clk::Clk>(device_id)
        .map_err(|error| {
            warn!("SCMI clock provider {phandle} is unavailable: {error}");
        })
        .ok()
}

struct ScmiDevice {
    _agent: ScmiAgent,
}

impl DriverGeneric for ScmiDevice {
    fn name(&self) -> &str {
        "arm-scmi-smc"
    }
}

struct ScmiClockProvider {
    agent: ScmiAgent,
}

impl DriverGeneric for ScmiClockProvider {
    fn name(&self) -> &str {
        "arm-scmi-clock"
    }
}

impl rdif_clk::Interface for ScmiClockProvider {
    fn perper_enable(&mut self) {}

    fn enable(&mut self, id: rdif_clk::ClockId) -> Result<(), KError> {
        let clock_id = clock_id(id)?;
        let agent = self.agent.lock_irqsave();
        agent
            .protocol_clk_no_init()
            .clk_enable(clock_id)
            .map_err(|error| {
                warn!("SCMI clock enable failed: clock_id={clock_id:#x}, {error:?}");
                KError::Io
            })
    }

    fn get_rate(&self, id: rdif_clk::ClockId) -> Result<u64, KError> {
        let clock_id = clock_id(id)?;
        self.agent
            .lock_irqsave()
            .clock_rate_get_direct(clock_id)
            .map_err(|error| {
                warn!("SCMI clock rate get failed: clock_id={clock_id:#x}, {error:?}");
                KError::Io
            })
    }

    fn set_rate(&mut self, id: rdif_clk::ClockId, rate: u64) -> Result<(), KError> {
        let clock_id = clock_id(id)?;
        self.agent
            .lock_irqsave()
            .clock_rate_set_direct(clock_id, rate)
            .map_err(|error| {
                warn!(
                    "SCMI clock rate set failed: clock_id={clock_id:#x}, rate={rate} Hz, {error:?}"
                );
                match error {
                    ScmiError::InvalidParameters => KError::InvalidArg { name: "rate" },
                    _ => KError::Io,
                }
            })
    }
}

fn clock_id(id: rdif_clk::ClockId) -> Result<u32, KError> {
    u32::try_from(id.raw()).map_err(|_| KError::InvalidArg { name: "clock_id" })
}
#[cfg(test)]
mod tests {
    use super::*;

    fn message(protocol: u8, message_id: u8, payload: &[u8]) -> ScmiMessage {
        ScmiMessage {
            header: (u32::from(protocol) << 10) | u32::from(message_id),
            payload: payload.to_vec(),
        }
    }

    fn success(data: &[u8]) -> ScmiResponse {
        let mut payload = alloc::vec![0, 0, 0, 0];
        payload.extend_from_slice(data);
        ScmiResponse { header: 0, payload }
    }

    #[test]
    fn protected_clock_ids_guard_cpu_memory_and_console_consumers() {
        let bytes = include_bytes!(
            "../../../../platforms/axplat-dyn/boards/orangepi-5-plus/hardware/orangepi-5-plus.dtb"
        );
        let fdt = fdt_edit::Fdt::from_bytes(bytes).unwrap();
        let protocol_phandle = fdt
            .get_by_path_id("/firmware/scmi/protocol@14")
            .and_then(|id| fdt.node(id))
            .and_then(|node| node.get_property("phandle"))
            .and_then(|property| property.get_u32())
            .unwrap();
        let protected = protected_clock_ids(&fdt, protocol_phandle);
        for id in [0, 2, 3, 4] {
            assert!(
                protected.contains(&id),
                "clock id {id:#x} not protected: {protected:x?}"
            );
        }
        // The guest-assigned dwmmc root controller owns clock ids 0x09/0x17.
        // Those are checked against the per-VM assigned-device whitelist, not
        // rejected by the platform-wide CPU/memory guard.
        let dwmmc = fdt.get_by_path_id("/mmc@fe2c0000").unwrap();
        let dwmmc_clocks = fdt.view_typed(dwmmc).unwrap().clocks();
        for id in [0x09, 0x17] {
            assert!(
                dwmmc_clocks.iter().any(|clock| {
                    clock.phandle.raw() == protocol_phandle && clock.specifier.first() == Some(&id)
                }),
                "fixture no longer references dwmmc clock {id:#x}"
            );
            assert!(
                !protected.contains(&id),
                "guest-assigned dwmmc clock {id:#x} must not be globally protected"
            );
        }

        let mut synthetic = fdt_edit::Fdt::new();
        let root = synthetic.root_id();
        let chosen = synthetic.add_node(root, fdt_edit::Node::new("chosen"));
        let mut stdout = fdt_edit::Property::new("stdout-path", alloc::vec![]);
        stdout.set_string("/serial@1000:115200");
        synthetic.node_mut(chosen).unwrap().set_property(stdout);
        let serial = synthetic.add_node(root, fdt_edit::Node::new("serial@1000"));
        let mut clocks = fdt_edit::Property::new("clocks", alloc::vec![]);
        clocks.set_u32_ls(&[protocol_phandle, 7]);
        synthetic.node_mut(serial).unwrap().set_property(clocks);
        let synthetic = fdt_edit::Fdt::from_bytes(synthetic.encode().as_ref()).unwrap();
        assert!(
            protected_clock_ids(&synthetic, protocol_phandle).contains(&7),
            "host console clock must stay platform-protected"
        );
    }

    #[test]
    fn proxy_filters_base_discovery_to_the_serviced_protocol_surface() {
        let attrs = filter_proxy_response(&message(0x10, 0x1, &[]), success(&[9, 1, 0, 0]));
        assert_eq!(attrs.payload, [0, 0, 0, 0, 1, 0, 0, 0]);

        let list = filter_proxy_response(
            &message(0x10, 0x6, &0u32.to_le_bytes()),
            success(&[3, 0, 0, 0, 0x15, 0x16, 0x17, 0]),
        );
        assert_eq!(list.payload, [0, 0, 0, 0, 1, 0, 0, 0, 0x14, 0, 0, 0]);

        let exhausted = filter_proxy_response(
            &message(0x10, 0x6, &1u32.to_le_bytes()),
            success(&[3, 0, 0, 0, 0x15, 0x16, 0x17, 0]),
        );
        assert_eq!(exhausted.payload, [0, 0, 0, 0, 0, 0, 0, 0]);

        let error = filter_proxy_response(
            &message(0x10, 0x1, &[]),
            ScmiResponse {
                header: 0,
                payload: alloc::vec![1, 0, 0, 0, 9, 1, 0, 0],
            },
        );
        assert_eq!(error.payload, [1, 0, 0, 0, 9, 1, 0, 0]);

        let clock = filter_proxy_response(&message(0x14, 0x1, &[]), success(&[24, 0, 0, 0]));
        assert_eq!(clock.payload, [0, 0, 0, 0, 24, 0, 0, 0]);
    }
}
