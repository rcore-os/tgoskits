// Copyright 2025 The Axvisor Team
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::{string::String, vec::Vec};

use axdevice_base::InterruptTrigger;
use axvmconfig::GuestConfig;
use fdt_edit::{Fdt, Node, NodeId, Property};
use fdt_raw::RegInfo;
use rdif_cpufreq::native::NativeVoltageDomainResource;

use super::{
    serial::interrupt_controller_phandle,
    tree::{FdtTree, GuestMemorySpec, prop_string},
};
pub(crate) use crate::boot::fdt::device::{
    ResolvedFdtDevice, ResolvedFdtInterrupt, ResolvedFdtProperty,
};
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
use crate::{AxVM, GuestPhysAddr};
use crate::{
    AxVmError, AxVmResult, VMMemoryRegion, ax_err_type,
    machine::GuestSerialFdtInterrupt as FdtInterruptEncoding,
    mediated_regulator::{MEDIATED_REGULATOR_GPIO_SIZE, mediated_regulator_gpio_base},
    native_power::NativePowerGrant,
};

/// Protected-provider and mediated-voltage projection inputs for one guest
/// firmware tree.
pub(crate) struct ProtectedPowerProjection<'a> {
    pub(crate) protected_paths: &'a [String],
    pub(crate) mediated_voltage_domains: Option<&'a [NativeVoltageDomainResource]>,
}

/// Stable identities are scoped to the encoded tree that owns these providers.
#[derive(Debug, Default)]
pub(super) struct ProjectedPower {
    pub(super) domains: Vec<NativeVoltageDomainResource>,
    pub(super) gpio_phandles: Vec<u32>,
}

#[derive(Debug)]
pub(super) struct ProjectedFdt {
    pub(super) bytes: Vec<u8>,
    pub(super) power: ProjectedPower,
}

#[cfg(test)]
pub(crate) fn create_guest_fdt(
    fdt: &Fdt,
    passthrough_device_names: &[String],
    crate_config: &GuestConfig,
    excluded_device_paths: &[String],
    native_power_grant: Option<&NativePowerGrant>,
) -> AxVmResult<Vec<u8>> {
    create_guest_fdt_with_protected_providers(
        fdt,
        passthrough_device_names,
        crate_config,
        excluded_device_paths,
        native_power_grant,
        ProtectedPowerProjection {
            protected_paths: &[],
            mediated_voltage_domains: None,
        },
    )
    .map(|fdt| fdt.bytes)
}

pub(super) fn create_guest_fdt_with_protected_providers(
    fdt: &Fdt,
    passthrough_device_names: &[String],
    crate_config: &GuestConfig,
    excluded_device_paths: &[String],
    native_power_grant: Option<&NativePowerGrant>,
    projection: ProtectedPowerProjection<'_>,
) -> AxVmResult<ProjectedFdt> {
    let phys_cpu_ids = crate_config
        .base
        .phys_cpu_ids
        .as_deref()
        .ok_or_else(|| ax_err_type!(InvalidInput, "phys_cpu_ids is missing"))?;
    let machine_interrupt_providers = fdt
        .iter_node_ids()
        .filter_map(|node_id| {
            let node = fdt.node(node_id)?;
            super::interrupt::is_machine_interrupt_provider(node).then(|| fdt.path_of(node_id))
        })
        .collect::<Vec<_>>();

    let policy = GeneratedNodePolicy {
        fdt,
        passthrough_device_names,
        phys_cpu_ids,
        machine_interrupt_providers: &machine_interrupt_providers,
        excluded_device_paths,
    };
    if let Some(grant) = native_power_grant {
        let root_baseline = crate_config.devices.passthrough.is_empty()
            || crate_config
                .devices
                .passthrough
                .iter()
                .any(|device| device.path == "/");
        if !root_baseline {
            let selectors = crate_config
                .devices
                .passthrough
                .iter()
                .map(|device| device.path.as_str())
                .collect::<Vec<_>>();
            for provider in &grant.resources().providers {
                if !selectors
                    .iter()
                    .any(|selector| super::device::selector_includes_path(selector, &provider.path))
                {
                    return Err(AxVmError::invalid_config(std::format!(
                        "native grant explicit selector is missing provider dependency {}                          ({:#x})",
                        provider.path, provider.phandle
                    )));
                }
            }
        }
    }
    let mut guest_tree = FdtTree::clone_filtered(fdt, |node_id, path, node| {
        policy.should_keep(node_id, path, node)
    })?;
    project_cpu_power_dependencies(&mut guest_tree, native_power_grant)?;
    prune_cpu_references(fdt, &mut guest_tree)?;
    super::disabled::apply(&mut guest_tree, crate_config)?;
    let power = project_protected_power_providers(
        &mut guest_tree,
        Some(fdt),
        projection.protected_paths,
        projection.mediated_voltage_domains,
    )?;
    // With vCPU over-subscription (more guest vCPUs than host physical CPUs)
    // the host FDT does not carry a CPU node for every guest virtual CPU id,
    // so clone the missing ones to keep the guest SMP bootstrap functional.
    guest_tree.ensure_guest_cpu_nodes(fdt, phys_cpu_ids)?;
    if let Some(grant) = native_power_grant {
        validate_granted_cpu_power(&guest_tree, grant)?;
    }
    Ok(ProjectedFdt {
        bytes: guest_tree.finish(),
        power,
    })
}

/// Removes access resources from host-owned power providers and their
/// descriptive descendants in non-owner guest firmware. The nodes remain in
/// the tree so consumer references stay valid, but stage-2 and the device
/// graph never map their physical control windows to the guest.
///
/// Consumer supply links into those providers are removed because a non-owner
/// guest cannot drive a host-owned regulator or PMIC bus. An MMC controller
/// still needs a resolvable, dynamic `vqmmc-supply` for UHS voltage switching:
/// when the guest owns such a consumer and the manifest declares a mediated
/// voltage domain for its protected provider, the consumer is projected onto a
/// standard `regulator-gpio` provider backed by a small memory-mapped GPIO
/// control register. Writes to that register are validated by AxVM and
/// executed by the host regulator driver; the original MMC capabilities remain
/// intact. A protected `vqmmc-supply` without a mediated domain fails closed
/// instead of silently downgrading the guest hardware description.
fn project_protected_power_providers(
    guest: &mut FdtTree,
    host: Option<&Fdt>,
    protected_paths: &[String],
    mediated_voltage_domains: Option<&[NativeVoltageDomainResource]>,
) -> AxVmResult<ProjectedPower> {
    const STRIPPED_PROPERTIES: &[&str] = &[
        "arm,smc-id",
        "assigned-clock-rates",
        "assigned-clocks",
        "clock-names",
        "clocks",
        "dma-ranges",
        "interrupts",
        "interrupts-extended",
        "iommus",
        "method",
        "msi-parent",
        "ranges",
        "reg",
        "shmem",
    ];
    let mut protected_phandles = Vec::new();
    for path in protected_paths {
        let Some(root) = guest.inner().get_by_path_id(path) else {
            continue;
        };
        let mut pending = std::vec![root];
        while let Some(node_id) = pending.pop() {
            let children = guest
                .inner()
                .node(node_id)
                .map(|node| node.children().to_vec())
                .unwrap_or_default();
            pending.extend(children);
            let Some(node) = guest.inner().node(node_id) else {
                continue;
            };
            if let Some(phandle) = node
                .get_property("phandle")
                .or_else(|| node.get_property("linux,phandle"))
                .and_then(|property| property.get_u32())
            {
                protected_phandles.push(phandle);
            }
            let Some(node) = guest.inner_mut().node_mut(node_id) else {
                continue;
            };
            for name in STRIPPED_PROPERTIES {
                node.remove_property(name);
            }
        }
    }
    protected_phandles.sort_unstable();
    protected_phandles.dedup();
    if protected_phandles.is_empty() {
        return Ok(ProjectedPower::default());
    }
    let mut removals = Vec::new();
    let mut vqmmc_consumers = Vec::new();
    for node_id in guest.inner().iter_node_ids() {
        let enabled = super::device::node_enabled(guest.inner(), node_id);
        let Some(node) = guest.inner().node(node_id) else {
            continue;
        };
        for property in node.properties() {
            if !property.name().ends_with("-supply") {
                continue;
            }
            let Some(phandle) = property.get_u32() else {
                continue;
            };
            if protected_phandles.binary_search(&phandle).is_err() {
                continue;
            }
            if property.name() == "vqmmc-supply" && enabled {
                let matches = mediated_voltage_domains
                    .unwrap_or(&[])
                    .iter()
                    .filter(|domain| domain.provider_phandle == phandle)
                    .collect::<Vec<_>>();
                match matches.as_slice() {
                    [domain] => vqmmc_consumers.push((node_id, (*domain).clone())),
                    [] => {
                        return Err(AxVmError::unsupported(
                            "mediate host-owned vqmmc supply",
                            std::format!(
                                "{}: vqmmc-supply references protected provider {phandle:#x} \
                                 without a mediated voltage domain",
                                guest.inner().path_of(node_id)
                            ),
                        ));
                    }
                    _ => {
                        return Err(AxVmError::invalid_config(std::format!(
                            "{}: vqmmc-supply references provider {phandle:#x} described by \
                             multiple mediated voltage domains",
                            guest.inner().path_of(node_id)
                        )));
                    }
                }
            } else {
                removals.push((node_id, String::from(property.name())));
            }
        }
    }
    for (node_id, name) in removals {
        if let Some(node) = guest.inner_mut().node_mut(node_id) {
            node.remove_property(&name);
        }
    }
    if vqmmc_consumers.is_empty() {
        return Ok(ProjectedPower::default());
    }
    let mut assigned = Vec::new();
    for (_, domain) in &vqmmc_consumers {
        if !assigned
            .iter()
            .any(|item: &NativeVoltageDomainResource| item.domain_id == domain.domain_id)
        {
            assigned.push(domain.clone());
        }
    }
    assigned.sort_by_key(|domain| domain.domain_id);
    let mut regulators = Vec::new();
    let mut gpio_phandles = Vec::with_capacity(assigned.len());
    for (index, domain) in assigned.iter().enumerate() {
        let base = mediated_regulator_gpio_base(index);
        let gpio_path = std::format!("/host-mediated-gpio@{base:x}");
        let regulator_path = std::format!("/host-mediated-vqmmc-{}", domain.domain_id);
        for path in [&gpio_path, &regulator_path] {
            if guest.inner().get_by_path_id(path).is_some()
                || host.is_some_and(|tree| tree.get_by_path_id(path).is_some())
            {
                return Err(AxVmError::invalid_config(std::format!(
                    "mediated power provider conflicts with existing firmware node {path}"
                )));
            }
        }
        let gpio_phandle = guest.allocate_phandle()?;
        let gpio = guest.ensure_path(&gpio_path)?;
        guest.set_property(gpio, prop_string("compatible", "wd,mbl-gpio"))?;
        guest.set_property(gpio, prop_string("reg-names", "dat"))?;
        guest
            .inner_mut()
            .view_typed_mut(gpio)
            .ok_or_else(|| ax_err_type!(InvalidData, "mediated GPIO node has no typed view"))?
            .set_regs(&[RegInfo::new(base, Some(MEDIATED_REGULATOR_GPIO_SIZE))]);
        guest.set_property(gpio, Property::new("gpio-controller", Vec::new()))?;
        guest.set_property(gpio, u32_property("#gpio-cells", 2))?;
        guest.set_property(gpio, u32_property("phandle", gpio_phandle))?;

        gpio_phandles.push(gpio_phandle);
        let regulator_phandle = guest.allocate_phandle()?;
        let regulator = guest.ensure_path(&regulator_path)?;
        guest.set_property(regulator, prop_string("compatible", "regulator-gpio"))?;
        guest.set_property(regulator, prop_string("regulator-name", &domain.name))?;
        guest.set_property(
            regulator,
            u32_property("regulator-min-microvolt", domain.levels_uv[0]),
        )?;
        guest.set_property(
            regulator,
            u32_property("regulator-max-microvolt", domain.levels_uv[1]),
        )?;
        let mut gpios = Property::new("gpios", Vec::new());
        gpios.set_u32_ls(&[gpio_phandle, 0, 0]);
        guest.set_property(regulator, gpios)?;
        guest.set_property(regulator, u32_property("gpios-states", 1))?;
        let mut states = Property::new("states", Vec::new());
        states.set_u32_ls(&[domain.levels_uv[0], 0, domain.levels_uv[1], 1]);
        guest.set_property(regulator, states)?;
        guest.set_property(regulator, u32_property("phandle", regulator_phandle))?;
        regulators.push((domain.provider_phandle, regulator_phandle));
    }
    for (consumer, domain) in vqmmc_consumers {
        let phandle = regulators
            .iter()
            .find_map(|(provider, regulator)| {
                (*provider == domain.provider_phandle).then_some(*regulator)
            })
            .ok_or_else(|| {
                ax_err_type!(
                    InvalidData,
                    "mediated vqmmc regulator disappeared during protected supply projection"
                )
            })?;
        let node = guest.inner_mut().node_mut(consumer).ok_or_else(|| {
            ax_err_type!(
                InvalidData,
                "MMC consumer node disappeared during protected supply projection"
            )
        })?;
        let mut supply = Property::new("vqmmc-supply", Vec::new());
        supply.set_u32_ls(&[phandle]);
        node.set_property(supply);
    }
    Ok(ProjectedPower {
        domains: assigned,
        gpio_phandles,
    })
}

