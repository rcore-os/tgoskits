//! RK3588 immutable native power resource manifest discovery.
//!
//! Hardware knowledge stays in this platform adapter: AxVM receives only the
//! generic `NativePowerResources` description. RK3588 currently fails closed
//! for native handoff because the single SCMI firmware channel is shared with
//! host peripheral consumers and the complete eight-CPU control group leaves no
//! non-exclusive host CPU for the current scheduler partition. The manifest is
//! still published so AxVM can punch its mutable MMIO ranges and mediate the
//! host SCMI channel for ordinary guests.

use alloc::{format, string::String, vec, vec::Vec};

use fdt_edit::{Fdt, NodeId, Phandle};
use rdif_cpufreq::{DomainId, native::*};

pub(crate) struct PlatformManifestInput<'a> {
    pub(crate) fdt: &'a Fdt,
    pub(crate) scmi_path: &'a str,
    pub(crate) scmi_compatible: &'a str,
    pub(crate) function_id: u64,
    pub(crate) shmem: NativeMmioRange,
    pub(crate) clock_protocol_path: Option<&'a str>,
}

pub(crate) fn build_manifest(input: PlatformManifestInput<'_>) -> NativePowerResources {
    let mut unsupported_reasons = Vec::new();
    let fdt = input.fdt;
    let clock_protocol_phandle = input
        .clock_protocol_path
        .and_then(|path| fdt.get_by_path(path))
        .and_then(|node| node.as_node().get_property("phandle")?.get_u32());
    let Some(clock_protocol_phandle) = clock_protocol_phandle else {
        return NativePowerResources::unsupported(
            "RK3588 SCMI clock protocol node/phandle is missing from host firmware",
        );
    };

    let mut providers: Vec<NativeProviderResource> = Vec::new();
    let mut firmware_channels = vec![NativeFirmwareChannel {
        node_path: input.scmi_path.into(),
        compatible: input.scmi_compatible.into(),
        function_id: input.function_id,
        shmem: input.shmem,
    }];
    let mut read_only_refs = Vec::new();
    let mut thermal_refs = Vec::new();

    let Some(cpus_id) = fdt.get_by_path_id("/cpus") else {
        return NativePowerResources::unsupported("host firmware has no /cpus node");
    };
    let mut cpu_nodes = Vec::new();
    if let Some(cpus) = fdt.node(cpus_id) {
        for child in cpus.children() {
            if fdt
                .node(*child)
                .is_some_and(|node| node.name().starts_with("cpu@"))
            {
                cpu_nodes.push(*child);
            }
        }
    }
    if cpu_nodes.is_empty() {
        return NativePowerResources::unsupported("host firmware has no CPU nodes");
    }

    // Collect all non-CPU consumers of the SCMI clock protocol to prove that
    // the physical channel is shared and cannot be exclusively relinquished.
    let mut host_clock_consumers = 0usize;
    for node_id in fdt.iter_node_ids() {
        let path = fdt.path_of(node_id);
        if path.starts_with("/cpus/cpu@")
            || path == input.scmi_path
            || path.starts_with("/firmware/scmi")
        {
            continue;
        }
        if let Some(view) = fdt.view_typed(node_id)
            && view
                .clocks()
                .iter()
                .any(|clock| clock.phandle.raw() == clock_protocol_phandle)
        {
            host_clock_consumers += 1;
        }
    }
    if host_clock_consumers > 0 {
        unsupported_reasons.push(format!(
            "SCMI firmware channel {:#x} is shared with {host_clock_consumers} host FDT clock \
             consumer(s); RK3588 has no independent agent/channel",
            input.function_id
        ));
    }

    type DomainGroup = (u32, Vec<usize>, Vec<u64>, Vec<NativeProviderRef>);
    let mut domain_groups: Vec<DomainGroup> = Vec::new();
    let mut cpu_resources = Vec::new();
    let mut all_cpu_ids = Vec::new();

    for node_id in cpu_nodes {
        let path = fdt.path_of(node_id);
        let Some(view) = fdt.view_typed(node_id) else {
            unsupported_reasons.push(format!("CPU node {path} has no typed view"));
            continue;
        };
        let Some(reg) = view.regs().into_iter().next() else {
            unsupported_reasons.push(format!("CPU node {path} has no reg identity"));
            continue;
        };
        let Ok(hardware_id) = usize::try_from(reg.address) else {
            unsupported_reasons.push(format!("CPU node {path} reg overflows usize"));
            continue;
        };
        let clocks = view.clocks();
        let Some(cpu_clock) = clocks
            .iter()
            .find(|clock| clock.phandle.raw() == clock_protocol_phandle)
        else {
            unsupported_reasons.push(format!("CPU node {path} has no SCMI clock reference"));
            continue;
        };
        let Some(clock_id) = cpu_clock.specifier.first().copied() else {
            unsupported_reasons.push(format!("CPU node {path} has no SCMI clock specifier"));
            continue;
        };

        let mut refs = Vec::new();
        for clock in &clocks {
            let provider_path = fdt
                .get_by_phandle(clock.phandle)
                .map(|node| node.path())
                .unwrap_or_else(|| input.scmi_path.into());
            add_provider(
                &mut providers,
                clock.phandle.raw(),
                &provider_path,
                true,
                Vec::new(),
                Some(0),
                clock.specifier.clone(),
            );
            refs.push(NativeProviderRef::new(
                "clocks",
                clock.phandle.raw(),
                clock.specifier.clone(),
            ));
        }

        let mut opp_phandle = None;
        let table_phandle = fdt
            .node(node_id)
            .and_then(|node| node.get_property("operating-points-v2"))
            .and_then(|property| property.get_u32());
        let table_path = table_phandle
            .and_then(|phandle| fdt.get_by_phandle(Phandle::from(phandle)))
            .map(|table| table.path())
            .unwrap_or_default();
        if let Some(phandle) = table_phandle {
            opp_phandle = Some(phandle);
            if let Some(table) = fdt.get_by_phandle(Phandle::from(phandle)) {
                add_provider(
                    &mut providers,
                    phandle,
                    &table_path,
                    false,
                    Vec::new(),
                    None,
                    Vec::new(),
                );
                refs.push(NativeProviderRef::new(
                    "operating-points-v2",
                    phandle,
                    Vec::new(),
                ));
                if let Some(table_node) = fdt.node(table.id()) {
                    for property_name in ["rockchip,grf", "rockchip,dsu-grf"] {
                        if let Some(grf_phandle) = table_node
                            .get_property(property_name)
                            .and_then(|property| property.get_u32())
                        {
                            if let Some(provider) =
                                add_fdt_mmio_provider(fdt, &mut providers, grf_phandle, true, None)
                            {
                                refs.push(NativeProviderRef::new(
                                    property_name,
                                    provider,
                                    Vec::new(),
                                ));
                            } else {
                                unsupported_reasons.push(format!(
                                    "{table_path}:{property_name} provider {grf_phandle:#x} has \
                                     no valid MMIO range"
                                ));
                            }
                        }
                    }
                    if let Some(nvmem) = table_node.get_property("nvmem-cells") {
                        for phandle in nvmem.get_u32_iter() {
                            if let Some(cell) = fdt.get_by_phandle(Phandle::from(phandle)) {
                                let cell_path = cell.path();
                                add_provider(
                                    &mut providers,
                                    phandle,
                                    &cell_path,
                                    false,
                                    Vec::new(),
                                    None,
                                    Vec::new(),
                                );
                                read_only_refs.push(NativeProviderRef::new(
                                    "nvmem-cells",
                                    phandle,
                                    Vec::new(),
                                ));
                                // The cell node itself has no MMIO; protect the
                                // owning OTP/efuse controller and its complete
                                // register window as part of the host control
                                // group as well.
                                if let Some(controller) = nearest_mmio_ancestor(fdt, cell.id())
                                    && let Some(controller_phandle) = fdt
                                        .node(controller)
                                        .and_then(|node| node.get_property("phandle"))
                                        .and_then(|property| property.get_u32())
                                {
                                    if add_fdt_mmio_provider(
                                        fdt,
                                        &mut providers,
                                        controller_phandle,
                                        true,
                                        None,
                                    )
                                    .is_none()
                                    {
                                        unsupported_reasons.push(format!(
                                            "{cell_path} nvmem controller phandle \
                                             {controller_phandle:#x} has no valid MMIO range"
                                        ));
                                    }
                                } else {
                                    unsupported_reasons.push(format!(
                                        "{cell_path} nvmem cell has no MMIO controller ancestor"
                                    ));
                                }
                            } else {
                                unsupported_reasons.push(format!(
                                    "{table_path}:nvmem-cells references missing phandle \
                                     {phandle:#x}"
                                ));
                            }
                        }
                    }
                    if let Some(zone_name) = table_node
                        .get_property("rockchip,pvtm-thermal-zone")
                        .and_then(|property| property.as_str())
                    {
                        let zone_path = format!("/thermal-zones/{zone_name}");
                        if let Some(zone_id) = fdt.get_by_path_id(&zone_path)
                            && let Some(zone_node) = fdt.node(zone_id)
                            && let Some(sensor) = zone_node
                                .get_property("thermal-sensors")
                                .and_then(|property| property.get_u32_iter().next())
                            && let Some(provider) =
                                add_fdt_mmio_provider(fdt, &mut providers, sensor, true, None)
                        {
                            thermal_refs.push(NativeProviderRef::new(
                                "rockchip,pvtm-thermal-zone",
                                provider,
                                Vec::new(),
                            ));
                        } else {
                            unsupported_reasons.push(format!(
                                "{table_path}:rockchip,pvtm-thermal-zone={zone_name} has no \
                                 resolvable thermal sensor provider"
                            ));
                        }
                    }
                }
            }
            let table = fdt
                .get_by_phandle(Phandle::from(phandle))
                .and_then(|table| fdt.node(table.id()));
            let mut opps = table
                .map(|table| parse_opps(fdt, table))
                .unwrap_or_default();
            opps.sort_unstable();
            opps.dedup();
            if opps.is_empty() {
                unsupported_reasons.push(format!(
                    "CPU node {path} OPP table {table_path} has no valid opp-hz entries"
                ));
            }
            for supply in ["cpu-supply", "mem-supply"] {
                if let Some(phandle) = fdt
                    .node(node_id)
                    .and_then(|node| node.get_property(supply))
                    .and_then(|property| property.get_u32())
                {
                    if let Some(regulator) = fdt.get_by_phandle(Phandle::from(phandle)) {
                        let regulator_path = regulator.path();
                        add_provider(
                            &mut providers,
                            phandle,
                            &regulator_path,
                            false,
                            Vec::new(),
                            None,
                            Vec::new(),
                        );
                        refs.push(NativeProviderRef::new(supply, phandle, Vec::new()));
                        if let Some(bus_id) = regulator_bus(fdt, regulator.id())
                            && let Some(bus_node) = fdt.node(bus_id)
                            && let Some(bus_phandle) = bus_node
                                .get_property("phandle")
                                .and_then(|property| property.get_u32())
                        {
                            if let Some(provider) =
                                add_fdt_mmio_provider(fdt, &mut providers, bus_phandle, true, None)
                            {
                                let _ = provider;
                            } else {
                                unsupported_reasons.push(format!(
                                    "{regulator_path} regulator bus {} has no valid MMIO range",
                                    fdt.path_of(bus_id)
                                ));
                            }
                        } else {
                            unsupported_reasons.push(format!(
                                "{regulator_path} has no phandle-identified regulator bus"
                            ));
                        }
                    } else {
                        unsupported_reasons.push(format!(
                            "CPU node {path} {supply} references missing phandle {phandle:#x}"
                        ));
                    }
                }
            }
            // Add the table for grouping; OPP frequencies are per CPU/domain.
        }

        let opps = opp_phandle
            .and_then(|phandle| fdt.get_by_phandle(Phandle::from(phandle)))
            .and_then(|table| fdt.node(table.id()))
            .map(|table| {
                let mut opps = parse_opps(fdt, table);
                opps.sort_unstable();
                opps.dedup();
                opps
            })
            .unwrap_or_default();

        let domain_index = if let Some(index) = domain_groups
            .iter()
            .position(|(domain_clock_id, ..)| *domain_clock_id == clock_id)
        {
            domain_groups[index].1.push(hardware_id);
            if domain_groups[index].2.is_empty() {
                domain_groups[index].2.clone_from(&opps);
            }
            index
        } else {
            domain_groups.push((clock_id, vec![hardware_id], opps.clone(), Vec::new()));
            domain_groups.len() - 1
        };
        all_cpu_ids.push(hardware_id);
        cpu_resources.push(NativeCpuResource {
            hardware_id,
            domain_index,
            provider_refs: refs.clone(),
            opp_frequencies_hz: opps,
        });
        if let Some(group) = domain_groups.get_mut(domain_index)
            && group.3.is_empty()
        {
            group.3 = refs;
        }
    }

    let mut domains = Vec::new();
    for (index, (clock_id, mut hardware_cpu_ids, opp_frequencies_hz, provider_refs)) in
        domain_groups.into_iter().enumerate()
    {
        hardware_cpu_ids.sort_unstable();
        hardware_cpu_ids.dedup();
        domains.push(NativeDomainResource {
            id: DomainId::new(index as u32),
            hardware_cpu_ids,
            opp_frequencies_hz,
            provider_refs,
        });
        let _ = clock_id;
    }
    if all_cpu_ids.is_empty() {
        unsupported_reasons.push("host firmware exposed no usable CPU frequency domain".into());
    }
    // The complete native control group includes every host CPU; the current
    // scheduler requires a non-exclusive shared/housekeeping CPU.
    if all_cpu_ids.len() == fdt_cpu_count(fdt) && !all_cpu_ids.is_empty() {
        unsupported_reasons.push(
            "the native control group covers every host CPU; the existing exclusive CPU lease \
             contract requires a non-exclusive shared housekeeping CPU"
                .into(),
        );
    }

    let mut voltage_domains = Vec::new();
    if let Some((phandle, path)) = discover_sd_vccio_domain(fdt, &mut providers) {
        voltage_domains.push(NativeVoltageDomainResource {
            domain_id: 0,
            name: String::from("vccio_sd_s0"),
            provider_phandle: phandle,
            provider_path: path,
            levels_uv: vec![1_800_000, 3_300_000],
        });
    } else if fdt.iter_node_ids().any(|id| {
        fdt.node(id).is_some_and(|node| {
            node.get_property("regulator-name")
                .and_then(|property| property.as_str())
                == Some("vccio_sd_s0")
        })
    }) {
        unsupported_reasons
            .push("RK806 SD IO regulator vccio_sd_s0 is not a supported two-level provider".into());
    }

    NativePowerResources {
        domains,
        cpus: cpu_resources,
        providers: providers
            .into_iter()
            .map(|mut provider| {
                provider.specifiers.sort();
                provider.specifiers.dedup();
                provider
            })
            .collect(),
        firmware_channels: {
            if input.function_id == 0 || !input.shmem.is_valid() {
                firmware_channels.clear();
                unsupported_reasons.push("SCMI firmware channel identity/shmem is invalid".into());
            }
            firmware_channels
        },
        read_only_refs,
        voltage_domains,
        thermal_refs,
        unsupported: if unsupported_reasons.is_empty() {
            None
        } else {
            Some(unsupported_reasons.join("; "))
        },
    }
}