const CPU_POWER_PROPERTIES: &[&str] = &[
    "#cooling-cells",
    "clock-names",
    "clocks",
    "cpu-supply",
    "dynamic-power-coefficient",
    "cpu-idle-states",
    "next-level-cache",
    "mem-supply",
    "nvmem-cell-names",
    "nvmem-cells",
    "operating-points",
    "operating-points-v2",
    "rockchip,pvtm-freq",
    "rockchip,pvtm-low-len-sel",
    "rockchip,pvtm-voltage-sel",
];

const ALWAYS_STRIPPED_CPU_PROPERTIES: &[&str] = &["cpu-idle-states", "next-level-cache"];

fn project_cpu_power_dependencies(
    guest: &mut FdtTree,
    grant: Option<&NativePowerGrant>,
) -> AxVmResult {
    let cpu_ids = super::tree::cpu_node_ids(guest.inner()).collect::<Vec<_>>();
    for node_id in cpu_ids {
        let hardware_id = super::tree::cpu_nodes(guest.inner())
            .find_map(|(id, address)| (id == node_id).then_some(address))
            .and_then(|address| usize::try_from(address).ok());
        if let Some(grant) = grant {
            let hardware_id = hardware_id.ok_or_else(|| {
                AxVmError::invalid_config("native CPU node has no valid hardware reg identity")
            })?;
            if !grant.resources().contains_cpu(hardware_id) {
                return Err(ax_err_type!(
                    InvalidData,
                    std::format!(
                        "guest CPU {hardware_id:#x} is not part of the native power grant"
                    )
                ));
            }
        }
        let node = guest.inner_mut().node_mut(node_id).ok_or_else(|| {
            ax_err_type!(InvalidData, "guest CPU node disappeared during filtering")
        })?;
        let keep_power = grant.is_some();
        for name in CPU_POWER_PROPERTIES {
            if !keep_power || ALWAYS_STRIPPED_CPU_PROPERTIES.contains(name) {
                node.remove_property(name);
            }
        }
    }
    Ok(())
}

fn validate_granted_cpu_power(guest: &FdtTree, grant: &NativePowerGrant) -> AxVmResult<()> {
    let fdt = guest.inner();
    let handles = super::references::phandle_index(fdt)?;
    let resources = grant.resources();
    resources.validate().map_err(AxVmError::invalid_config)?;

    let manifest_cpus = resources.all_hardware_cpu_ids();
    let guest_cpus = super::tree::cpu_nodes(fdt)
        .filter_map(|(_, address)| usize::try_from(address).ok())
        .collect::<Vec<_>>();
    for cpu in &manifest_cpus {
        if !guest_cpus.contains(cpu) {
            return Err(AxVmError::invalid_config(std::format!(
                "native grant requires guest CPU {cpu:#x}, but the guest firmware does not \
                 describe it"
            )));
        }
    }

    for provider in &resources.providers {
        let Some(node_id) = handles.get(&provider.phandle).copied() else {
            return Err(AxVmError::invalid_config(format!(
                "native grant is missing provider {:#x} at {}",
                provider.phandle, provider.path
            )));
        };
        if fdt.path_of(node_id) != provider.path {
            return Err(AxVmError::invalid_config(format!(
                "native provider {:#x} resolved to {}, expected {}",
                provider.phandle,
                fdt.path_of(node_id),
                provider.path
            )));
        }
        if !super::device::node_enabled(fdt, node_id) {
            return Err(AxVmError::invalid_config(format!(
                "native provider {} is disabled in guest firmware",
                provider.path
            )));
        }
    }

    let mut pending = super::tree::cpu_node_ids(fdt).collect::<Vec<_>>();
    let mut visited = std::collections::BTreeSet::new();
    while let Some(node_id) = pending.pop() {
        if !visited.insert(node_id) {
            continue;
        }
        let path = fdt.path_of(node_id);
        let node = fdt
            .node(node_id)
            .ok_or_else(|| AxVmError::invalid_config("native power dependency node disappeared"))?;
        for property in node.properties() {
            let name = property.name();
            if !is_power_reference_property(name) {
                continue;
            }
            let Some(offsets) =
                super::references::reference_offsets(fdt, &handles, node_id, property)?
            else {
                continue;
            };
            let cells = property.get_u32_iter().collect::<Vec<_>>();
            for (index, &offset) in offsets.iter().enumerate() {
                let end = offsets.get(index + 1).copied().unwrap_or(cells.len());
                let phandle = cells[offset];
                let specifier = cells[offset + 1..end].to_vec();
                if !resources.provides(phandle, &specifier) {
                    return Err(ax_err_type!(
                        InvalidData,
                        rdif_cpufreq::native::provider_missing_message(phandle, name)
                    ));
                }
                let provider = resources.provider(phandle).ok_or_else(|| {
                    AxVmError::invalid_config(std::format!(
                        "native provider {phandle:#x} is missing"
                    ))
                })?;
                let Some(provider_id) = handles.get(&phandle).copied() else {
                    return Err(AxVmError::invalid_config(std::format!(
                        "{path}:{name} depends on missing provider {} ({phandle:#x})",
                        provider.path
                    )));
                };
                if fdt.path_of(provider_id) != provider.path {
                    return Err(AxVmError::invalid_config(std::format!(
                        "{path}:{name} resolves provider {phandle:#x} to {}, expected {}",
                        fdt.path_of(provider_id),
                        provider.path
                    )));
                }
                if !super::device::node_enabled(fdt, provider_id) {
                    return Err(AxVmError::invalid_config(std::format!(
                        "{path}:{name} depends on disabled provider {}",
                        provider.path
                    )));
                }
                pending.push(provider_id);
            }
        }
    }
    Ok(())
}

fn is_power_reference_property(name: &str) -> bool {
    name == "clocks"
        || name.ends_with("-supply")
        || matches!(
            name,
            "operating-points-v2"
                | "nvmem-cells"
                | "required-opps"
                | "power-domains"
                | "resets"
                | "thermal-sensors"
                | "cooling-device"
        )
}

/// Validates an explicitly supplied firmware description before it is
/// sanitized. Native mode cannot verify that user-supplied firmware matches
/// host physical providers and is always rejected; non-native explicit
/// firmware is sanitized below so its CPU power bindings and host-owned
/// provider access properties are stripped under the same final contract as
/// host-derived firmware.
pub(crate) fn validate_provided_native_power(
    _fdt: &Fdt,
    vm_cfg: &crate::config::AxVMConfig,
) -> AxVmResult<()> {
    if vm_cfg.native_power_grant().is_some() {
        return Err(AxVmError::invalid_config(
            "native CPU DVFS cannot verify a supplied DTB; use host-derived firmware",
        ));
    }
    Ok(())
}

fn is_cpu_power_node(fdt: &Fdt, node_id: NodeId) -> bool {
    let path = fdt.path_of(node_id);
    path.starts_with("/cpus/")
        || fdt.node(node_id).is_some_and(|node| {
            node.name().starts_with("cpu@")
                || node
                    .get_property("device_type")
                    .and_then(|property| property.as_str())
                    == Some("cpu")
        })
}

/// Applies the same CPU power stripping and protected-provider projection to
/// a provided guest tree that host-derived firmware receives. Physical CPU
/// power bindings never grant authority from an untrusted firmware image.
pub(super) fn sanitize_provided_guest_fdt(
    bytes: &[u8],
    vm_cfg: &crate::config::AxVMConfig,
    host: Option<&Fdt>,
) -> AxVmResult<ProjectedFdt> {
    if vm_cfg.native_power_grant().is_some() {
        return Err(AxVmError::invalid_config(
            "native CPU DVFS cannot verify a supplied DTB; use host-derived firmware",
        ));
    }
    let mut tree = FdtTree::from_bytes(bytes)?;
    let cpu_ids = tree
        .inner()
        .iter_node_ids()
        .filter(|&node_id| is_cpu_power_node(tree.inner(), node_id))
        .collect::<Vec<_>>();
    for node_id in cpu_ids {
        if let Some(node) = tree.inner_mut().node_mut(node_id) {
            for name in CPU_POWER_PROPERTIES {
                node.remove_property(name);
            }
        }
    }
    let mut power = ProjectedPower::default();
    if let Some(manifest) = rdif_cpufreq::native::native_power_resources() {
        manifest
            .validate_structure()
            .map_err(AxVmError::invalid_config)?;
        let proxy_available = rdif_cpufreq::native::scmi_proxy().is_some();
        let mut paths = Vec::new();
        for provider in &manifest.providers {
            if provider.firmware_channel.is_some() && proxy_available {
                continue;
            }
            if !paths.contains(&provider.path) {
                paths.push(provider.path.clone());
            }
        }
        if !proxy_available {
            for channel in &manifest.firmware_channels {
                if !channel.node_path.is_empty() && !paths.contains(&channel.node_path) {
                    paths.push(channel.node_path.clone());
                }
            }
        }
        let mediated_voltage_domains = if vm_cfg.uses_passthrough_address_space()
            && rdif_cpufreq::native::voltage_domain_proxy().is_some()
            && !manifest.voltage_domains.is_empty()
        {
            Some(manifest.voltage_domains)
        } else {
            None
        };
        power = project_protected_power_providers(
            &mut tree,
            host,
            &paths,
            mediated_voltage_domains.as_deref(),
        )?;
    }
    Ok(ProjectedFdt {
        bytes: tree.finish(),
        power,
    })
}

struct GeneratedNodePolicy<'a> {
    fdt: &'a Fdt,
    passthrough_device_names: &'a [String],
    phys_cpu_ids: &'a [usize],
    machine_interrupt_providers: &'a [String],
    excluded_device_paths: &'a [String],
}

impl GeneratedNodePolicy<'_> {
    fn should_keep(&self, node_id: NodeId, node_path: &str, node: &Node) -> bool {
        if node.name().starts_with("memory") {
            return false;
        }

        if node_path == "/cpus/cpu-map" || node_path.starts_with("/cpus/cpu-map/") {
            return false;
        }
        if node_path == "/cpus" {
            return true;
        }

        if node_path.starts_with("/cpus/cpu@") {
            return need_cpu_node(self.phys_cpu_ids, self.fdt, node_id, node_path);
        }

        if self
            .machine_interrupt_providers
            .iter()
            .any(|controller| is_path_or_ancestor(node_path, controller))
        {
            return true;
        }

        if node
            .compatibles()
            .any(|compatible| matches!(compatible, "arm,psci" | "arm,psci-0.2" | "arm,psci-1.0"))
        {
            return true;
        }

        if self.excluded_device_paths.iter().any(|path| {
            node_path == path
                || node_path
                    .strip_prefix(path)
                    .is_some_and(|suffix| suffix.starts_with('/'))
        }) {
            return false;
        }

        self.passthrough_device_names
            .iter()
            .any(|device_path| device_path == node_path)
            || is_ancestor_of_passthrough_device(node_path, self.passthrough_device_names)
    }
}

fn is_path_or_ancestor(candidate: &str, path: &str) -> bool {
    candidate == path
        || path
            .strip_prefix(candidate)
            .is_some_and(|suffix| candidate == "/" || suffix.starts_with('/'))
}

/// Removes references to CPU providers or capabilities omitted by projection.
pub(super) fn prune_cpu_references(source: &Fdt, guest: &mut FdtTree) -> AxVmResult {
    let source_handles = super::references::phandle_index(source)?;
    let guest_handles = super::references::phandle_index(guest.inner())?;
    for source_id in source.iter_node_ids() {
        let path = source.path_of(source_id);
        let Some(id) = guest.inner().get_by_path_id(&path) else {
            continue;
        };
        for name in ["interrupts-extended", "cooling-device"] {
            // CPU replacement may rename nodes and strip their properties.
            // Only prune consumers that survived in the destination tree.
            if guest.inner().node(id).unwrap().get_property(name).is_none() {
                continue;
            }
            let Some(property) = source.node(source_id).unwrap().get_property(name) else {
                continue;
            };
            let offsets =
                super::references::reference_offsets(source, &source_handles, source_id, property)?
                    .ok_or_else(|| {
                        ax_err_type!(Unsupported, "CPU projection requires a reference binding")
                    })?;
            let cells = property.get_u32_iter().collect::<Vec<_>>();
            let mut retained = Vec::new();
            for (index, &offset) in offsets.iter().enumerate() {
                let handle = cells[offset];
                let end = offsets.get(index + 1).copied().unwrap_or(cells.len());
                let cpu_provider = source
                    .path_of(source_handles[&handle])
                    .starts_with("/cpus/cpu@");
                let provider_retained = guest_handles.get(&handle).is_some_and(|&provider| {
                    // An execution-only CPU keeps its phandle but no longer
                    // implements the cooling-device binding.
                    !cpu_provider
                        || name != "cooling-device"
                        || guest
                            .inner()
                            .node(provider)
                            .unwrap()
                            .get_property("#cooling-cells")
                            .is_some()
                });
                if provider_retained {
                    retained.extend_from_slice(&cells[offset..end]);
                } else if !cpu_provider {
                    return Err(ax_err_type!(
                        InvalidInput,
                        std::format!(
                            "{path}:{name} loses a non-CPU provider during firmware filtering"
                        )
                    ));
                }
            }
            if retained.len() == cells.len() {
                continue;
            }
            if name == "cooling-device" && retained.is_empty() {
                guest.inner_mut().remove_by_path(&path);
            } else {
                let mut property = Property::new(name, Vec::new());
                property.set_u32_ls(&retained);
                guest.set_property(id, property)?;
            }
        }
    }
    Ok(())
}

fn is_ancestor_of_passthrough_device(node_path: &str, passthrough_device_names: &[String]) -> bool {
    passthrough_device_names.iter().any(|passthrough_path| {
        passthrough_path
            .strip_prefix(node_path)
            .is_some_and(|suffix| suffix.starts_with('/'))
            || node_path == "/"
    })
}

pub(crate) fn need_cpu_node(
    phys_cpu_ids: &[usize],
    fdt: &Fdt,
    node_id: NodeId,
    node_path: &str,
) -> bool {
    let Some(suffix) = node_path.strip_prefix("/cpus/cpu@") else {
        return true;
    };

    let cpu_id = match suffix.find('/') {
        Some(end) => fdt.get_by_path_id(&node_path[..node_path.len() - suffix.len() + end]),
        None => Some(node_id),
    };
    cpu_id
        .and_then(|cpu_id| super::tree::cpu_reg_address(fdt, cpu_id))
        .and_then(|address| usize::try_from(address).ok())
        .is_some_and(|hardware_cpu_id| phys_cpu_ids.contains(&hardware_cpu_id))
}

#[cfg(test)]
fn initrd_range_from_image_config(
    ramdisk: Option<&crate::config::RamdiskInfo>,
) -> Option<(u64, u64)> {
    let ramdisk = ramdisk?;
    let start = ramdisk.load_gpa.as_usize() as u64;
    let size = ramdisk.size? as u64;
    Some((start, start.saturating_add(size)))
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub(crate) fn prepare_fdt(
    bytes: &[u8],
    vm: &AxVM,
    config: &GuestConfig,
) -> AxVmResult<crate::boot::GuestDeviceTree> {
    let patch_runtime = super::selected_guest_fdt_policy().patch_runtime;
    let bytes = patch_runtime(bytes, vm, config)?;
    let address = calculate_dtb_load_addr(vm, bytes.len())?;
    Ok(crate::boot::GuestFdtBuilder::from_bytes(bytes).build(address))
}

pub(crate) struct GuestFdtRuntimePatch<'a> {
    pub(crate) fdt_bytes: &'a [u8],
    pub(crate) memory_regions: &'a [VMMemoryRegion],
    pub(crate) devices: &'a [ResolvedFdtDevice],
    pub(crate) crate_config: &'a GuestConfig,
    pub(crate) serial_profile: crate::machine::GuestSerialProfile,
    pub(crate) serial_identity: Option<&'a crate::machine::GuestSerialFdtIdentity>,
    pub(crate) additional_serials: &'a [crate::machine::GuestSerialProfile],
    pub(crate) gic_profile: Option<&'a crate::machine::GuestGicProfile>,
    pub(crate) plic_profile: Option<&'a crate::machine::GuestPlicProfile>,
    #[cfg(any(target_arch = "aarch64", test))]
    pub(crate) pci_host: Option<&'a crate::boot::fdt::core::pci::GuestPciHost>,
    pub(crate) timer_profile: Option<&'a crate::machine::GuestTimerProfile>,
    pub(crate) initrd_start_size: Option<(u64, u64)>,
    pub(crate) create_chosen: bool,
}

pub(crate) fn patch_guest_fdt_for_runtime(patch: GuestFdtRuntimePatch<'_>) -> AxVmResult<Vec<u8>> {
    let GuestFdtRuntimePatch {
        fdt_bytes,
        memory_regions,
        devices,
        crate_config,
        serial_profile,
        serial_identity,
        additional_serials,
        gic_profile,
        plic_profile,
        #[cfg(any(target_arch = "aarch64", test))]
        pci_host,
        timer_profile,
        initrd_start_size,
        create_chosen,
    } = patch;
    let mut tree = FdtTree::from_bytes(fdt_bytes)?;
    let memory_specs: Vec<_> = memory_regions
        .iter()
        .map(|mem| GuestMemorySpec::new(mem.gpa.as_usize() as u64, mem.size() as u64))
        .collect();
    tree.rebuild_memory_nodes(&memory_specs)?;
    if create_chosen
        || initrd_start_size.is_some()
        || crate_config.kernel.cmdline.is_some()
        || tree.inner().get_by_path_id("/chosen").is_some()
    {
        tree.patch_chosen(initrd_start_size, crate_config.kernel.cmdline.as_deref())?;
    }
    super::interrupt::install_machine_interrupt_controller(
        &mut tree,
        crate_config.base.cpu_num,
        gic_profile,
        plic_profile,
    )?;
    install_resolved_fdt_devices(&mut tree, devices, gic_profile, plic_profile)?;
    super::timer::install_machine_timer(&mut tree, timer_profile)?;
    let preserved_physical_serial_selectors = crate_config
        .devices
        .passthrough
        .iter()
        .map(|device| device.path.clone())
        .collect::<Vec<_>>();
    super::serial::install_machine_serial(
        &mut tree,
        serial_profile,
        serial_identity,
        &preserved_physical_serial_selectors,
    )?;
    for serial in additional_serials {
        super::serial::install_additional_serial(&mut tree, *serial)?;
    }
    #[cfg(any(target_arch = "aarch64", test))]
    super::pci::install_pci_host(&mut tree, pci_host)?;
    super::disabled::validate_runtime(tree.inner(), crate_config)?;
    super::reserved::retain_backed(&mut tree, memory_regions)?;
    tree.validate_phandles()?;
    let bytes = tree.finish();
    Fdt::from_bytes(&bytes).map_err(|error| {
        ax_err_type!(InvalidData, std::format!("invalid patched FDT: {error:?}"))
    })?;
    Ok(bytes)
}