/// Finds the RK806 SD IO regulator (`vccio_sd_s0`) and registers its protected
/// provider identity. The platform adapter knows the RK806 hardware; AxVM only
/// consumes the generic `NativeVoltageDomainResource`.
fn discover_sd_vccio_domain(
    fdt: &Fdt,
    providers: &mut Vec<NativeProviderResource>,
) -> Option<(u32, String)> {
    let node_id = fdt.iter_node_ids().find(|&id| {
        let Some(node) = fdt.node(id) else {
            return false;
        };
        if node
            .get_property("regulator-name")
            .and_then(|property| property.as_str())
            != Some("vccio_sd_s0")
        {
            return false;
        }
        let min_uv = node
            .get_property("regulator-min-microvolt")
            .and_then(|property| property.get_u32());
        let max_uv = node
            .get_property("regulator-max-microvolt")
            .and_then(|property| property.get_u32());
        if min_uv.is_none_or(|value| value > 1_800_000)
            || max_uv.is_none_or(|value| value < 3_300_000)
        {
            return false;
        }
        nearest_compatible_ancestor(fdt, id, "rockchip,rk806")
    })?;
    let node = fdt.node(node_id)?;
    let phandle = node.get_property("phandle")?.get_u32()?;
    let path = fdt.path_of(node_id);
    add_provider(
        providers,
        phandle,
        &path,
        false,
        Vec::new(),
        None,
        Vec::new(),
    );
    Some((phandle, path))
}