fn install_resolved_fdt_devices(
    tree: &mut FdtTree,
    devices: &[ResolvedFdtDevice],
    gic_profile: Option<&crate::machine::GuestGicProfile>,
    plic_profile: Option<&crate::machine::GuestPlicProfile>,
) -> AxVmResult {
    for device in devices {
        let path = device.registers.first().map_or_else(
            || std::format!("/{}-{}", device.node_name, device.id),
            |(base, _)| std::format!("/{}@{base:x}", device.node_name),
        );
        let node_id = tree.ensure_path(&path)?;
        tree.set_property(
            node_id,
            string_list_property("compatible", &device.compatible),
        )?;
        if !device.registers.is_empty() {
            let registers = device
                .registers
                .iter()
                .map(|(base, size)| RegInfo::new(*base, Some(*size)))
                .collect::<Vec<_>>();
            tree.inner_mut()
                .view_typed_mut(node_id)
                .ok_or_else(|| ax_err_type!(InvalidData, "new configured FDT node is missing"))?
                .set_regs(&registers);
        }
        if !device.interrupts.is_empty() {
            let mut parent = None;
            let mut cells = Vec::new();
            for interrupt in &device.interrupts {
                let binding = fdt_interrupt_binding(tree, *interrupt, gic_profile, plic_profile)?;
                if parent
                    .replace(binding.parent())
                    .is_some_and(|value| value != binding.parent())
                {
                    return Err(crate::AxVmError::invalid_config(std::format!(
                        "device {} uses multiple FDT interrupt parents",
                        device.id
                    )));
                }
                cells.extend_from_slice(binding.cells());
            }
            tree.set_property(
                node_id,
                u32_property(
                    "interrupt-parent",
                    parent.expect("nonempty interrupts have parent"),
                ),
            )?;
            tree.set_property(node_id, u32_list_property("interrupts", &cells))?;
        }
        for property in &device.properties {
            let property = match property {
                ResolvedFdtProperty::Empty(name) => Property::new(name, std::vec![]),
                ResolvedFdtProperty::U32(name, value) => u32_property(name, *value),
                ResolvedFdtProperty::String(name, value) => prop_string(name, value),
            };
            tree.set_property(node_id, property)?;
        }
        info!(
            "Adding resolved virtual-device FDT node {path} for {}",
            device.id
        );
    }
    Ok(())
}

fn string_list_property(name: &str, values: &[String]) -> Property {
    let mut bytes = Vec::new();
    for value in values {
        bytes.extend_from_slice(value.as_bytes());
        bytes.push(0);
    }
    Property::new(name, bytes)
}

fn u32_list_property(name: &str, values: &[u32]) -> Property {
    let mut property = Property::new(name, std::vec![]);
    property.set_u32_ls(values);
    property
}