fn nearest_compatible_ancestor(fdt: &Fdt, start: NodeId, compatible: &str) -> bool {
    let mut current = fdt.parent_of(start);
    while let Some(id) = current {
        if fdt
            .node(id)
            .is_some_and(|node| node.compatibles().any(|value| value == compatible))
        {
            return true;
        }
        current = fdt.parent_of(id);
    }
    false
}

fn fdt_cpu_count(fdt: &Fdt) -> usize {
    fdt.get_by_path_id("/cpus")
        .and_then(|id| fdt.node(id))
        .map(|cpus| {
            cpus.children()
                .iter()
                .filter(|child| {
                    fdt.node(**child)
                        .is_some_and(|node| node.name().starts_with("cpu@"))
                })
                .count()
        })
        .unwrap_or(0)
}

fn add_provider(
    providers: &mut Vec<NativeProviderResource>,
    phandle: u32,
    path: &str,
    mutable: bool,
    mmio: Vec<NativeMmioRange>,
    firmware_channel: Option<usize>,
    specifier: Vec<u32>,
) -> u32 {
    let specifiers = if specifier.is_empty() {
        vec![Vec::new()]
    } else {
        vec![specifier]
    };
    if let Some(existing) = providers.iter_mut().find(|item| item.phandle == phandle) {
        if existing.path != path {
            existing.path = String::from(path);
        }
        existing.mutable |= mutable;
        existing.mmio.extend(mmio);
        existing.mmio.sort();
        existing.mmio.dedup();
        if firmware_channel.is_some() {
            existing.firmware_channel = firmware_channel;
        }
        for specifier in specifiers {
            if !existing.specifiers.contains(&specifier) {
                existing.specifiers.push(specifier);
            }
        }
    } else {
        providers.push(NativeProviderResource {
            phandle,
            path: String::from(path),
            mutable,
            mmio,
            specifiers,
            firmware_channel,
        });
    }
    phandle
}