fn u32_property(name: &str, value: u32) -> Property {
    u32_list_property(name, &[value])
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum FdtInterruptBinding {
    GicSpi { parent: u32, cells: Vec<u32> },
    PlicSource { parent: u32, cells: Vec<u32> },
}

impl FdtInterruptBinding {
    const fn parent(&self) -> u32 {
        match self {
            Self::GicSpi { parent, .. } | Self::PlicSource { parent, .. } => *parent,
        }
    }

    fn cells(&self) -> &[u32] {
        match self {
            Self::GicSpi { cells, .. } => cells,
            Self::PlicSource { cells, .. } => cells,
        }
    }
}

fn fdt_interrupt_binding(
    tree: &mut FdtTree,
    interrupt: ResolvedFdtInterrupt,
    gic_profile: Option<&crate::machine::GuestGicProfile>,
    plic_profile: Option<&crate::machine::GuestPlicProfile>,
) -> AxVmResult<FdtInterruptBinding> {
    let machine_controller = axdevice_base::InterruptControllerId::new(0);
    if interrupt.controller != machine_controller {
        return Err(crate::AxVmError::invalid_config(std::format!(
            "device FDT interrupt controller {} differs from machine controller {}",
            interrupt.controller.value(),
            machine_controller.value()
        )));
    }
    match (gic_profile, plic_profile) {
        (Some(_), None) => {
            let parent = interrupt_controller_phandle(tree, FdtInterruptEncoding::GicSpi)?;
            let spi = interrupt.input.checked_sub(32).ok_or_else(|| {
                ax_err_type!(InvalidData, "resolved interrupt input is not a GIC SPI")
            })?;
            let flags = match interrupt.trigger {
                InterruptTrigger::EdgeTriggered => 1,
                InterruptTrigger::LevelTriggered => 4,
            };
            let mut cells = std::vec![0, spi, flags];
            match tree.interrupt_cells(parent)? {
                3 => {}
                4 => cells.push(0),
                count => {
                    return Err(ax_err_type!(
                        InvalidData,
                        std::format!(
                            "guest GIC uses unsupported {count}-cell interrupt specifiers"
                        )
                    ));
                }
            }
            Ok(FdtInterruptBinding::GicSpi { parent, cells })
        }
        (None, Some(_)) => {
            let parent = interrupt_controller_phandle(tree, FdtInterruptEncoding::PlicSource)?;
            if interrupt.input == 0 {
                return Err(ax_err_type!(
                    InvalidData,
                    "resolved interrupt is not a valid PLIC source"
                ));
            }
            Ok(FdtInterruptBinding::PlicSource {
                parent,
                cells: std::vec![interrupt.input],
            })
        }
        (Some(_), Some(_)) => Err(ax_err_type!(
            InvalidData,
            "device interrupt cannot select between guest GIC and PLIC"
        )),
        (None, None) => Err(ax_err_type!(
            InvalidData,
            "device interrupt requires a guest interrupt controller profile"
        )),
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn calculate_dtb_load_addr(vm: &AxVM, fdt_size: usize) -> AxVmResult<GuestPhysAddr> {
    let main =
        vm.resources.memory_regions.first().ok_or_else(|| {
            ax_err_type!(InvalidInput, "VM has no memory region for DTB placement")
        })?;
    if !main.is_identical()
        && let Some(address) = vm.config().image_config.dtb_load_gpa
    {
        return Ok(address);
    }
    Ok(GuestPhysAddr::from(auto_dtb_address(
        main.gpa.as_usize(),
        main.size(),
        fdt_size,
    )?))
}

#[cfg(any(test, target_arch = "aarch64", target_arch = "riscv64"))]
fn auto_dtb_address(base: usize, size: usize, fdt_size: usize) -> AxVmResult<usize> {
    const MB: usize = 1024 * 1024;
    let end = base.checked_add(size.min(512 * MB)).ok_or_else(|| {
        ax_err_type!(
            InvalidInput,
            "DTB boot window wraps the guest address space"
        )
    })?;
    end.checked_sub(fdt_size)
        .map(|last| last & !(2 * MB - 1))
        .filter(|&address| address >= base)
        .ok_or_else(|| crate::AxVmError::invalid_config("no aligned DTB placement in guest RAM"))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc};

    use axdevice::*;
    use axdevice_base::{
        ControllerInputId, InterruptControllerId, InterruptSharing, InterruptTrigger,
    };
    use axvmconfig::{GuestConfig, GuestDevices, PhysicalDeviceRef};
    use fdt_edit::{Fdt, Node, Property};
    use fdt_raw::RegInfo;

    use super::{
        super::{
            device::find_all_passthrough_devices,
            tree::{FdtTree, prop_string, sanitize_bootargs},
        },
        initrd_range_from_image_config, u32_property,
    };
    use crate::{
        GuestPhysAddr,
        config::{AxVMConfig, AxVMConfigParams, HostDeviceAssignment, PhysCpuList, RamdiskInfo},
        machine::{GuestGicCpuRegion, GuestGicProfile, GuestMmioRegion, GuestPlicProfile},
    };

    #[test]
    fn automatic_dtb_placement_stays_inside_the_boot_window_after_alignment() {
        let place = super::auto_dtb_address;
        assert_eq!(place(0x4000_0000, 0x4000_0000, 4096).unwrap(), 0x5fe0_0000);
        assert!(place(0x4000_1000, 0x10_0000, 4096).is_err());
        assert!(place(0x4000_0000, 4096, 8192).is_err());
    }

    fn prop_u32(name: &str, value: u32) -> Property {
        let mut prop = Property::new(name, std::vec![]);
        prop.set_u32_ls(&[value]);
        prop
    }

    fn test_fdt(dts: &str) -> Fdt {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        let cpus = fdt.add_node(root, Node::new("cpus"));
        fdt.node_mut(cpus)
            .unwrap()
            .set_property(prop_u32("#address-cells", 2));
        fdt.node_mut(cpus)
            .unwrap()
            .set_property(prop_u32("#size-cells", 0));

        for line in dts.lines().map(str::trim).filter(|line| !line.is_empty()) {
            let (name, reg) = line.split_once('=').unwrap();
            let node = fdt.add_node(cpus, Node::new(name));
            let reg = usize::from_str_radix(reg, 16).unwrap();
            fdt.view_typed_mut(node)
                .unwrap()
                .set_regs(&[RegInfo::new(reg as u64, None)]);
        }

        fdt
    }

    fn virtio_device(id: &str, base: u64, input: u32) -> super::ResolvedFdtDevice {
        super::ResolvedFdtDevice {
            id: id.into(),
            node_name: "virtio_mmio".into(),
            compatible: std::vec!["virtio,mmio".into()],
            registers: std::vec![(base, 0x200)],
            interrupts: std::vec![super::ResolvedFdtInterrupt {
                controller: axdevice_base::InterruptControllerId::new(0),
                input,
                trigger: axdevice_base::InterruptTrigger::EdgeTriggered,
            }],
            properties: std::vec![super::ResolvedFdtProperty::Empty("dma-coherent".into())],
        }
    }

    struct PlannedVirtioModel;

    impl DeviceModel for PlannedVirtioModel {
        fn requirements(&self) -> DeviceManagerResult<DeviceRequirements> {
            DeviceRequirements::new()
                .with_mmio(
                    ResourceSlot::new("registers")?,
                    0x200,
                    0x200,
                    ResourceRequest::Auto,
                )?
                .with_wired_irq(
                    ResourceSlot::new("irq")?,
                    InterruptControllerId::new(0),
                    InterruptTrigger::EdgeTriggered,
                    InterruptSharing::Exclusive,
                    ResourceRequest::Auto,
                )
        }

        fn firmware(&self) -> DeviceFirmwareSpec {
            DeviceFirmwareSpec::interfaces(
                Some(std::vec![FdtContributionSpec::Conventional(
                    FdtNodeSpec::new("virtio_mmio")
                        .with_compatible("virtio,mmio")
                        .with_register(ResourceSlot::new("registers").unwrap())
                        .with_interrupt(ResourceSlot::new("irq").unwrap()),
                )]),
                None,
            )
        }

        fn build(
            &self,
            _context: &mut DeviceBuildContext<'_>,
        ) -> DeviceManagerResult<DeviceBundle> {
            unreachable!("FDT resolution test does not build devices")
        }
    }

    #[test]
    fn graph_resolves_one_fdt_node_per_device_instance() {
        let mut builder = DeviceGraphBuilder::new();
        for id in ["blk0", "blk1"] {
            builder
                .add(DeviceNodeSpec::virtual_device(
                    DeviceNodeId::new(id).unwrap(),
                    Arc::new(PlannedVirtioModel),
                ))
                .unwrap();
        }
        let mut pools = ResourcePools::new();
        pools.add_auto_mmio(0x0a00_0000..0x0a00_1000).unwrap();
        pools
            .add_auto_controller_inputs(
                InterruptControllerId::new(0),
                ControllerInputId::new(48)..ControllerInputId::new(50),
            )
            .unwrap();
        let graph = builder.declare().unwrap().resolve(pools).unwrap();

        let devices = crate::boot::fdt::device::resolve_fdt_devices(&graph).unwrap();

        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].registers, [(0x0a00_0000, 0x200)]);
        assert_eq!(devices[0].interrupts[0].input, 48);
        assert_eq!(devices[1].registers, [(0x0a00_0200, 0x200)]);
        assert_eq!(devices[1].interrupts[0].input, 49);
    }

    fn gic_profile(phandle: u32) -> GuestGicProfile {
        GuestGicProfile {
            compatible: "arm,gic-400".into(),
            node_path: "/interrupt-controller@8000000".into(),
            node_phandle: Some(phandle),
            distributor: GuestMmioRegion {
                base: 0x0800_0000,
                length: 0x1000,
            },
            cpu_region: GuestGicCpuRegion::CpuInterface(GuestMmioRegion {
                base: 0x0801_0000,
                length: 0x2000,
            }),
            its: std::vec![],
        }
    }

    fn install_gic_provider(tree: &mut FdtTree, phandle: u32, interrupt_cells: u32) {
        let controller = tree.ensure_path("/interrupt-controller@8000000").unwrap();
        tree.set_property(
            controller,
            Property::new("interrupt-controller", std::vec![]),
        )
        .unwrap();
        tree.set_property(controller, prop_string("compatible", "arm,gic-400"))
            .unwrap();
        tree.set_property(controller, prop_u32("phandle", phandle))
            .unwrap();
        tree.set_property(controller, prop_u32("#interrupt-cells", interrupt_cells))
            .unwrap();
    }

    fn install_plic_provider(tree: &mut FdtTree) {
        let controller = tree
            .ensure_path("/soc/interrupt-controller@c000000")
            .unwrap();
        tree.set_property(
            controller,
            Property::new("interrupt-controller", std::vec![]),
        )
        .unwrap();
        tree.set_property(controller, prop_string("compatible", "riscv,plic0"))
            .unwrap();
        tree.set_property(controller, prop_u32("phandle", 9))
            .unwrap();
        tree.set_property(controller, prop_u32("#interrupt-cells", 1))
            .unwrap();
    }

    fn plic_profile(phandle: u32) -> GuestPlicProfile {
        GuestPlicProfile {
            node_path: "/soc/interrupt-controller@c000000".into(),
            node_phandle: Some(phandle),
            base: 0x0c00_0000,
            length: 0x60_0000,
        }
    }

    #[test]
    fn resolved_device_uses_guest_plic_identity_and_one_cell_interrupt() {
        let mut tree = FdtTree::new();
        install_plic_provider(&mut tree);
        super::install_resolved_fdt_devices(
            &mut tree,
            &[virtio_device("device0", 0x0a00_0000, 48)],
            None,
            Some(&plic_profile(99)),
        )
        .unwrap();
        let node = tree.inner().get_by_path("/virtio_mmio@a000000").unwrap();

        assert_eq!(
            node.as_node()
                .get_property("interrupt-parent")
                .unwrap()
                .get_u32(),
            Some(9)
        );
        assert_eq!(
            node.as_node()
                .get_property("interrupts")
                .unwrap()
                .get_u32_iter()
                .collect::<std::vec::Vec<_>>(),
            [48]
        );
    }

    #[test]
    fn resolved_device_uses_guest_gic_identity_and_three_cell_interrupt() {
        let mut tree = FdtTree::new();
        install_gic_provider(&mut tree, 7, 3);
        super::install_resolved_fdt_devices(
            &mut tree,
            &[virtio_device("device0", 0x0a00_0000, 48)],
            Some(&gic_profile(99)),
            None,
        )
        .unwrap();
        let node = tree.inner().get_by_path("/virtio_mmio@a000000").unwrap();

        assert_eq!(
            node.as_node()
                .get_property("interrupt-parent")
                .unwrap()
                .get_u32(),
            Some(7)
        );
        assert_eq!(
            node.as_node()
                .get_property("interrupts")
                .unwrap()
                .get_u32_iter()
                .collect::<std::vec::Vec<_>>(),
            [0, 16, 1]
        );
    }

    #[test]
    fn fdt_rejects_interrupt_controller_not_owned_by_machine_profile() {
        let mut tree = FdtTree::new();
        let mut device = virtio_device("virtblk0", 0x0a00_0200, 49);
        device.interrupts[0].controller = InterruptControllerId::new(1);

        let error =
            super::install_resolved_fdt_devices(&mut tree, &[device], Some(&gic_profile(7)), None)
                .unwrap_err();

        assert!(error.to_string().contains("interrupt controller"));
    }

    #[test]
    fn initrd_range_requires_both_address_and_size() {
        assert_eq!(
            initrd_range_from_image_config(Some(&RamdiskInfo {
                load_gpa: GuestPhysAddr::from(0xa000_0000usize),
                size: None,
            })),
            None
        );
        assert_eq!(
            initrd_range_from_image_config(Some(&RamdiskInfo {
                load_gpa: GuestPhysAddr::from(0xa000_0000usize),
                size: Some(0x1234),
            })),
            Some((0xa000_0000, 0xa000_1234))
        );
    }

    #[test]
    fn sanitize_bootargs_enables_auto_repair_for_block_roots() {
        let bootargs = "root=/dev/mmcblk0p2 rw console=ttyS2,1500000 rootwait rootfstype=ext4";

        assert_eq!(
            sanitize_bootargs(bootargs),
            "root=/dev/mmcblk0p2 rw console=ttyS2,1500000 rootwait rootfstype=ext4 fsck.repair=yes"
        );
    }

    #[test]
    fn sanitize_bootargs_preserves_existing_fsck_policy() {
        let bootargs =
            "root=/dev/mmcblk0p2 ro rootwait rootfstype=ext4 fsckfix rdinit=/init root=/dev/ram0";

        assert_eq!(
            sanitize_bootargs(bootargs),
            "root=/dev/mmcblk0p2 ro rootwait rootfstype=ext4 fsckfix"
        );
    }

    fn runtime_controller_fixture() -> (
        Vec<u8>,
        Option<crate::machine::GuestGicProfile>,
        Option<crate::machine::GuestPlicProfile>,
    ) {
        let machine = crate::machine::current_machine_profile(1);
        let mut tree = FdtTree::new();
        let (gic, plic, path, compatible, cells) = if let Some(mut plic) = machine.plic {
            plic.node_phandle = Some(7);
            let path = plic.node_path.clone();
            (None, Some(plic), path, "riscv,plic0", 1)
        } else {
            let gic = gic_profile(7);
            let path = gic.node_path.clone();
            (Some(gic), None, path, "arm,gic-v3", 4)
        };
        let intc = tree.ensure_path(&path).unwrap();
        tree.set_property(intc, prop_string("compatible", compatible))
            .unwrap();
        tree.set_property(intc, Property::new("interrupt-controller", std::vec![]))
            .unwrap();
        tree.set_property(intc, u32_property("#interrupt-cells", cells))
            .unwrap();
        (tree.finish(), gic, plic)
    }

    #[test]
    fn runtime_patch_can_leave_missing_chosen_for_host_copy() {
        let (dtb, gic, plic) = runtime_controller_fixture();
        let cfg = GuestConfig::default();

        // A port UART has no FDT stdout node; isolate the chosen creation policy
        // from the MMIO console's independent requirement to publish stdout.
        let serial = crate::machine::GuestSerialProfile {
            model: crate::machine::GuestSerialModel::Uart16550,
            transport: crate::machine::GuestSerialTransport::Port {
                base: 0x3f8,
                length: 8,
            },
            irq: 4,
            clock_hz: 1_843_200,
        };
        let patched = super::patch_guest_fdt_for_runtime(super::GuestFdtRuntimePatch {
            fdt_bytes: &dtb,
            memory_regions: &[],
            devices: &[],
            crate_config: &cfg,
            serial_profile: serial,
            serial_identity: None,
            additional_serials: &[],
            gic_profile: gic.as_ref(),
            plic_profile: plic.as_ref(),
            pci_host: None,
            timer_profile: None,
            initrd_start_size: None,
            create_chosen: false,
        })
        .unwrap();
        let reparsed = Fdt::from_bytes(&patched).unwrap();

        assert!(reparsed.get_by_path_id("/chosen").is_none());

        let patched = super::patch_guest_fdt_for_runtime(super::GuestFdtRuntimePatch {
            fdt_bytes: &dtb,
            memory_regions: &[],
            devices: &[],
            crate_config: &cfg,
            serial_profile: serial,
            serial_identity: None,
            additional_serials: &[],
            gic_profile: gic.as_ref(),
            plic_profile: plic.as_ref(),
            pci_host: None,
            timer_profile: None,
            initrd_start_size: None,
            create_chosen: true,
        })
        .unwrap();
        let reparsed = Fdt::from_bytes(&patched).unwrap();

        assert!(reparsed.get_by_path_id("/chosen").is_some());
    }

    #[test]
    fn runtime_patch_installs_pci_host_before_disabled_validation() {
        let (dtb, gic, plic) = runtime_controller_fixture();
        let pci_host = super::super::pci::GuestPciHost::new(
            (0x0b00_0000, 0x10_0000),
            (0x0c00_0000, 0x0400_0000),
        )
        .unwrap();
        let serial = crate::machine::GuestSerialProfile {
            model: crate::machine::GuestSerialModel::Uart16550,
            transport: crate::machine::GuestSerialTransport::Port {
                base: 0x3f8,
                length: 8,
            },
            irq: 4,
            clock_hz: 1_843_200,
        };
        let cfg = GuestConfig::default();
        let patched = super::patch_guest_fdt_for_runtime(super::GuestFdtRuntimePatch {
            fdt_bytes: &dtb,
            memory_regions: &[],
            devices: &[],
            crate_config: &cfg,
            serial_profile: serial,
            serial_identity: None,
            additional_serials: &[],
            gic_profile: gic.as_ref(),
            plic_profile: plic.as_ref(),
            pci_host: Some(&pci_host),
            timer_profile: None,
            initrd_start_size: None,
            create_chosen: false,
        })
        .unwrap();
        let reparsed = Fdt::from_bytes(&patched).unwrap();
        assert!(reparsed.get_by_path_id("/pci@b000000").is_some());

        let mut disabled_cfg = GuestConfig::default();
        disabled_cfg.devices.disabled.push(PhysicalDeviceRef {
            path: "/pci@b000000".into(),
        });
        let error = super::patch_guest_fdt_for_runtime(super::GuestFdtRuntimePatch {
            fdt_bytes: &dtb,
            memory_regions: &[],
            devices: &[],
            crate_config: &disabled_cfg,
            serial_profile: serial,
            serial_identity: None,
            additional_serials: &[],
            gic_profile: gic.as_ref(),
            plic_profile: plic.as_ref(),
            pci_host: Some(&pci_host),
            timer_profile: None,
            initrd_start_size: None,
            create_chosen: false,
        })
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("machine device installation conflicts with disabled path /pci@b000000")
        );
    }

    #[test]
    fn runtime_patch_emits_resolved_mmio_device_and_interrupt() {
        let (dtb, gic, plic) = runtime_controller_fixture();
        let cfg = GuestConfig::default();
        let devices = std::vec![super::ResolvedFdtDevice {
            id: "sensor0".into(),
            node_name: "test-sensor".into(),
            compatible: std::vec!["axvisor,test-sensor".into()],
            registers: std::vec![(0xbff0_0000, 0x1_0000)],
            interrupts: std::vec![super::ResolvedFdtInterrupt {
                controller: axdevice_base::InterruptControllerId::new(0),
                input: 60,
                trigger: axdevice_base::InterruptTrigger::EdgeTriggered,
            }],
            properties: std::vec![
                super::ResolvedFdtProperty::String("status".into(), "okay".into()),
                super::ResolvedFdtProperty::U32("sample-count".into(), 16),
            ],
        }];
        let serial = crate::machine::current_machine_profile(1).serial;

        let patched = super::patch_guest_fdt_for_runtime(super::GuestFdtRuntimePatch {
            fdt_bytes: &dtb,
            memory_regions: &[],
            devices: &devices,
            crate_config: &cfg,
            serial_profile: serial,
            serial_identity: None,
            additional_serials: &[],
            gic_profile: gic.as_ref(),
            plic_profile: plic.as_ref(),
            pci_host: None,
            timer_profile: None,
            initrd_start_size: None,
            create_chosen: false,
        })
        .unwrap();
        let reparsed = Fdt::from_bytes(&patched).unwrap();
        let node_id = reparsed.get_by_path_id("/test-sensor@bff00000").unwrap();
        let node = reparsed.node(node_id).unwrap();
        let typed_node = reparsed.view_typed(node_id).unwrap();

        assert_eq!(
            node.get_property("compatible").unwrap().as_str(),
            Some("axvisor,test-sensor")
        );
        assert_eq!(typed_node.regs()[0].address, 0xbff0_0000);
        assert_eq!(typed_node.regs()[0].size, Some(0x1_0000));
        assert_eq!(
            node.get_property("sample-count").unwrap().get_u32(),
            Some(16)
        );
        assert_eq!(
            node.get_property("interrupt-parent").unwrap().get_u32(),
            Some(7)
        );
        assert_eq!(
            node.get_property("interrupts")
                .unwrap()
                .get_u32_iter()
                .collect::<std::vec::Vec<_>>(),
            if plic.is_some() {
                std::vec![60]
            } else {
                std::vec![0, 28, 1, 0]
            }
        );
    }

    #[test]
    fn generated_fdt_filters_cpu_nodes_by_hardware_identity() {
        let fdt = test_fdt("cpu@0=200\ncpu@100=0\ncpu@101=100");
        let mut cfg = GuestConfig {
            base: axvmconfig::VMBaseConfig {
                phys_cpu_ids: Some(std::vec![0x100]),
                ..Default::default()
            },
            ..Default::default()
        };
        let dtb = super::create_guest_fdt(&fdt, &[], &cfg, &[], None).unwrap();
        let reparsed = Fdt::from_bytes(&dtb).unwrap();

        assert!(reparsed.get_by_path_id("/cpus/cpu@101").is_some());
        assert!(reparsed.get_by_path_id("/cpus/cpu@0").is_none());
        assert!(reparsed.get_by_path_id("/cpus/cpu@100").is_none());

        // The retained cpu@101 already names hardware ID 0x100. Cloning
        // another vCPU with that path would hide one of the two CPUs.
        cfg.base.cpu_num = 2;
        cfg.base.phys_cpu_ids = Some(std::vec![0x100, 0x101]);
        cfg.base.phys_cpu_sets = Some(std::vec![1, 1]);
        assert!(matches!(
            super::create_guest_fdt(&fdt, &[], &cfg, &[], None),
            Err(crate::AxVmError::InvalidConfig { detail }) if detail.contains("/cpus/cpu@101")
        ));
    }

    #[test]
    fn generated_fdt_exclusion_overrides_default_root_passthrough() {
        let mut host = test_fdt("cpu@0=0");
        let soc = host.add_node(host.root_id(), Node::new("soc"));
        let pci = host.add_node(soc, Node::new("pci@30000000"));
        host.add_node(pci, Node::new("nvme@0"));
        host.add_node(soc, Node::new("virtio_mmio@10001000"));
        let vm_cfg = AxVMConfig::new(AxVMConfigParams {
            phys_cpu_ls: PhysCpuList::new(1, Some(std::vec![0]), None),
            pass_through_devices: std::vec![HostDeviceAssignment {
                name: "/".into(),
                ..Default::default()
            }],
            excluded_devices: std::vec![std::vec!["/soc/pci@30000000".into()]],
            ..Default::default()
        });
        let passthrough_devices = find_all_passthrough_devices(&vm_cfg, &host, &[]).unwrap();
        let excluded_device_paths = vm_cfg
            .excluded_devices()
            .iter()
            .flatten()
            .cloned()
            .collect::<Vec<_>>();

        let cfg = GuestConfig {
            base: axvmconfig::VMBaseConfig {
                phys_cpu_ids: Some(std::vec![0]),
                ..Default::default()
            },
            ..Default::default()
        };

        let dtb = super::create_guest_fdt(
            &host,
            &passthrough_devices,
            &cfg,
            &excluded_device_paths,
            None,
        )
        .unwrap();
        let guest = Fdt::from_bytes(&dtb).unwrap();

        assert!(guest.get_by_path_id("/soc").is_some());
        assert!(guest.get_by_path_id("/soc/virtio_mmio@10001000").is_some());
        assert!(guest.get_by_path_id("/soc/pci@30000000").is_none());
        assert!(guest.get_by_path_id("/soc/pci@30000000/nvme@0").is_none());
    }

    #[test]
    fn generated_fdt_removes_explicitly_disabled_passthrough_subtrees() {
        let mut fdt = test_fdt("cpu@0=0");
        let soc = fdt.add_node(fdt.root_id(), Node::new("soc"));
        let pci = fdt.add_node(soc, Node::new("pci@30000000"));
        fdt.add_node(pci, Node::new("nvme@0"));
        fdt.add_node(soc, Node::new("virtio_mmio@10001000"));
        let cfg = GuestConfig {
            base: axvmconfig::VMBaseConfig {
                phys_cpu_ids: Some(std::vec![0]),
                ..Default::default()
            },
            devices: GuestDevices {
                disabled: std::vec![PhysicalDeviceRef {
                    path: "/soc/pci@30000000".into(),
                }],
                ..Default::default()
            },
            ..Default::default()
        };
        let selected = std::vec![
            "/soc/pci@30000000".into(),
            "/soc/pci@30000000/nvme@0".into(),
            "/soc/virtio_mmio@10001000".into(),
        ];
        let excluded = cfg
            .devices
            .disabled
            .iter()
            .map(|device| device.path.clone())
            .collect::<std::vec::Vec<_>>();

        let dtb = super::create_guest_fdt(&fdt, &selected, &cfg, &excluded, None).unwrap();
        let guest = Fdt::from_bytes(&dtb).unwrap();

        assert!(guest.get_by_path_id("/soc/pci@30000000").is_none());
        assert!(guest.get_by_path_id("/soc/virtio_mmio@10001000").is_some());
    }

    #[test]
    fn generated_fdt_selects_peripheral_interrupt_controllers_by_configuration() {
        let mut fdt = test_fdt("cpu@0=0");
        let root = fdt.root_id();
        let (compatible, specifier): (&str, &[u32]) = if cfg!(target_arch = "aarch64") {
            ("arm,gic-v3", &[0, 45, 4])
        } else {
            ("riscv,plic0", &[45])
        };
        for (name, compatible) in [
            ("machine", compatible),
            ("interrupt-controller@1000", "brcm,bcm2711-l2-intc"),
            ("peripheral", "example,gic-peripheral"),
        ] {
            let id = fdt.add_node(root, Node::new(name));
            fdt.node_mut(id)
                .unwrap()
                .set_property(super::super::tree::prop_string("compatible", compatible));
            fdt.node_mut(id)
                .unwrap()
                .set_property(Property::new("interrupt-controller", std::vec![]));
        }
        let machine = fdt.get_by_path_id("/machine").unwrap();
        fdt.node_mut(machine)
            .unwrap()
            .set_property(prop_u32("phandle", 9));
        fdt.node_mut(machine)
            .unwrap()
            .set_property(prop_u32("#interrupt-cells", specifier.len() as u32));
        let peripheral = fdt.get_by_path_id("/interrupt-controller@1000").unwrap();
        fdt.node_mut(peripheral)
            .unwrap()
            .set_property(prop_u32("interrupt-parent", 9));
        let mut interrupts = Property::new("interrupts", std::vec![]);
        interrupts.set_u32_ls(specifier);
        fdt.node_mut(peripheral).unwrap().set_property(interrupts);
        let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
            pass_through_devices: std::vec![HostDeviceAssignment {
                name: "/interrupt-controller@1000".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        super::super::parser::parse_vm_interrupt(
            &mut vm_cfg,
            &GuestConfig::default(),
            fdt.encode().as_ref(),
            None,
        )
        .unwrap();
        assert!(
            vm_cfg
                .pass_through_irqs()
                .iter()
                .any(|irq| irq.source == 45)
        );
        let mut cfg = GuestConfig::default();
        cfg.base.phys_cpu_ids = Some(std::vec![0]);
        let paths: [std::string::String; 2] =
            ["/interrupt-controller@1000".into(), "/peripheral".into()];
        let bytes = super::create_guest_fdt(&fdt, &[], &cfg, &[], None).unwrap();
        let guest = Fdt::from_bytes(&bytes).unwrap();
        assert!(guest.get_by_path_id("/machine").is_some());
        for path in &paths {
            assert!(guest.get_by_path_id(path).is_none());
        }
        let bytes = super::create_guest_fdt(&fdt, &paths, &cfg, &[], None).unwrap();
        let guest = Fdt::from_bytes(&bytes).unwrap();
        for path in &paths {
            assert!(guest.get_by_path_id(path).is_some());
            cfg.devices
                .disabled
                .push(PhysicalDeviceRef { path: path.clone() });
        }
        let bytes = super::create_guest_fdt(&fdt, &paths, &cfg, &paths, None).unwrap();
        let guest = Fdt::from_bytes(&bytes).unwrap();
        for path in &paths {
            assert!(guest.get_by_path_id(path).is_none());
        }
        cfg.devices.disabled.push(PhysicalDeviceRef {
            path: "/machine".into(),
        });
        assert!(super::create_guest_fdt(&fdt, &paths, &cfg, &paths, None).is_err());
    }

    #[test]
    fn generated_fdt_keeps_psci_firmware_node() {
        let mut fdt = test_fdt("cpu@0=0");
        let psci = fdt.add_node(fdt.root_id(), Node::new("psci"));
        let mut compatible = Property::new("compatible", std::vec![]);
        compatible.set_string("arm,psci-0.2");
        fdt.node_mut(psci).unwrap().set_property(compatible);

        let cfg = GuestConfig {
            base: axvmconfig::VMBaseConfig {
                phys_cpu_ids: Some(std::vec![0]),
                ..Default::default()
            },
            ..Default::default()
        };
        let dtb = super::create_guest_fdt(&fdt, &[], &cfg, &[], None).unwrap();
        let reparsed = Fdt::from_bytes(&dtb).unwrap();

        assert!(reparsed.get_by_path_id("/psci").is_some());
    }

    #[test]
    fn generated_fdt_keeps_the_host_interrupt_controller_for_a_virtual_machine() {
        let mut fdt = test_fdt("cpu@0=0\ncpu@1=1");
        for (cpu_path, phandle) in [("/cpus/cpu@0", 8), ("/cpus/cpu@1", 6)] {
            let cpu = fdt.get_by_path_id(cpu_path).unwrap();
            let intc = fdt.add_node(cpu, Node::new("interrupt-controller"));
            fdt.node_mut(intc)
                .unwrap()
                .set_property(prop_u32("#interrupt-cells", 1));
            fdt.node_mut(intc)
                .unwrap()
                .set_property(Property::new("interrupt-controller", std::vec![]));
            fdt.node_mut(intc)
                .unwrap()
                .set_property(prop_u32("phandle", phandle));
        }
        let root = fdt.root_id();
        let soc = fdt.add_node(root, Node::new("soc"));
        let plic = fdt.add_node(soc, Node::new("plic@c000000"));
        let mut compatible = Property::new("compatible", std::vec![]);
        compatible.set_string("riscv,plic0");
        fdt.node_mut(plic).unwrap().set_property(compatible);
        fdt.node_mut(plic)
            .unwrap()
            .set_property(Property::new("interrupt-controller", std::vec![]));
        fdt.node_mut(plic)
            .unwrap()
            .set_property(prop_u32("phandle", 9));
        let mut contexts = Property::new("interrupts-extended", std::vec![]);
        contexts.set_u32_ls(&[8, 11, 8, 9, 6, 11, 6, 9]);
        fdt.node_mut(plic).unwrap().set_property(contexts);
        let its = fdt.add_node(root, Node::new("its@8080000"));
        let mut compatible = Property::new("compatible", std::vec![]);
        compatible.set_string("arm,gic-v3-its");
        fdt.node_mut(its).unwrap().set_property(compatible);
        fdt.node_mut(its)
            .unwrap()
            .set_property(Property::new("msi-controller", std::vec![]));

        let cfg = GuestConfig {
            base: axvmconfig::VMBaseConfig {
                phys_cpu_ids: Some(std::vec![0]),
                ..Default::default()
            },
            ..Default::default()
        };
        let dtb = super::create_guest_fdt(&fdt, &[], &cfg, &[], None).unwrap();
        let reparsed = Fdt::from_bytes(&dtb).unwrap();
        let plic = reparsed.get_by_path("/soc/plic@c000000").unwrap();
        assert!(reparsed.get_by_path_id("/its@8080000").is_some());

        assert_eq!(
            plic.as_node().get_property("phandle").unwrap().get_u32(),
            Some(9)
        );
        assert_eq!(
            plic.as_node()
                .get_property("interrupts-extended")
                .unwrap()
                .get_u32_iter()
                .collect::<std::vec::Vec<_>>(),
            [8, 11, 8, 9]
        );
    }

    #[test]
    fn orangepi_5_plus_guest_fdt_does_not_expose_host_cpu_power_controls() {
        let host = Fdt::from_bytes(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../platforms/axplat-dyn/boards/orangepi-5-plus/hardware/orangepi-5-plus.dtb"
        )))
        .unwrap();
        let vm_cfg = AxVMConfig::new(AxVMConfigParams {
            phys_cpu_ls: PhysCpuList::new(1, Some(std::vec![0]), None),
            pass_through_devices: std::vec![HostDeviceAssignment {
                name: "/".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        let passthrough_devices = find_all_passthrough_devices(&vm_cfg, &host, &[]).unwrap();
        let cfg = GuestConfig {
            base: axvmconfig::VMBaseConfig {
                phys_cpu_ids: Some(std::vec![0]),
                ..Default::default()
            },
            ..Default::default()
        };

        let dtb = super::create_guest_fdt(&host, &passthrough_devices, &cfg, &[], None).unwrap();
        let guest = Fdt::from_bytes(&dtb).unwrap();
        // Resource extraction reparses the filtered firmware before installing devices.
        find_all_passthrough_devices(&vm_cfg, &guest, &[]).unwrap();
        let cpu = guest.get_by_path("/cpus/cpu@0").unwrap().as_node();

        for property_name in [
            "#cooling-cells",
            "clocks",
            "cpu-supply",
            "dynamic-power-coefficient",
            "mem-supply",
            "nvmem-cells",
            "operating-points-v2",
        ] {
            assert!(
                cpu.get_property(property_name).is_none(),
                "host CPU control property {property_name} leaked into guest FDT"
            );
        }
    }

    /// Builds a host FDT that advertises its CPUs with `phandle` and a
    /// `/cpus/cpu-map` referencing them.
    fn host_fdt_with_cpu_map_phandles() -> Fdt {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        let cpus = fdt.add_node(root, Node::new("cpus"));
        fdt.node_mut(cpus)
            .unwrap()
            .set_property(prop_u32("#address-cells", 1));
        fdt.node_mut(cpus)
            .unwrap()
            .set_property(prop_u32("#size-cells", 0));
        let cpu_map = fdt.add_node(cpus, Node::new("cpu-map"));

        for (cluster_name, cpu_name, reg, phandle) in [
            ("cluster0", "cpu@0", 0u64, 7u32),
            ("cluster1", "cpu@100", 0x100, 8),
        ] {
            let cluster = fdt.add_node(cpu_map, Node::new(cluster_name));
            let core = fdt.add_node(cluster, Node::new("core0"));
            fdt.node_mut(core)
                .unwrap()
                .set_property(prop_u32("cpu", phandle));

            let cpu = fdt.add_node(cpus, Node::new(cpu_name));
            let node = fdt.node_mut(cpu).unwrap();
            node.set_property(prop_string("device_type", "cpu"));
            node.set_property(prop_string("enable-method", "psci"));
            node.set_property(prop_u32("phandle", phandle));
            fdt.view_typed_mut(cpu)
                .unwrap()
                .set_regs(&[RegInfo::new(reg, None)]);
        }

        fdt
    }

    fn phandle_owners(fdt: &Fdt) -> std::vec::Vec<(u32, std::string::String)> {
        fdt.iter_node_ids()
            .filter_map(|node_id| {
                let node = fdt.node(node_id)?;
                let phandle = node
                    .get_property("phandle")
                    .or_else(|| node.get_property("linux,phandle"))
                    .and_then(Property::get_u32)?;
                Some((phandle, fdt.path_of(node_id)))
            })
            .collect()
    }

    fn cpu_phandle(fdt: &Fdt, path: &str) -> u32 {
        fdt.get_by_path(path)
            .unwrap_or_else(|| panic!("{path} is missing"))
            .as_node()
            .get_property("phandle")
            .and_then(Property::get_u32)
            .unwrap_or_else(|| panic!("{path} has no phandle"))
    }

    #[test]
    fn generated_fdt_over_subscription_keeps_cpu_phandles_unique_and_drops_host_cpu_map() {
        let host = host_fdt_with_cpu_map_phandles();
        let cfg = GuestConfig {
            base: axvmconfig::VMBaseConfig {
                phys_cpu_ids: Some(std::vec![0, 1, 2]),
                ..Default::default()
            },
            ..Default::default()
        };

        let dtb = super::create_guest_fdt(&host, &[], &cfg, &[], None).unwrap();
        let guest = Fdt::from_bytes(&dtb).unwrap();

        // `cpu@1` and `cpu@2` have no host CPU node, so they are cloned from
        // `cpu@0` and must not inherit its phandle.
        let mut seen = BTreeMap::new();
        for (phandle, path) in phandle_owners(&guest) {
            let previous = seen.insert(phandle, path.clone());
            assert!(
                previous.is_none(),
                "phandle {phandle:#x} is defined by both {previous:?} and {path}"
            );
        }
        assert_eq!(cpu_phandle(&guest, "/cpus/cpu@0"), 7);
        let first = cpu_phandle(&guest, "/cpus/cpu@1");
        let second = cpu_phandle(&guest, "/cpus/cpu@2");
        assert!(
            first > 8 && second > 8,
            "clones reused a host phandle: {first:#x} and {second:#x}"
        );
        assert_ne!(first, second);

        // CPU projection drops the host-only `cpu-map`; guest startup
        // enumerates the projected CPU nodes by their `reg` values instead.
        assert!(guest.get_by_path_id("/cpus/cpu-map").is_none());
    }

    #[test]
    fn provided_dtb_is_sanitized_and_native_mode_rejects_unverifiable_firmware() {
        use fdt_edit::{Node, Property};

        use super::{sanitize_provided_guest_fdt, validate_provided_native_power};
        fn prop_u32(name: &str, value: u32) -> Property {
            let mut property = Property::new(name, std::vec![]);
            property.set_u32_ls(&[value]);
            property
        }
        let _guard = crate::native_power::test_serial_guard();
        rdif_cpufreq::native::reset_host_state_for_test();
        let config = AxVMConfig::default_for_test(1, "provided");
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        let cpu = fdt.add_node(root, Node::new("cpu@0"));
        fdt.node_mut(cpu)
            .unwrap()
            .set_property(prop_u32("cpu-supply", 1));
        let scmi = fdt.add_node(root, Node::new("scmi"));
        let mut compatible = Property::new("compatible", std::vec![]);
        compatible.set_string("arm,scmi-smc");
        fdt.node_mut(scmi).unwrap().set_property(compatible);
        validate_provided_native_power(&fdt, &config).unwrap();
        let sanitized = sanitize_provided_guest_fdt(fdt.encode().as_ref(), &config, None).unwrap();
        let sanitized_fdt = Fdt::from_bytes(&sanitized.bytes).unwrap();
        let cpu = sanitized_fdt.get_by_path("/cpu@0").unwrap().as_node();
        assert!(cpu.get_property("cpu-supply").is_none());

        let mut native_config = AxVMConfig::default_for_test(1, "provided");
        native_config.set_native_power_grant(Some(
            crate::native_power::NativePowerGrant::for_test(
                1,
                rdif_cpufreq::native::NativePowerResources::default(),
            ),
        ));
        let error = validate_provided_native_power(&fdt, &native_config).unwrap_err();
        assert!(error.to_string().contains("supplied DTB"), "{error}");
        assert!(sanitize_provided_guest_fdt(fdt.encode().as_ref(), &native_config, None).is_err());
    }

    #[test]
    fn mediated_vqmmc_projects_regulator_gpio_and_preserves_uhs() {
        use rdif_cpufreq::native::NativeVoltageDomainResource;

        let mut tree = FdtTree::new();
        let root = tree.inner().root_id();
        let pmic = tree.add_node(root, Node::new("pmic"));
        tree.set_property(pmic, prop_u32("phandle", 0x10)).unwrap();
        let mmc = tree.add_node(root, Node::new("mmc"));
        tree.set_property(mmc, prop_u32("vqmmc-supply", 0x10))
            .unwrap();
        for name in ["sd-uhs-sdr104", "mmc-hs200-1_8v", "cap-sd-highspeed"] {
            tree.set_property(mmc, Property::new(name, std::vec![]))
                .unwrap();
        }
        let domain = NativeVoltageDomainResource {
            domain_id: 0,
            name: "vccio_sd_s0".into(),
            provider_phandle: 0x10,
            provider_path: "/pmic".into(),
            levels_uv: std::vec![1_800_000, 3_300_000],
        };

        let assigned = super::project_protected_power_providers(
            &mut tree,
            None,
            &[String::from("/pmic")],
            Some(std::slice::from_ref(&domain)),
        )
        .unwrap();
        assert_eq!(assigned.domains, std::vec![domain]);

        let mmc = tree.inner().get_by_path("/mmc").unwrap().as_node();
        for name in ["sd-uhs-sdr104", "mmc-hs200-1_8v", "cap-sd-highspeed"] {
            assert!(
                mmc.get_property(name).is_some(),
                "mediated vqmmc projection dropped guest capability {name}"
            );
        }
        let vqmmc = mmc
            .get_property("vqmmc-supply")
            .and_then(Property::get_u32)
            .unwrap();
        assert_ne!(vqmmc, 0x10);
        let regulator_id = tree
            .inner()
            .iter_node_ids()
            .find(|&node_id| {
                tree.inner()
                    .node(node_id)
                    .and_then(|node| node.get_property("phandle"))
                    .and_then(Property::get_u32)
                    == Some(vqmmc)
            })
            .expect("mediated regulator phandle resolves to a guest node");
        assert_eq!(tree.inner().path_of(regulator_id), "/host-mediated-vqmmc-0");
        let regulator = tree
            .inner()
            .get_by_path("/host-mediated-vqmmc-0")
            .unwrap()
            .as_node();
        assert_eq!(
            regulator
                .get_property("compatible")
                .and_then(Property::as_str),
            Some("regulator-gpio")
        );
        assert_eq!(
            regulator
                .get_property("regulator-min-microvolt")
                .and_then(Property::get_u32),
            Some(1_800_000)
        );
        assert_eq!(
            regulator
                .get_property("regulator-max-microvolt")
                .and_then(Property::get_u32),
            Some(3_300_000)
        );
        let states = regulator
            .get_property("states")
            .map(|property| property.get_u32_iter().collect::<Vec<_>>());
        assert_eq!(states, Some(std::vec![1_800_000, 0, 3_300_000, 1]));
        let gpios = regulator
            .get_property("gpios")
            .map(|property| property.get_u32_iter().collect::<Vec<_>>())
            .unwrap();
        assert_eq!(gpios.len(), 3);
        assert_eq!(assigned.gpio_phandles, [gpios[0]]);
        assert_eq!(gpios[1..], [0, 0]);
        let gpio = tree
            .inner()
            .get_by_path("/host-mediated-gpio@b000000")
            .unwrap()
            .as_node();
        assert_eq!(
            gpio.get_property("compatible").and_then(Property::as_str),
            Some("wd,mbl-gpio")
        );
        assert_eq!(
            gpio.get_property("phandle").and_then(Property::get_u32),
            Some(gpios[0])
        );
        assert_eq!(
            gpio.get_property("reg-names").and_then(Property::as_str),
            Some("dat")
        );
    }

    #[test]
    fn protected_vqmmc_without_mediation_fails_closed() {
        let mut tree = FdtTree::new();
        let root = tree.inner().root_id();
        let pmic = tree.add_node(root, Node::new("pmic"));
        tree.set_property(pmic, prop_u32("phandle", 0x10)).unwrap();
        let mmc = tree.add_node(root, Node::new("mmc"));
        tree.set_property(mmc, prop_u32("vqmmc-supply", 0x10))
            .unwrap();
        let error = super::project_protected_power_providers(
            &mut tree,
            None,
            &[String::from("/pmic")],
            None,
        )
        .unwrap_err();
        assert!(error.to_string().contains("vqmmc"), "{error}");
    }

    #[test]
    fn root_baseline_strips_host_owned_power_providers_without_dangling_dependencies() {
        let host = Fdt::from_bytes(include_bytes!(
            "../../../../../../../platforms/axplat-dyn/boards/orangepi-5-plus/hardware/\
             orangepi-5-plus.dtb"
        ))
        .unwrap();
        let selectors = std::vec!["/".into()];
        let selected =
            super::super::device::find_all_passthrough_devices_from_paths(&selectors, &[], &host)
                .unwrap();
        let mut cfg = GuestConfig::default();
        cfg.base.cpu_num = 8;
        cfg.base.phys_cpu_ids = Some(std::vec![
            0, 0x100, 0x200, 0x300, 0x400, 0x500, 0x600, 0x700
        ]);
        let protected = std::vec![
            "/spi@feb20000".into(),
            "/i2c@fd880000".into(),
            "/syscon@fd590000".into(),
            "/syscon@fd592000".into(),
            "/syscon@fd594000".into(),
            "/syscon@fd598000".into(),
            "/cluster0-opp-table".into(),
            "/cluster1-opp-table".into(),
            "/cluster2-opp-table".into(),
        ];
        let domain = rdif_cpufreq::native::NativeVoltageDomainResource {
            domain_id: 0,
            name: "vccio_sd_s0".into(),
            provider_phandle: 0x11b,
            provider_path: "/spi@feb20000/rk806single@0/regulators/PLDO_REG5".into(),
            levels_uv: std::vec![1_800_000, 3_300_000],
        };
        let projected = super::create_guest_fdt_with_protected_providers(
            &host,
            &selected,
            &cfg,
            &[],
            None,
            super::ProtectedPowerProjection {
                protected_paths: &protected,
                mediated_voltage_domains: Some(std::slice::from_ref(&domain)),
            },
        )
        .unwrap();
        assert_eq!(projected.power.domains, std::vec![domain]);
        let dtb = projected.bytes;
        FdtTree::from_bytes(&dtb)
            .unwrap()
            .validate_phandles()
            .unwrap();
        let guest = Fdt::from_bytes(&dtb).unwrap();
        let mmc = guest.get_by_path_id("/mmc@fe2e0000").unwrap();
        assert_eq!(guest.view_typed(mmc).unwrap().regs()[0].address, 0xfe2e0000);
        for path in &protected {
            let node_id = guest
                .get_by_path_id(path)
                .unwrap_or_else(|| panic!("host provider {path} must stay descriptive"));
            let node = guest.node(node_id).unwrap();
            for property in [
                "reg",
                "ranges",
                "interrupts",
                "interrupts-extended",
                "clocks",
            ] {
                assert!(
                    node.get_property(property).is_none(),
                    "{path} kept guest-accessible property {property}"
                );
            }
        }
        let dmc = guest.get_by_path_id("/dmc").unwrap();
        assert!(
            guest
                .node(dmc)
                .unwrap()
                .get_property("center-supply")
                .is_none()
        );
        assert!(
            guest
                .get_by_phandle(0x44.into())
                .is_some_and(|node| node.path().contains("/spi@feb20000/")),
            "descriptive PMIC regulator kept its phandle identity"
        );
        let mmc = guest.get_by_path_id("/mmc@fe2c0000").unwrap();
        let vqmmc = guest
            .node(mmc)
            .unwrap()
            .get_property("vqmmc-supply")
            .and_then(Property::get_u32)
            .expect("MMC keeps a resolvable vqmmc supply");
        let regulator_id = guest
            .get_by_phandle_id(vqmmc.into())
            .expect("vqmmc proxy node exists");
        assert_eq!(guest.path_of(regulator_id), "/host-mediated-vqmmc-0");
        let regulator = guest.node(regulator_id).unwrap();
        assert_eq!(
            regulator
                .get_property("compatible")
                .and_then(Property::as_str),
            Some("regulator-gpio")
        );
        assert_eq!(
            regulator
                .get_property("regulator-min-microvolt")
                .and_then(Property::get_u32),
            Some(1_800_000)
        );
        assert_eq!(
            regulator
                .get_property("regulator-max-microvolt")
                .and_then(Property::get_u32),
            Some(3_300_000)
        );
        assert!(
            guest
                .get_by_path_id("/host-mediated-gpio@b000000")
                .is_some()
        );
        assert!(
            guest
                .node(mmc)
                .unwrap()
                .get_property("vmmc-supply")
                .is_some()
        );
        assert!(
            guest
                .node(mmc)
                .unwrap()
                .get_property("sd-uhs-sdr104")
                .is_some(),
            "mediated vqmmc must preserve the guest UHS capability"
        );
        assert!(
            guest
                .node(mmc)
                .unwrap()
                .get_property("cap-sd-highspeed")
                .is_some()
        );
        let cpu = guest.get_by_path_id("/cpus/cpu@0").unwrap();
        for property in ["clocks", "cpu-supply", "mem-supply", "operating-points-v2"] {
            assert!(guest.node(cpu).unwrap().get_property(property).is_none());
        }
    }
}