fn add_fdt_mmio_provider(
    fdt: &Fdt,
    providers: &mut Vec<NativeProviderResource>,
    phandle: u32,
    mutable: bool,
    firmware_channel: Option<usize>,
) -> Option<u32> {
    let node = fdt.get_by_phandle(Phandle::from(phandle))?;
    let path = node.path();
    let mut mmio = Vec::new();
    if mutable {
        for reg in node.regs() {
            let size = reg.size?;
            if size != 0 {
                mmio.push(NativeMmioRange::new(reg.address, size));
            }
        }
        if mmio.is_empty() {
            return None;
        }
    }
    Some(add_provider(
        providers,
        phandle,
        &path,
        mutable,
        mmio,
        firmware_channel,
        Vec::new(),
    ))
}

fn nearest_mmio_ancestor(fdt: &Fdt, start: NodeId) -> Option<NodeId> {
    let mut current = fdt.parent_of(start);
    while let Some(id) = current {
        let has_mmio = fdt.view_typed(id).is_some_and(|view| {
            view.regs()
                .into_iter()
                .any(|reg| reg.size.is_some_and(|size| size != 0))
        });
        if has_mmio {
            return Some(id);
        }
        current = fdt.parent_of(id);
    }
    None
}

fn parse_opps(fdt: &Fdt, table: &fdt_edit::Node) -> Vec<u64> {
    let mut opps = Vec::new();
    for child in table.children() {
        let Some(node) = fdt.node(*child) else {
            continue;
        };
        let Some(hz) = node.get_property("opp-hz").and_then(|property| {
            if property.data.len() == 8 {
                property.get_u64()
            } else {
                property.get_u32().map(u64::from)
            }
        }) else {
            continue;
        };
        if hz != 0 {
            opps.push(hz);
        }
    }
    opps
}

fn regulator_bus(fdt: &Fdt, regulator: NodeId) -> Option<NodeId> {
    let mut current = fdt.parent_of(regulator);
    while let Some(id) = current {
        if fdt.view_typed(id).is_some_and(|view| {
            view.regs()
                .into_iter()
                .any(|reg| reg.address != 0 && reg.size.is_some_and(|size| size != 0))
        }) {
            return Some(id);
        }
        current = fdt.parent_of(id);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn board_manifest_is_structurally_complete_and_fails_closed_for_native() {
        let bytes = include_bytes!(
            "../../../../../platforms/axplat-dyn/boards/orangepi-5-plus/hardware/orangepi-5-plus.\
             dtb"
        );
        let fdt = Fdt::from_bytes(bytes).unwrap();
        let manifest = build_manifest(PlatformManifestInput {
            fdt: &fdt,
            scmi_path: "/firmware/scmi",
            scmi_compatible: "arm,scmi-smc",
            function_id: 0x8200_0010,
            shmem: NativeMmioRange::new(0x10f000, 0x100),
            clock_protocol_path: Some("/firmware/scmi/protocol@14"),
        });
        manifest.validate_structure().unwrap();
        assert_eq!(manifest.domains.len(), 3);
        assert_eq!(manifest.cpus.len(), 8);
        assert_eq!(manifest.firmware_channels.len(), 1);
        assert!(manifest.unsupported.is_some());
        assert!(!manifest.is_supported());
        let ranges = manifest.mutable_mmio_ranges();
        assert!(ranges.iter().any(|range| range.base == 0x10f000));
        assert!(ranges.iter().any(|range| range.base == 0xfd880000));
        assert!(ranges.iter().any(|range| range.base == 0xfeb20000));
        assert!(ranges.iter().any(|range| range.base == 0xfec00000));
        assert!(ranges.iter().any(|range| range.base == 0xfecc0000));
        assert!(
            manifest
                .providers
                .iter()
                .any(|provider| provider.path == "/syscon@fd590000" && provider.mutable)
        );
        assert_eq!(manifest.voltage_domains.len(), 1);
        let domain = &manifest.voltage_domains[0];
        assert_eq!(domain.domain_id, 0);
        assert_eq!(domain.name, "vccio_sd_s0");
        assert_eq!(domain.levels_uv, vec![1_800_000, 3_300_000]);
        assert_eq!(
            domain.provider_path,
            "/spi@feb20000/rk806single@0/regulators/PLDO_REG5"
        );
        assert!(
            manifest
                .providers
                .iter()
                .any(|provider| provider.phandle == domain.provider_phandle)
        );
    }
}
