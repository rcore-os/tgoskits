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

//! Architecture-neutral FDT parsing and guest configuration enrichment.

use std::{
    collections::{BTreeMap, BTreeSet},
    format,
    string::{String, ToString},
    vec::Vec,
};

use axvmconfig::{GuestConfig, GuestProfile, HostDeviceAssignment, ReservedAddressConfig};
use fdt_edit::{Fdt, Node, NodeId, PciRange, PciSpace};

use super::{
    policy::DecodedInterrupt,
    references,
    registers::{cpu_pci_ranges, cpu_registers},
};
use crate::{config::*, *};

const PAGE_SIZE_4K: usize = 0x1000;

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub fn try_get_host_fdt() -> Option<&'static [u8]> {
    let bootarg = super::super::host_fdt_bootarg()?;
    if bootarg == 0 {
        warn!("Boot argument does not contain a host FDT pointer");
        return None;
    }

    let fdt_vaddr = super::super::host_phys_to_virt(bootarg.into());
    super::tree::host_fdt_bytes_from_ptr(fdt_vaddr.as_ptr()).inspect(|bytes| {
        trace!("Host FDT size: 0x{:x}", bytes.len());
    })
}

/// Resolve the single-channel SCMI doorbell from host firmware only. The
/// matching identity-mapped mailbox must be part of this VM's assignments.
#[cfg(any(target_arch = "aarch64", test))]
pub(crate) fn assigned_scmi_smc(host: &Fdt, devices: &[HostDeviceAssignment]) -> Option<u32> {
    let mut calls = host.iter_node_ids().filter_map(|id| {
        let node = host.node(id)?;
        if !super::device::node_enabled(host, id)
            || !node.compatibles().any(|name| name == "arm,scmi-smc")
        {
            return None;
        }
        let function = node.get_property("arm,smc-id")?.get_u32()?;
        let mut channels = node.get_property("shmem")?.get_u32_iter();
        let mailbox_id = host.get_by_phandle_id(channels.next()?.into())?;
        let path = host.path_of(mailbox_id);
        if channels.next().is_some()
            || !super::device::node_enabled(host, mailbox_id)
            || !host
                .node(mailbox_id)?
                .compatibles()
                .any(|name| name == "arm,scmi-shmem")
        {
            return None;
        }
        let registers = cpu_registers(host, mailbox_id).ok()?;
        let [range] = registers.as_slice() else {
            return None;
        };
        devices
            .iter()
            .any(|device| {
                device.name == path
                    && device.base_gpa == device.base_hpa
                    && device.base_hpa as u64 == range.start
                    && device.length as u64 == range.end - range.start
                    && device.length != 0
            })
            .then_some(function)
    });
    let function = calls.next()?;
    calls.next().is_none().then_some(function)
}

pub(super) fn setup_guest_fdt_from_vmm(
    fdt_bytes: &[u8],
    vm_cfg: &mut AxVMConfig,
    crate_config: &GuestConfig,
) -> AxVmResult<super::create::ProjectedFdt> {
    let fdt = Fdt::from_bytes(fdt_bytes)
        .map_err(|e| ax_err_type!(InvalidData, format!("Failed to parse host FDT: {e:#?}")))?;

    // A passthrough guest starts from the root baseline: every guest-assignable
    // device, minus the PCI host bridges the baseline always strips. An empty
    // list takes that baseline implicitly. Writing an explicit "/" names the
    // same baseline, and any path written next to it is appended on top, so a
    // host bridge named there survives the strip. An endpoint named under a
    // host bridge that the baseline strips must have that bridge named too: the
    // guest finds PCI endpoints by probing the bridge's config space, so a
    // silent exemption for the bridge would also hand over its other endpoints.
    // A list with no "/" stays an exact selection with no baseline at all.
    //
    // The baseline needs the passthrough guest type next to the runtime root
    // selector: the host installs that selector for a passthrough guest (the
    // machine default for an empty list, the guest's own "/" otherwise). The
    // axvmconfig TOML validation rejects "/" for a virtualized guest, but a
    // directly constructed GuestConfig bypasses that check, so the parser still
    // gates on guest_type and never hands a virtualized guest the baseline.
    let explicit_device_names = crate_config
        .devices
        .passthrough
        .iter()
        .map(|device| device.path.clone())
        .collect::<Vec<_>>();
    let appended_device_names = explicit_device_names
        .iter()
        .filter(|name| name.as_str() != "/")
        .cloned()
        .collect::<Vec<_>>();
    let base_is_root = crate_config.base.guest_type == GuestProfile::Passthrough
        && vm_cfg
            .pass_through_devices()
            .iter()
            .any(|device| device.name == "/");

    if base_is_root {
        // Decide which host bridges the guest did not name before touching
        // `vm_cfg`. A selector that only names an endpoint under an unnamed
        // bridge is rejected, and that rejection must not leave the
        // configuration with a partially stripped bridge set.
        let mut bridges_to_strip = Vec::new();
        for node_id in fdt.iter_node_ids() {
            if !fdt.node(node_id).is_some_and(Node::is_pci) {
                continue;
            }
            let path = fdt.path_of(node_id);
            // A host bridge named next to "/" overrides the baseline strip.
            if appended_device_names
                .iter()
                .any(|selector| super::device::selector_includes_path(selector, &path))
            {
                continue;
            }
            // Keeping a bridge for a selector that only names one of its
            // endpoints would silently hand over the bridge's other endpoints,
            // so require the bridge to be named explicitly.
            if let Some(selector) = appended_device_names
                .iter()
                .find(|selector| super::device::selector_includes_path(&path, selector))
            {
                return Err(ax_err_type!(
                    InvalidData,
                    format!(
                        "passthrough selector {selector} is below PCI host bridge {path}, which \
                         the root baseline strips: list {path} explicitly so the endpoint and its \
                         bridge stay assigned, or drop the selector"
                    )
                ));
            }
            bridges_to_strip.push(path);
        }
        for path in bridges_to_strip {
            vm_cfg.exclude_device_path(path);
        }
    }

    let mut selected_device_names = if base_is_root {
        vm_cfg
            .pass_through_devices()
            .iter()
            .map(|device| device.name.clone())
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    selected_device_names.extend(appended_device_names);
    let native_power_grant = vm_cfg.native_power_grant().cloned();
    let protected_power_providers = if native_power_grant.is_none() {
        host_owned_power_provider_paths(&fdt)?
    } else {
        Vec::new()
    };
    reserve_excluded_device_ranges(vm_cfg, crate_config, fdt_bytes)?;
    let excluded_device_paths = vm_cfg
        .excluded_devices()
        .iter()
        .flatten()
        .cloned()
        .collect::<Vec<_>>();
    let passthrough_device_names = super::device::find_all_passthrough_devices_from_paths(
        &selected_device_names,
        &excluded_device_paths,
        &fdt,
    )?;
    let mediated_voltage_domains = if native_power_grant.is_none()
        && vm_cfg.uses_passthrough_address_space()
        && rdif_cpufreq::native::voltage_domain_proxy().is_some()
    {
        rdif_cpufreq::native::native_power_resources()
            .map(|manifest| manifest.voltage_domains)
            .filter(|domains| !domains.is_empty())
    } else {
        None
    };
    let dtb = super::create::create_guest_fdt_with_protected_providers(
        &fdt,
        &passthrough_device_names,
        crate_config,
        &excluded_device_paths,
        native_power_grant.as_ref(),
        super::create::ProtectedPowerProjection {
            protected_paths: &protected_power_providers,
            mediated_voltage_domains: mediated_voltage_domains.as_deref(),
        },
    )?;
    if native_power_grant.is_none() {
        vm_cfg.set_scmi_allowed_clock_ids(collect_scmi_allowed_clock_ids(
            &fdt,
            &dtb.bytes,
            &protected_power_providers,
        )?);
    }
    Ok(dtb)
}

fn host_fdt_has_scmi_channel(fdt: &Fdt) -> bool {
    fdt.iter_node_ids().any(|node_id| {
        fdt.node(node_id).is_some_and(|node| {
            node.compatibles().any(|compatible| {
                compatible == "arm,scmi-smc"
                    || compatible.starts_with("arm,scmi")
                    || compatible == "qcom,scmi-smc"
            }) || node.get_property("arm,smc-id").is_some()
        })
    })
}

/// Validates the platform native power protection manifest before any guest
/// firmware or device plan is built. In builds that compile the protected
/// SCMI mediation path, a host exposing an SCMI firmware channel without a
/// structurally complete manifest must fail closed instead of falling back to
/// raw passthrough mappings. Builds that do not compile that capability retain
/// their legacy unmediated guest firmware behavior.
pub fn validate_native_power_protection(
    host_fdt: &Fdt,
) -> AxVmResult<Option<rdif_cpufreq::native::NativePowerResources>> {
    validate_native_power_protection_with_capability(
        host_fdt,
        rdif_cpufreq::native::native_power_protection_compiled(),
    )
}

fn validate_native_power_protection_with_capability(
    host_fdt: &Fdt,
    protection_compiled: bool,
) -> AxVmResult<Option<rdif_cpufreq::native::NativePowerResources>> {
    match rdif_cpufreq::native::native_power_resources() {
        Some(manifest) => {
            manifest
                .validate_structure()
                .map_err(AxVmError::invalid_config)?;
            Ok(Some(manifest))
        }
        None if protection_compiled && host_fdt_has_scmi_channel(host_fdt) => {
            Err(AxVmError::unsupported(
                "native power resource protection",
                "host SCMI firmware channel has no complete native power resource manifest",
            ))
        }
        None => Ok(None),
    }
}

/// Returns host-owned native power provider paths that must remain descriptive
/// in non-owner guest firmware. Their mutable MMIO windows are punched out of
/// stage-2 by the AArch64 plan and their firmware resource properties are
/// stripped before publishing the guest DTB; dependencies on these nodes stay
/// resolvable without granting guest drivers raw control.
pub(crate) fn host_owned_power_provider_paths(fdt: &Fdt) -> AxVmResult<Vec<String>> {
    let Some(manifest) = validate_native_power_protection(fdt)? else {
        return Ok(Vec::new());
    };
    let proxy_available = rdif_cpufreq::native::scmi_proxy().is_some();
    let mut paths = Vec::new();
    for provider in &manifest.providers {
        if provider.firmware_channel.is_some() && proxy_available {
            // The mediated SCMI provider remains visible; its private shmem
            // window is supplied by a HostReplacement device.
            continue;
        }
        if fdt.get_by_path_id(&provider.path).is_some() && !paths.contains(&provider.path) {
            paths.push(provider.path.clone());
        }
    }
    if !proxy_available {
        for channel in &manifest.firmware_channels {
            if !channel.node_path.is_empty()
                && fdt.get_by_path_id(&channel.node_path).is_some()
                && !paths.contains(&channel.node_path)
            {
                paths.push(channel.node_path.clone());
            }
            if let Some(node_id) = fdt.get_by_path_id(&channel.node_path)
                && let Some(shmem_phandle) = fdt
                    .node(node_id)
                    .and_then(|node| node.get_property("shmem"))
                    .and_then(|property| property.get_u32_iter().next())
                && let Some(shmem_node) = fdt.get_by_phandle(shmem_phandle.into())
            {
                let shmem_path = shmem_node.path();
                if !paths.contains(&shmem_path) {
                    paths.push(shmem_path);
                }
            }
        }
    }
    Ok(paths)
}

/// Collects SCMI clock resource identifiers referenced by non-CPU guest nodes
/// in the finalized guest firmware. These identifiers form the per-VM host
/// proxy whitelist.
fn collect_scmi_allowed_clock_ids(
    host_fdt: &Fdt,
    guest_dtb: &[u8],
    protected_power_providers: &[String],
) -> AxVmResult<Vec<u32>> {
    let guest = Fdt::from_bytes(guest_dtb).map_err(|error| {
        ax_err_type!(
            InvalidData,
            format!("Failed to parse generated guest DTB for SCMI mediation: {error:#?}")
        )
    })?;
    let mut scmi_clock_phandles = Vec::new();
    for node_id in host_fdt.iter_node_ids() {
        let Some(node) = host_fdt.node(node_id) else {
            continue;
        };
        let is_scmi = node
            .compatibles()
            .any(|compatible| compatible == "arm,scmi-smc" || compatible.starts_with("arm,scmi"));
        if !is_scmi {
            continue;
        }
        for child in node.children() {
            let Some(child_node) = host_fdt.node(*child) else {
                continue;
            };
            if child_node
                .get_property("reg")
                .and_then(|property| property.get_u32())
                == Some(0x14)
                && child_node.get_property("#clock-cells").is_some()
                && let Some(phandle) = super::tree::checked_node_phandle(child_node)?
            {
                scmi_clock_phandles.push(phandle);
            }
        }
    }
    if scmi_clock_phandles.is_empty() {
        return Ok(Vec::new());
    }
    let guest_handles = super::references::phandle_index(&guest)?;
    let mut allowed = Vec::new();
    for node_id in guest.iter_node_ids() {
        let path = guest.path_of(node_id);
        if path.starts_with("/cpus/cpu@") || !super::device::node_enabled(&guest, node_id) {
            continue;
        }
        if protected_power_providers.iter().any(|provider| {
            path == *provider
                || path
                    .strip_prefix(provider)
                    .is_some_and(|suffix| suffix.starts_with('/'))
        }) {
            continue;
        }
        let Some(view) = guest.view_typed(node_id) else {
            continue;
        };
        let scmi_clock_ids = view
            .clocks()
            .into_iter()
            .filter(|clock| scmi_clock_phandles.contains(&clock.phandle.raw()))
            .filter_map(|clock| clock.specifier.first().copied())
            .collect::<Vec<_>>();
        if scmi_clock_ids.is_empty() {
            continue;
        }
        // A guest node may reference a host-owned provider descriptively (for
        // example an MMC controller's host-managed slot supply). That does not
        // transfer ownership of the node's own clocks, which stay bounded by
        // the per-VM whitelist and the proxy's globally protected clock set.
        // Still fail closed on malformed references in the guest firmware.
        if has_unresolved_reference(&guest, &guest_handles, node_id) {
            continue;
        }
        for clock_id in scmi_clock_ids {
            if !allowed.contains(&clock_id) {
                allowed.push(clock_id);
            }
        }
    }
    allowed.sort_unstable();
    Ok(allowed)
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub(crate) fn configure_explicit_scmi_whitelist(
    host_fdt: &Fdt,
    guest_dtb: &[u8],
    vm_cfg: &mut AxVMConfig,
) -> AxVmResult<()> {
    if vm_cfg.native_power_grant().is_none() {
        let protected = host_owned_power_provider_paths(host_fdt)?;
        let allowed = collect_scmi_allowed_clock_ids(host_fdt, guest_dtb, &protected)?;
        vm_cfg.set_scmi_allowed_clock_ids(allowed);
    }
    Ok(())
}

fn has_unresolved_reference(
    guest: &Fdt,
    handles: &std::collections::BTreeMap<u32, usize>,
    node_id: usize,
) -> bool {
    let Some(node) = guest.node(node_id) else {
        return false;
    };
    for property in node.properties() {
        if super::references::reference_offsets(guest, handles, node_id, property).is_err() {
            return true;
        }
    }
    false
}

fn is_reserved_memory_path(node_path: &str) -> bool {
    node_path == "/reserved-memory" || node_path.starts_with("/reserved-memory/")
}

fn align_down_4k(value: usize) -> usize {
    value & !(PAGE_SIZE_4K - 1)
}

fn align_up_4k(value: usize) -> usize {
    value
        .saturating_add(PAGE_SIZE_4K - 1)
        .checked_div(PAGE_SIZE_4K)
        .unwrap_or(usize::MAX / PAGE_SIZE_4K)
        .saturating_mul(PAGE_SIZE_4K)
}

fn align_reserved_region_4k(gpa: usize, size: usize) -> Option<(usize, usize)> {
    if size == 0 {
        return None;
    }

    let aligned_gpa = align_down_4k(gpa);
    let end = gpa.saturating_add(size);
    let aligned_end = align_up_4k(end);
    let aligned_size = aligned_end.saturating_sub(aligned_gpa);

    (aligned_size > 0).then_some((aligned_gpa, aligned_size))
}

fn excluded_device_paths(vm_cfg: &AxVMConfig, crate_cfg: &GuestConfig) -> Vec<String> {
    let mut paths = vm_cfg
        .excluded_devices()
        .iter()
        .flatten()
        .cloned()
        .collect::<Vec<_>>();
    paths.extend(
        crate_cfg
            .devices
            .disabled
            .iter()
            .map(|device| device.path.clone()),
    );
    paths.sort();
    paths.dedup();
    paths
}

fn is_excluded_node_path(node_path: &str, excluded_paths: &[String]) -> bool {
    excluded_paths.iter().any(|excluded| {
        node_path == excluded
            || node_path
                .strip_prefix(excluded)
                .is_some_and(|suffix| suffix.starts_with('/'))
    })
}

fn push_reserved_address_range(
    ranges: &mut Vec<ReservedAddressConfig>,
    node_path: &str,
    base: usize,
    size: usize,
) {
    let Some((base_gpa, length)) = align_reserved_region_4k(base, size) else {
        return;
    };

    debug!(
        "Reserving excluded device {} range [{:#x}~{:#x}] from passthrough mapping",
        node_path,
        base_gpa,
        base_gpa + length
    );
    // AxVMConfig coalesces reservations across every firmware source.
    ranges.push(ReservedAddressConfig { base_gpa, length });
}

pub fn reserve_excluded_device_ranges(
    vm_cfg: &mut AxVMConfig,
    crate_cfg: &GuestConfig,
    dtb: &[u8],
) -> AxVmResult {
    let fdt = Fdt::from_bytes(dtb).map_err(|e| {
        ax_err_type!(
            InvalidData,
            format!("Failed to parse DTB image while reading excluded devices: {e:#?}")
        )
    })?;
    protect_machine_owned_firmware_devices(vm_cfg, crate_cfg, &fdt)?;
    reserve_host_interrupt_controllers(vm_cfg, crate_cfg, &fdt)?;
    for device in &crate_cfg.devices.disabled {
        vm_cfg.exclude_device_path(device.path.clone());
    }
    let excluded_paths = excluded_device_paths(vm_cfg, crate_cfg);
    if excluded_paths.is_empty() {
        return Ok(());
    }
    let mut reserved_ranges = Vec::new();
    #[cfg(not(target_arch = "riscv64"))]
    let decode_interrupt = super::selected_guest_fdt_policy().decode_interrupt;
    #[cfg(not(target_arch = "riscv64"))]
    let handles = references::phandle_index(&fdt)?;

    for node_id in fdt.iter_node_ids() {
        let node_path = fdt.path_of(node_id);
        if !is_excluded_node_path(&node_path, &excluded_paths) {
            continue;
        }

        // Controller MMIO is reserved separately. Their upstream interrupts
        // (for example IMSIC's CPU-local cause 9) are not device sources here.
        if fdt
            .node(node_id)
            .is_some_and(super::interrupt::is_host_owned_interrupt_provider)
        {
            continue;
        }
        #[cfg(not(target_arch = "riscv64"))]
        if let Some(view) = fdt.view_typed(node_id) {
            for interrupt in references::interrupts(&fdt, &handles, view)? {
                if let Some(interrupt) =
                    decode_host_controller_interrupt(&fdt, &interrupt, decode_interrupt)?
                {
                    vm_cfg.exclude_pass_through_irq_source(interrupt.source);
                }
            }
        }
        for reg in cpu_registers(&fdt, node_id)? {
            push_reserved_address_range(
                &mut reserved_ranges,
                &node_path,
                reg.start as usize,
                (reg.end - reg.start) as usize,
            );
        }
        for range in cpu_pci_ranges(&fdt, node_id)? {
            push_reserved_address_range(
                &mut reserved_ranges,
                &node_path,
                range.cpu_address as usize,
                range.size as usize,
            );
        }
    }

    reserved_ranges.sort_by_key(|range| range.base_gpa);
    for range in reserved_ranges {
        vm_cfg.add_reserved_address_range(range);
    }

    Ok(())
}

/// Reserves physical controller resources even when guest firmware omits them.
pub(super) fn reserve_host_interrupt_controllers(
    vm_cfg: &mut AxVMConfig,
    crate_cfg: &GuestConfig,
    fdt: &Fdt,
) -> AxVmResult {
    let controllers = fdt
        .iter_node_ids()
        .filter(|&id| {
            fdt.node(id)
                .is_some_and(super::interrupt::is_host_owned_interrupt_provider)
        })
        .map(|id| (id, fdt.path_of(id)))
        .collect::<Vec<_>>();
    if let Some(selected) = crate_cfg
        .devices
        .passthrough
        .iter()
        .find(|selected| controllers.iter().any(|(_, path)| path == &selected.path))
    {
        return Err(AxVmError::HostOwnedDevice {
            path: selected.path.clone(),
        });
    }
    let mut ranges = Vec::new();
    for (id, path) in controllers {
        for reg in cpu_registers(fdt, id)? {
            push_reserved_address_range(
                &mut ranges,
                &path,
                reg.start as usize,
                (reg.end - reg.start) as usize,
            );
        }
        vm_cfg.exclude_device_path(path);
    }
    for range in ranges {
        vm_cfg.add_reserved_address_range(range);
    }
    Ok(())
}

fn decode_host_controller_interrupt(
    fdt: &Fdt,
    interrupt: &references::InterruptRef,
    decode_interrupt: fn(&Node, &[u32]) -> AxVmResult<Option<DecodedInterrupt>>,
) -> AxVmResult<Option<PassthroughInterrupt>> {
    let controller = fdt
        .node(interrupt.controller)
        .ok_or_else(|| AxVmError::invalid_config("physical interrupt parent is missing"))?;
    // A guest-owned secondary controller demultiplexes its own pins. Only its
    // upstream host-controller line may be forwarded or excluded here.
    if !super::interrupt::is_host_owned_interrupt_provider(controller) {
        return Ok(None);
    }
    let Some(decoded) = decode_interrupt(controller, &interrupt.specifier)? else {
        return Ok(None);
    };
    Ok(Some(PassthroughInterrupt {
        source: decoded.source,
        #[cfg(target_arch = "riscv64")]
        host_controller: super::tree::checked_node_phandle(controller)?.ok_or_else(|| {
            AxVmError::invalid_config("physical interrupt controller has no phandle")
        })?,
        trigger: decoded.trigger,
        controller_trigger: decoded.controller_trigger,
    }))
}

fn protect_machine_owned_firmware_devices(
    vm_cfg: &mut AxVMConfig,
    crate_cfg: &GuestConfig,
    fdt: &Fdt,
) -> AxVmResult {
    // The root baseline is not a concrete claim: an empty list already takes it,
    // and the machine-owned paths are excluded from it further down either way.
    let claimed = crate_cfg
        .devices
        .passthrough
        .iter()
        .filter(|device| device.path != "/")
        .collect::<Vec<_>>();
    let selected_paths = claimed
        .iter()
        .map(|device| device.path.as_str())
        .collect::<Vec<_>>();
    let console_paths = super::serial::host_owned_serial_paths(fdt)?;
    if let Some(selected) = claimed.iter().find(|selected| {
        console_paths
            .iter()
            .any(|console_path| super::device::selector_includes_path(&selected.path, console_path))
    }) {
        return Err(AxVmError::HostOwnedDevice {
            path: selected.path.clone(),
        });
    }
    let mut host_owned_paths = super::serial::physical_serial_paths(fdt)?;
    host_owned_paths.retain(|path| {
        console_paths.contains(path)
            || !selected_paths
                .iter()
                .any(|selector| super::device::selector_includes_path(selector, path))
    });
    host_owned_paths.extend(fdt.iter_node_ids().filter_map(|node_id| {
        let node = fdt.node(node_id)?;
        super::timer::is_machine_timer_node(node).then(|| fdt.path_of(node_id))
    }));
    host_owned_paths.sort();
    host_owned_paths.dedup();
    if let Some(selected) = claimed
        .iter()
        .find(|selected| host_owned_paths.iter().any(|path| path == &selected.path))
    {
        return Err(AxVmError::HostOwnedDevice {
            path: selected.path.clone(),
        });
    }
    for path in host_owned_paths {
        vm_cfg.exclude_device_path(path);
    }
    Ok(())
}

fn is_memory_like_compatible(node: &Node) -> bool {
    node.compatibles().any(|compat| {
        compat == "mmio-sram"
            || compat.contains("shared-memory")
            || compat.contains("shmem")
            || compat.contains("sram")
    })
}

fn is_partition_like_node(node: &Node, node_path: &str) -> bool {
    node.compatibles()
        .any(|compat| compat == "fixed-partitions")
        || node_path.contains("/partitions/")
}

fn overlaps_guest_memory(
    node: &Node,
    registers: &[core::ops::Range<u64>],
    config: &GuestConfig,
) -> bool {
    is_memory_like_compatible(node)
        && registers.iter().any(|reg| {
            config
                .kernel
                .memory_regions
                .iter()
                .filter_map(|region| region.fixed_range())
                .any(|(base, end)| reg.start < end && base < reg.end)
        })
}

pub(super) fn validate_reserved_memory(dtb: &[u8]) -> AxVmResult {
    let tree = super::tree::FdtTree::from_bytes(dtb)?;
    super::reserved::validate(tree.inner())
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub fn set_phys_cpu_sets(
    vm_cfg: &mut AxVMConfig,
    fdt: &Fdt,
    crate_config: &GuestConfig,
) -> AxVmResult {
    let phys_cpu_ids = crate_config
        .base
        .phys_cpu_ids
        .as_ref()
        .ok_or_else(|| ax_err_type!(InvalidInput, "phys_cpu_ids is missing"))?;

    let policy = super::selected_guest_fdt_policy();
    let host_cpu_count = (policy.host_cpu_count)();

    // When `phys_cpu_sets` is configured explicitly, each entry is the final
    // physical-CPU affinity mask of the corresponding vCPU, so `phys_cpu_ids`
    // only carries the guest-visible virtual CPU id (the low bits of the
    // virtualized MPIDR) and must not be required to exist in the host FDT.
    // This is what makes vCPU over-subscription possible: more guest vCPUs
    // than host physical CPUs, all scheduled on the CPUs selected by the mask.
    if let Some(phys_cpu_sets) = crate_config.base.phys_cpu_sets.as_ref() {
        if phys_cpu_sets.len() != phys_cpu_ids.len() {
            return Err(ax_err_type!(
                InvalidInput,
                format!(
                    "phys_cpu_sets length ({}) must equal phys_cpu_ids length ({})",
                    phys_cpu_sets.len(),
                    phys_cpu_ids.len()
                )
            ));
        }
        let Some(valid_masks) = host_affinity_mask(host_cpu_count) else {
            return Err(ax_err_type!(
                InvalidInput,
                format!("host CPU count {host_cpu_count} exceeds the affinity mask width")
            ));
        };
        for &mask in phys_cpu_sets {
            validate_phys_cpu_set(mask, valid_masks, host_cpu_count)?;
        }
        let phys_cpu_ls = vm_cfg.phys_cpu_ls_mut();
        phys_cpu_ls.set_guest_cpu_sets(phys_cpu_sets.clone());
        phys_cpu_ls.set_guest_phys_cpu_ids(phys_cpu_ids.clone());
        return Ok(());
    }

    let hardware_cpu_ids: Vec<_> = super::tree::cpu_nodes(fdt)
        .filter_map(|(node, address)| {
            let hardware_cpu_id = usize::try_from(address).ok()?;
            info!(
                "CPU node: {}, hardware_cpu_id: {hardware_cpu_id:#x}",
                fdt.path_of(node)
            );
            Some(hardware_cpu_id)
        })
        .collect();
    info!("Found {} host CPU nodes", hardware_cpu_ids.len());

    let (new_phys_cpu_sets, guest_phys_cpu_ids) = resolve_phys_cpu_sets(
        phys_cpu_ids,
        &hardware_cpu_ids,
        host_cpu_count,
        policy.resolve_cpu_index,
    )?;

    let phys_cpu_ls = vm_cfg.phys_cpu_ls_mut();
    phys_cpu_ls.set_guest_cpu_sets(new_phys_cpu_sets);
    phys_cpu_ls.set_guest_phys_cpu_ids(guest_phys_cpu_ids);
    Ok(())
}

/// Returns the affinity mask that selects every usable host CPU.
///
/// `None` means the CPU count cannot be represented by an affinity mask at all.
/// A count equal to the mask width stays valid: it covers CPUs
/// `0..usize::BITS`, which is exactly what `usize::MAX` selects, so it must not
/// be rejected by the shift below.
fn host_affinity_mask(host_cpu_count: usize) -> Option<usize> {
    if host_cpu_count > usize::BITS as usize {
        return None;
    }
    Some(match host_cpu_count {
        0 => 0,
        width if width == usize::BITS as usize => usize::MAX,
        width => (1usize << width) - 1,
    })
}

fn validate_phys_cpu_set(mask: usize, valid_masks: usize, host_cpu_count: usize) -> AxVmResult {
    if mask == 0 || mask & !valid_masks != 0 {
        return Err(ax_err_type!(
            InvalidInput,
            format!("phys_cpu_sets mask 0x{mask:x} is not within the {host_cpu_count} host CPUs")
        ));
    }
    if mask.count_ones() != 1 {
        return Err(ax_err_type!(
            InvalidInput,
            format!("phys_cpu_sets mask 0x{mask:x} must select exactly one host CPU")
        ));
    }
    Ok(())
}

fn resolve_phys_cpu_sets(
    phys_cpu_ids: &[usize],
    hardware_cpu_ids: &[usize],
    host_cpu_count: usize,
    mut resolve_cpu_index: impl FnMut(usize) -> Option<usize>,
) -> AxVmResult<(Vec<usize>, Vec<usize>)> {
    let mut cpu_sets = Vec::with_capacity(phys_cpu_ids.len());
    let mut guest_cpu_ids = Vec::with_capacity(phys_cpu_ids.len());

    for &phys_cpu_id in phys_cpu_ids {
        let hardware_cpu_id = phys_cpu_id;
        if !hardware_cpu_ids.contains(&hardware_cpu_id) {
            return Err(ax_err_type!(
                InvalidInput,
                format!("physical CPU ID {hardware_cpu_id:#x} is missing from the host FDT")
            ));
        }
        let logical_index = resolve_cpu_index(hardware_cpu_id).ok_or_else(|| {
            ax_err_type!(
                InvalidInput,
                format!(
                    "hardware CPU ID 0x{hardware_cpu_id:x} is missing from the runtime topology"
                )
            )
        })?;
        if logical_index >= host_cpu_count {
            return Err(ax_err_type!(
                InvalidInput,
                format!(
                    "logical CPU index {logical_index} is outside the {host_cpu_count} usable \
                     host CPUs"
                )
            ));
        }
        let cpu_mask = if logical_index < usize::BITS as usize {
            1usize << logical_index
        } else {
            return Err(ax_err_type!(
                InvalidInput,
                format!(
                    "logical CPU index {logical_index} does not fit the host CPU affinity mask"
                )
            ));
        };

        cpu_sets.push(cpu_mask);
        guest_cpu_ids.push(hardware_cpu_id);
    }

    Ok((cpu_sets, guest_cpu_ids))
}

fn add_device_address_config(
    devices: &mut Vec<HostDeviceAssignment>,
    node_path: &str,
    base_address: usize,
    size: usize,
    index: usize,
    prefix: Option<&str>,
) {
    if size == 0 {
        return;
    }

    let device_name = if index == 0 {
        match prefix {
            Some(p) => format!("{node_path}-{p}"),
            None => node_path.to_string(),
        }
    } else {
        match prefix {
            Some(p) => format!("{node_path}-{p}-region{index}"),
            None => format!("{node_path}-region{index}"),
        }
    };

    devices.push(HostDeviceAssignment {
        name: device_name,
        base_gpa: base_address,
        base_hpa: base_address,
        length: size,
    });
}

fn add_pci_ranges_config(
    devices: &mut Vec<HostDeviceAssignment>,
    node_path: &str,
    range: &PciRange,
    index: usize,
) {
    let base_address = range.cpu_address as usize;
    let size = range.size as usize;

    if size == 0 {
        return;
    }

    let prefix = match range.space {
        PciSpace::IO => "io",
        PciSpace::Memory32 => "mem32",
        PciSpace::Memory64 => "mem64",
    };

    let device_name = if index == 0 {
        format!("{node_path}-{prefix}")
    } else {
        format!("{node_path}-{prefix}-region{index}")
    };

    devices.push(HostDeviceAssignment {
        name: device_name,
        base_gpa: base_address,
        base_hpa: base_address,
        length: size,
    });
}

fn validate_host_device(fdt: &Fdt, id: NodeId, path: &str, config: &GuestConfig) -> AxVmResult {
    // Machine ownership follows the physical tree, including when supplied
    // guest firmware describes the same window as an ordinary device.
    if fdt.node(id).is_some_and(|node| {
        super::interrupt::is_host_owned_interrupt_provider(node)
            || super::timer::is_machine_timer_node(node)
    }) {
        return Err(AxVmError::HostOwnedDevice { path: path.into() });
    }
    if super::device::node_enabled(fdt, id) {
        return Ok(());
    }

    // A guest can own a device left disabled on the host. Only an exact
    // assignment overrides that status, never a disabled parent bus.
    let assigned = config
        .devices
        .passthrough
        .iter()
        .any(|dev| dev.path == path);
    let status = fdt.node(id).and_then(|node| node.get_property("status"));
    let disabled = status.is_some_and(|value| value.data.as_slice() == b"disabled\0");
    let bus_enabled = fdt
        .parent_of(id)
        .is_some_and(|parent| super::device::node_enabled(fdt, parent));
    if !assigned || !disabled || !bus_enabled {
        return Err(AxVmError::invalid_config(format!(
            "passthrough device {path} is disabled in host firmware"
        )));
    }
    Ok(())
}

fn validate_host_mmio(
    host: &Fdt,
    id: NodeId,
    node_path: &str,
    regs: &[core::ops::Range<u64>],
    ranges: &[PciRange],
) -> AxVmResult {
    let host_regs = cpu_registers(host, id)?;
    let host_ranges = cpu_pci_ranges(host, id)?;
    if regs != host_regs || ranges != host_ranges {
        return Err(AxVmError::invalid_config(format!(
            "passthrough MMIO for {node_path} differs from host firmware: guest reg={regs:?}, \
             ranges={ranges:?}; host reg={host_regs:?}, ranges={host_ranges:?}"
        )));
    }
    Ok(())
}

/// Resolve both resource classes against the same immutable selector snapshot.
struct PassthroughFirmware {
    guest: Fdt,
    host: Option<Fdt>,
    selected_paths: BTreeSet<String>,
}

impl PassthroughFirmware {
    fn discover(
        vm_cfg: &AxVMConfig,
        dtb: &[u8],
        host_dtb: Option<&[u8]>,
        gpio_phandles: &[u32],
    ) -> AxVmResult<Self> {
        let guest = Fdt::from_bytes(dtb).map_err(|error| {
            AxVmError::invalid_config(format!("invalid guest firmware: {error:?}"))
        })?;
        let host = host_dtb.map(Fdt::from_bytes).transpose().map_err(|error| {
            AxVmError::invalid_config(format!("invalid host firmware: {error:?}"))
        })?;
        let selected_paths =
            super::device::find_all_passthrough_devices(vm_cfg, &guest, gpio_phandles)?
                .into_iter()
                .collect::<BTreeSet<_>>();
        // Host IRQ discovery can import a console interrupt even when guest
        // firmware omits it. Check ownership before resolving either resource.
        if let Some(host) = &host {
            for path in super::serial::host_owned_serial_paths(host)? {
                if selected_paths.contains(&path)
                    && guest
                        .get_by_path_id(&path)
                        .is_some_and(|id| super::device::node_enabled(&guest, id))
                {
                    return Err(AxVmError::HostOwnedDevice { path });
                }
            }
        }
        Ok(Self {
            guest,
            host,
            selected_paths,
        })
    }

    fn mappings(
        &self,
        vm_cfg: &AxVMConfig,
        crate_cfg: &GuestConfig,
        host_fdt: Option<&Fdt>,
    ) -> AxVmResult<Vec<HostDeviceAssignment>> {
        let fdt = &self.guest;
        let mut devices = vm_cfg
            .pass_through_devices()
            .iter()
            .filter(|device| device.length != 0)
            .cloned()
            .collect();

        for node_id in fdt.iter_node_ids() {
            let Some(node) = fdt.node(node_id) else {
                continue;
            };
            let node_path = fdt.path_of(node_id);

            if !self.selected_paths.contains(&node_path)
                || !super::device::node_enabled(fdt, node_id)
                || node_path == "/"
                || node.name().starts_with("memory")
                || is_reserved_memory_path(&node_path)
            {
                continue;
            }

            if is_partition_like_node(node, &node_path) {
                continue;
            }

            let regs = cpu_registers(fdt, node_id)?;
            if overlaps_guest_memory(node, &regs, crate_cfg) {
                continue;
            }
            let is_pci = node.is_pci();
            let ranges = cpu_pci_ranges(fdt, node_id)?;
            if let Some((host, id)) =
                host_fdt.and_then(|host| host.get_by_path_id(&node_path).map(|id| (host, id)))
            {
                validate_host_device(host, id, &node_path, crate_cfg)?;
                validate_host_mmio(host, id, &node_path, &regs, &ranges)?;
            } else if super::selected_guest_fdt_policy().require_host_resources
                && (!regs.is_empty() || !ranges.is_empty())
            {
                return Err(AxVmError::invalid_config(format!(
                    "passthrough MMIO for {node_path} has no matching host firmware node"
                )));
            }

            for (index, range) in ranges.iter().enumerate() {
                add_pci_ranges_config(&mut devices, &node_path, range, index);
            }
            for (index, reg) in regs.into_iter().enumerate() {
                add_device_address_config(
                    &mut devices,
                    &node_path,
                    reg.start as usize,
                    (reg.end - reg.start) as usize,
                    index,
                    is_pci.then_some("ecam"),
                );
            }
        }

        Ok(devices)
    }

    fn interrupts(
        &self,
        vm_cfg: &AxVMConfig,
        crate_cfg: &GuestConfig,
    ) -> AxVmResult<Vec<PassthroughInterrupt>> {
        let fdt = &self.guest;
        let host_fdt = self.host.as_ref();
        let decode_interrupt = super::selected_guest_fdt_policy().decode_interrupt;
        let physical_fdt = host_fdt.unwrap_or(fdt);
        let physical_handles = references::phandle_index(physical_fdt)?;
        #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
        let guest_handles = host_fdt
            .map(|_| references::phandle_index(fdt))
            .transpose()?;
        let excluded_paths = excluded_device_paths(vm_cfg, crate_cfg);
        let guest_console_paths = super::serial::host_owned_serial_paths(fdt)?;
        let reserved_host_irqs =
            reserved_host_interrupts(physical_fdt, &physical_handles, &excluded_paths)?;
        let mut passthrough_interrupts = Vec::new();

        for node_id in fdt.iter_node_ids() {
            let Some(node) = fdt.node(node_id) else {
                continue;
            };
            let name = node.name();
            let path = fdt.path_of(node_id);
            if !self.selected_paths.contains(&path)
            || !super::device::node_enabled(fdt, node_id)
            || is_excluded_node_path(&path, &excluded_paths)
            // Guest-only descriptions do not own host MMIO or IRQ resources.
            || !super::device::owns_device_resources(node)
            // Guest CPU identities may be synthesized for over-subscription;
            // CPU-local interrupt providers belong to the machine model.
            || path == "/cpus"
            || path.starts_with("/cpus/")
            || name.starts_with("memory")
            || is_reserved_memory_path(&path)
            || is_partition_like_node(node, &path)
            || super::interrupt::is_host_owned_interrupt_provider(node)
            || guest_console_paths.contains(&path)
            {
                continue;
            }

            // Guest firmware may project an APLIC source onto a virtual PLIC.
            // Configure the physical controller from its own firmware identity.
            let physical_id = physical_fdt.get_by_path_id(&path).ok_or_else(|| {
                AxVmError::invalid_config(format!(
                    "passthrough device {path} is absent from host firmware"
                ))
            })?;
            validate_host_device(physical_fdt, physical_id, &path, crate_cfg)?;
            let view = physical_fdt.view_typed(physical_id).ok_or_else(|| {
                AxVmError::invalid_config(format!(
                    "passthrough device {path} has no host firmware view"
                ))
            })?;
            let first_route = passthrough_interrupts.len();
            for reference in references::interrupts(physical_fdt, &physical_handles, view)? {
                if let Some(interrupt) =
                    decode_host_controller_interrupt(physical_fdt, &reference, decode_interrupt)?
                {
                    if vm_cfg
                        .excluded_passthrough_irq_sources()
                        .contains(&interrupt.source)
                        || reserved_host_irqs.contains(&(reference.controller, interrupt.source))
                    {
                        return Err(AxVmError::invalid_config(format!(
                            "passthrough device {path} shares host-owned interrupt source {:#x}",
                            interrupt.source
                        )));
                    }
                    trace!(
                        "node: {path}, passthrough interrupt source: {:#x}, trigger: {:?}",
                        interrupt.source, interrupt.trigger
                    );
                    passthrough_interrupts.push(interrupt);
                }
            }
            // Optional host firmware normally leaves MMIO to the guest.
            // A route taken from the host must still refer to the same device.
            if !super::selected_guest_fdt_policy().require_host_resources
                && host_fdt.is_some()
                && passthrough_interrupts.len() != first_route
            {
                validate_host_mmio(
                    physical_fdt,
                    physical_id,
                    &path,
                    &cpu_registers(fdt, node_id)?,
                    &cpu_pci_ranges(fdt, node_id)?,
                )?;
            }
            #[cfg(target_arch = "aarch64")]
            if let Some(handles) = &guest_handles {
                // The vGIC preserves SPI numbers. Guest bindings may encode
                // flags differently, so only host firmware sets the physical trigger.
                let guest = fdt.view_typed(node_id).ok_or_else(|| {
                    AxVmError::invalid_config(format!("missing guest device {path}"))
                })?;
                for interrupt in references::interrupts(fdt, handles, guest)? {
                    if let Some(spi) =
                        decode_host_controller_interrupt(fdt, &interrupt, decode_interrupt)?
                        && !passthrough_interrupts[first_route..]
                            .iter()
                            .any(|route| route.source == spi.source)
                    {
                        return Err(AxVmError::invalid_config(format!(
                            "passthrough device {path} guest SPI {} has no matching host route",
                            spi.source
                        )));
                    }
                }
            }
            #[cfg(target_arch = "riscv64")]
            if let Some(handles) = &guest_handles {
                let physical_sources = passthrough_interrupts[first_route..]
                    .iter()
                    .map(|irq| irq.source)
                    .collect::<Vec<_>>();
                validate_guest_plic_sources(fdt, handles, node_id, &path, &physical_sources)?;
            }
        }

        // Every direct guest parent above is an enabled PLIC. Before
        // publishing bare source numbers, prove that they all refer to the
        // same controller. The physical tree may instead contain an APLIC.
        #[cfg(target_arch = "riscv64")]
        if guest_handles.is_some() && !passthrough_interrupts.is_empty() {
            super::interrupt::guest_plic_controller(fdt)?;
        }
        Ok(passthrough_interrupts)
    }
}

#[cfg(test)]
fn resolve_passthrough(
    vm_cfg: &mut AxVMConfig,
    crate_cfg: &GuestConfig,
    dtb: &[u8],
    host_dtb: Option<&[u8]>,
) -> AxVmResult {
    resolve_projected_passthrough(vm_cfg, crate_cfg, dtb, host_dtb, &[])
}

pub(super) fn resolve_projected_passthrough(
    vm_cfg: &mut AxVMConfig,
    crate_cfg: &GuestConfig,
    dtb: &[u8],
    host_dtb: Option<&[u8]>,
    gpio_phandles: &[u32],
) -> AxVmResult {
    let firmware = PassthroughFirmware::discover(vm_cfg, dtb, host_dtb, gpio_phandles)?;
    let routes = firmware.interrupts(vm_cfg, crate_cfg)?;
    let policy = super::selected_guest_fdt_policy();
    let host = policy.mapping_authority(firmware.host.as_ref(), &routes)?;
    let devices = firmware.mappings(vm_cfg, crate_cfg, host)?;
    // Route conflict checking is the last fallible step before publication.
    vm_cfg.add_pass_through_irqs(routes)?;
    replace_devices(vm_cfg, devices);
    Ok(())
}

fn replace_devices(vm_cfg: &mut AxVMConfig, devices: Vec<HostDeviceAssignment>) {
    vm_cfg.clear_pass_through_devices();
    for device in devices {
        vm_cfg.add_pass_through_device(device);
    }
}

#[cfg(test)]
pub fn parse_passthrough_devices_address(
    vm_cfg: &mut AxVMConfig,
    crate_cfg: &GuestConfig,
    dtb: &[u8],
    host_dtb: Option<&[u8]>,
) -> AxVmResult {
    let firmware = PassthroughFirmware::discover(vm_cfg, dtb, host_dtb, &[])?;
    let devices = firmware.mappings(vm_cfg, crate_cfg, firmware.host.as_ref())?;
    replace_devices(vm_cfg, devices);
    Ok(())
}

#[cfg(test)]
pub fn parse_vm_interrupt(
    vm_cfg: &mut AxVMConfig,
    crate_cfg: &GuestConfig,
    dtb: &[u8],
    host_dtb: Option<&[u8]>,
) -> AxVmResult {
    let firmware = PassthroughFirmware::discover(vm_cfg, dtb, host_dtb, &[])?;
    vm_cfg.add_pass_through_irqs(firmware.interrupts(vm_cfg, crate_cfg)?)
}

// Both lookups use the same physical tree, so a controller node and its
// local source identify the line even if guest firmware omits the console.
fn reserved_host_interrupts(
    fdt: &Fdt,
    handles: &BTreeMap<u32, NodeId>,
    excluded_paths: &[String],
) -> AxVmResult<BTreeSet<(NodeId, u32)>> {
    let console_paths = super::serial::host_owned_serial_paths(fdt)?;
    let decode_interrupt = super::selected_guest_fdt_policy().decode_interrupt;
    let mut reserved = BTreeSet::new();
    for node_id in fdt.iter_node_ids() {
        let path = fdt.path_of(node_id);
        if !console_paths.contains(&path) && !is_excluded_node_path(&path, excluded_paths) {
            continue;
        }
        let Some(view) = fdt.view_typed(node_id) else {
            continue;
        };
        // Controllers' upstream inputs are not physical device sources.
        if super::interrupt::is_host_owned_interrupt_provider(view.as_node()) {
            continue;
        }
        for interrupt in references::interrupts(fdt, handles, view)? {
            if let Some(route) =
                decode_host_controller_interrupt(fdt, &interrupt, decode_interrupt)?
            {
                reserved.insert((interrupt.controller, route.source));
            }
        }
    }
    Ok(reserved)
}

#[cfg(target_arch = "riscv64")]
fn validate_guest_plic_sources(
    fdt: &Fdt,
    handles: &BTreeMap<u32, NodeId>,
    node: NodeId,
    path: &str,
    physical_sources: &[u32],
) -> AxVmResult {
    let guest_device = fdt.view_typed(node).ok_or_else(|| {
        AxVmError::invalid_config(format!("passthrough device {path} is missing"))
    })?;
    let mut guest_sources = Vec::new();
    for interrupt in references::interrupts(fdt, handles, guest_device)? {
        let controller = fdt
            .view_typed(interrupt.controller)
            .ok_or_else(|| AxVmError::invalid_config("guest interrupt parent is missing"))?;
        if !super::interrupt::is_plic_provider(controller.as_node()) {
            continue;
        }
        let [source] = interrupt.specifier.as_slice() else {
            return Err(AxVmError::invalid_config(
                "expected a single guest PLIC interrupt cell",
            ));
        };
        let ndev = controller
            .as_node()
            .get_property("riscv,ndev")
            .and_then(fdt_edit::Property::get_u32);
        if !super::device::node_enabled(fdt, controller.id())
            || !ndev.is_some_and(|max| (1..=max).contains(source))
        {
            return Err(AxVmError::invalid_config(format!(
                "passthrough device {path} cannot use guest PLIC source {source} \
                 (riscv,ndev={ndev:?})"
            )));
        }
        guest_sources.push(*source);
    }
    // The bridge injects the physical source number into the virtual PLIC.
    if guest_sources != physical_sources {
        return Err(AxVmError::invalid_config(format!(
            "passthrough device {path} guest PLIC interrupts {guest_sources:?} must match host \
             external interrupt sources {physical_sources:?}"
        )));
    }
    Ok(())
}

pub fn update_provided_fdt(
    provided_dtb: &[u8],
    host_dtb: Option<&[u8]>,
    crate_config: &GuestConfig,
) -> AxVmResult<Vec<u8>> {
    let patch_provided = super::selected_guest_fdt_policy().patch_provided;
    let bytes = patch_provided(provided_dtb, host_dtb, crate_config)?;
    let mut tree = super::tree::FdtTree::from_bytes(&bytes)?;
    super::disabled::apply(&mut tree, crate_config)?;
    Ok(tree.finish())
}

#[cfg(test)]
mod tests {
    use std::{string::ToString, vec, vec::Vec};

    use axvm_types::HostDeviceAssignment;
    use axvmconfig::{GuestConfig, GuestDevices, GuestProfile, PhysicalDeviceRef};
    use fdt_edit::{Fdt, Node};
    use fdt_raw::RegInfo;

    use super::{
        align_reserved_region_4k, collect_scmi_allowed_clock_ids, host_affinity_mask,
        parse_passthrough_devices_address, parse_vm_interrupt, reserve_excluded_device_ranges,
        resolve_phys_cpu_sets, setup_guest_fdt_from_vmm,
        validate_native_power_protection_with_capability,
    };
    use crate::config::{AxVMConfig, AxVMConfigParams, PhysCpuList};

    #[cfg(all(
        feature = "host-test",
        any(target_arch = "aarch64", target_arch = "riscv64")
    ))]
    fn initialize_single_cpu_host() {
        ax_percpu::host_test::initialize(core::num::NonZeroU32::MIN)
            .expect("initialize the shared one-CPU host layout");
    }

    #[test]
    fn root_baseline_whitelists_guest_storage_scmi_clocks() {
        let _guard = crate::native_power::test_serial_guard();
        rdif_cpufreq::native::reset_host_state_for_test();
        let host = include_bytes!(
            "../../../../../../../platforms/axplat-dyn/boards/orangepi-5-plus/hardware/\
             orangepi-5-plus-robot-uart6.dtb"
        );
        let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
            id: 1,
            name: "storage".into(),
            phys_cpu_ls: PhysCpuList::new(1, Some(vec![0]), None),
            pass_through_devices: vec![HostDeviceAssignment {
                name: "/".into(),
                ..Default::default()
            }],
            guest_profile: crate::config::GuestProfile::Passthrough,
            ..Default::default()
        });
        let crate_cfg = GuestConfig {
            base: axvmconfig::VMBaseConfig {
                guest_type: GuestProfile::Passthrough,
                phys_cpu_ids: Some(vec![0]),
                cpu_num: 1,
                ..Default::default()
            },
            devices: GuestDevices::default(),
            ..Default::default()
        };
        let guest_dtb = setup_guest_fdt_from_vmm(host, &mut vm_cfg, &crate_cfg)
            .unwrap()
            .bytes;
        let guest = Fdt::from_bytes(&guest_dtb).unwrap();
        assert!(guest.get_by_path_id("/mmc@fe2c0000").is_some());
        let allowed = vm_cfg.scmi_allowed_clock_ids();
        for id in [0x09, 0x17] {
            assert!(
                allowed.contains(&id),
                "guest-assigned mmc clock {id:#x} missing from whitelist: {allowed:x?}"
            );
        }
        rdif_cpufreq::native::reset_host_state_for_test();
    }

    #[test]
    fn protected_supply_reference_keeps_guest_storage_scmi_clocks() {
        use rdif_cpufreq::native::{
            NativeCpuResource, NativeDomainResource, NativeMmioRange, NativePowerResources,
            NativeProviderResource, NativeVoltageDomainResource, ScmiProxyError,
            VoltageDomainProxy, install_voltage_domain_proxy, publish_native_power_resources,
        };

        struct FakeVoltageProxy;

        impl VoltageDomainProxy for FakeVoltageProxy {
            fn voltage(&self, _domain_id: u32) -> Result<u32, ScmiProxyError> {
                Ok(3_300_000)
            }

            fn set_voltage(&self, _domain_id: u32, microvolt: u32) -> Result<u32, ScmiProxyError> {
                Ok(microvolt)
            }

            fn restore_default(&self, _domain_id: u32) -> Result<(), ScmiProxyError> {
                Ok(())
            }
        }

        struct ResetPower;
        impl Drop for ResetPower {
            fn drop(&mut self) {
                rdif_cpufreq::native::reset_host_state_for_test();
            }
        }

        let _guard = crate::native_power::test_serial_guard();
        rdif_cpufreq::native::reset_host_state_for_test();
        let _reset = ResetPower;
        install_voltage_domain_proxy(std::sync::Arc::new(FakeVoltageProxy)).unwrap();
        publish_native_power_resources(NativePowerResources {
            domains: vec![NativeDomainResource {
                id: rdif_cpufreq::DomainId::new(0),
                hardware_cpu_ids: vec![0],
                opp_frequencies_hz: vec![1_000_000_000],
                provider_refs: vec![],
            }],
            cpus: vec![NativeCpuResource {
                hardware_id: 0,
                domain_index: 0,
                provider_refs: vec![],
                opp_frequencies_hz: vec![1_000_000_000],
            }],
            providers: vec![
                NativeProviderResource {
                    phandle: 1,
                    path: "/spi@feb20000".into(),
                    mutable: true,
                    mmio: vec![NativeMmioRange::new(0xfeb2_0000, 0x1000)],
                    specifiers: vec![vec![]],
                    firmware_channel: None,
                },
                NativeProviderResource {
                    phandle: 0x11b,
                    path: "/spi@feb20000/rk806single@0/regulators/PLDO_REG5".into(),
                    mutable: false,
                    mmio: vec![],
                    specifiers: vec![vec![]],
                    firmware_channel: None,
                },
            ],
            voltage_domains: vec![NativeVoltageDomainResource {
                domain_id: 0,
                name: "vccio_sd_s0".into(),
                provider_phandle: 0x11b,
                provider_path: "/spi@feb20000/rk806single@0/regulators/PLDO_REG5".into(),
                levels_uv: vec![1_800_000, 3_300_000],
            }],
            ..Default::default()
        })
        .unwrap();
        let host = include_bytes!(
            "../../../../../../../platforms/axplat-dyn/boards/orangepi-5-plus/hardware/\
             orangepi-5-plus-robot-uart6.dtb"
        );
        let storage_vm = || {
            AxVMConfig::new(AxVMConfigParams {
                id: 1,
                name: "storage".into(),
                phys_cpu_ls: PhysCpuList::new(1, Some(vec![0]), None),
                pass_through_devices: vec![HostDeviceAssignment {
                    name: "/".into(),
                    ..Default::default()
                }],
                guest_profile: crate::config::GuestProfile::Passthrough,
                ..Default::default()
            })
        };
        let crate_cfg = GuestConfig {
            base: axvmconfig::VMBaseConfig {
                guest_type: GuestProfile::Passthrough,
                phys_cpu_ids: Some(vec![0]),
                cpu_num: 1,
                ..Default::default()
            },
            devices: GuestDevices::default(),
            ..Default::default()
        };
        for name in ["host-mediated-gpio@b000000", "host-mediated-vqmmc-0"] {
            let mut tree = Fdt::from_bytes(host).unwrap();
            let id = tree.add_node(tree.root_id(), Node::new(name));
            tree.view_typed_mut(id)
                .unwrap()
                .set_regs(&[RegInfo::new(0xb000000, Some(4))]);
            let bytes = tree.encode();
            let mut cfg = crate_cfg.clone();
            cfg.devices.passthrough.push(PhysicalDeviceRef {
                path: format!("/{name}"),
            });
            for origin in ["generated", "supplied", "host-only"] {
                let mut vm = storage_vm();
                vm.add_pass_through_device(HostDeviceAssignment {
                    name: format!("/{name}"),
                    ..Default::default()
                });
                let result = match origin {
                    "generated" => setup_guest_fdt_from_vmm(&bytes, &mut vm, &cfg),
                    "supplied" => {
                        super::super::create::sanitize_provided_guest_fdt(&bytes, &vm, None)
                    }
                    _ => super::super::create::sanitize_provided_guest_fdt(host, &vm, Some(&tree)),
                };
                assert!(
                    matches!(result, Err(crate::AxVmError::InvalidConfig { ref detail }) if detail.contains(name)),
                    "expected a conflicting power provider at /{name}, origin={origin}"
                );
                assert!(vm.mediated_voltage_domains().is_empty());
                assert!(vm.pass_through_irqs().is_empty());
                assert!(vm.pass_through_devices().iter().all(|dev| dev.length == 0));
            }
        }
        let mut vm_cfg = storage_vm();
        let projected = setup_guest_fdt_from_vmm(host, &mut vm_cfg, &crate_cfg).unwrap();
        let guest_dtb = &projected.bytes;
        let guest = Fdt::from_bytes(guest_dtb).unwrap();
        let mmc = guest.get_by_path_id("/mmc@fe2c0000").unwrap();
        let vqmmc = guest
            .node(mmc)
            .unwrap()
            .get_property("vqmmc-supply")
            .and_then(|property| property.get_u32())
            .expect("MMC keeps a resolvable vqmmc supply");
        let regulator_id = guest
            .get_by_phandle_id(vqmmc.into())
            .expect("vqmmc proxy node exists");
        assert_eq!(guest.path_of(regulator_id), "/host-mediated-vqmmc-0");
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
            "mediated vqmmc must preserve guest UHS capability"
        );
        assert!(
            guest
                .node(mmc)
                .unwrap()
                .get_property("cap-sd-highspeed")
                .is_some()
        );
        assert_eq!(projected.power.domains.len(), 1);
        let spi = guest.get_by_path_id("/spi@feb20000").unwrap();
        assert!(guest.node(spi).unwrap().get_property("reg").is_none());
        let allowed = vm_cfg.scmi_allowed_clock_ids();
        for id in [0x09, 0x17] {
            assert!(
                allowed.contains(&id),
                "guest-assigned mmc clock {id:#x} missing from whitelist: {allowed:x?}"
            );
        }
        #[cfg(target_arch = "aarch64")]
        let supplied = {
            #[cfg(feature = "host-test")]
            initialize_single_cpu_host();
            let mut vm = storage_vm();
            // Apply the same PCI bridge exclusions as the generated root baseline.
            for path in vm_cfg.excluded_devices().iter().flatten() {
                vm.exclude_device_path(path.clone());
            }
            let projected =
                super::super::build_guest_dtb(&mut vm, &crate_cfg, Some(host.to_vec()), Some(host))
                    .unwrap()
                    .unwrap();
            (vm, projected)
        };
        // Only the Arm interrupt parser can resolve this board's GIC specifiers.
        #[cfg(target_arch = "aarch64")]
        for (mut vm_cfg, firmware) in [(vm_cfg, projected), supplied] {
            let image = firmware
                .resolve_passthrough(&mut vm_cfg, &crate_cfg, Some(host))
                .unwrap();
            let guest = Fdt::from_bytes(image.as_bytes()).unwrap();
            assert_eq!(vm_cfg.mediated_voltage_domains().len(), 1);
            let supply = guest
                .get_by_path("/mmc@fe2c0000")
                .unwrap()
                .as_node()
                .get_property("vqmmc-supply")
                .unwrap()
                .get_u32()
                .unwrap();
            let regulator = guest.get_by_phandle_id(supply.into()).unwrap();
            let gpio = guest
                .node(regulator)
                .unwrap()
                .get_property("gpios")
                .unwrap()
                .get_u32_iter()
                .next()
                .unwrap();
            assert_eq!(
                guest.path_of(guest.get_by_phandle_id(gpio.into()).unwrap()),
                "/host-mediated-gpio@b000000"
            );
            let devices = vm_cfg.pass_through_devices();
            assert!(devices.iter().any(|dev| dev.base_gpa == 0xfe2c_0000));
            assert!(!devices.iter().any(|dev| dev.base_gpa == 0x0b00_0000));
        }
    }

    #[test]
    fn manifest_requirement_depends_on_compiled_protection_capability() {
        let _guard = crate::native_power::test_serial_guard();
        rdif_cpufreq::native::reset_host_state_for_test();
        let mut host = Fdt::new();
        let root = host.root_id();
        let firmware = host.add_node(root, Node::new("firmware"));
        host.node_mut(firmware)
            .unwrap()
            .set_property(super::super::tree::prop_string(
                "compatible",
                "arm,scmi-smc",
            ));
        let bytes = host.encode();
        let host = Fdt::from_bytes(bytes.as_ref()).unwrap();
        assert!(
            validate_native_power_protection_with_capability(&host, false)
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            validate_native_power_protection_with_capability(&host, true),
            Err(crate::AxVmError::Unsupported { .. })
        ));
        rdif_cpufreq::native::reset_host_state_for_test();
    }

    #[test]
    fn scmi_clock_whitelist_skips_consumers_with_unresolved_references() {
        let mut host = Fdt::new();
        let root = host.root_id();
        let firmware = host.add_node(root, Node::new("firmware"));
        host.node_mut(firmware)
            .unwrap()
            .set_property(super::super::tree::prop_string(
                "compatible",
                "arm,scmi-smc",
            ));
        let protocol = host.add_node(firmware, Node::new("protocol@14"));
        host.node_mut(protocol)
            .unwrap()
            .set_property(prop_u32("reg", 0x14));
        host.node_mut(protocol)
            .unwrap()
            .set_property(prop_u32("#clock-cells", 1));
        host.node_mut(protocol)
            .unwrap()
            .set_property(prop_u32("phandle", 15));
        let host_bytes = host.encode();

        let mut guest = Fdt::new();
        let guest_root = guest.root_id();
        guest
            .node_mut(guest_root)
            .unwrap()
            .set_property(prop_u32("#address-cells", 2));
        guest
            .node_mut(guest_root)
            .unwrap()
            .set_property(prop_u32("#size-cells", 2));
        let provider = guest.add_node(guest_root, Node::new("scmi-clock"));
        guest
            .node_mut(provider)
            .unwrap()
            .set_property(prop_u32("phandle", 15));
        guest
            .node_mut(provider)
            .unwrap()
            .set_property(prop_u32("#clock-cells", 1));
        let consumer = guest.add_node(guest_root, Node::new("consumer"));
        guest
            .node_mut(consumer)
            .unwrap()
            .set_property(super::super::tree::prop_string(
                "compatible",
                "test,consumer",
            ));
        guest
            .node_mut(consumer)
            .unwrap()
            .set_property(prop_u32_list("clocks", &[15, 9]));
        guest
            .node_mut(consumer)
            .unwrap()
            .set_property(prop_u32_list("phys", &[0x108]));
        let dangling = guest.encode();
        let host = Fdt::from_bytes(host_bytes.as_ref()).unwrap();
        assert!(
            collect_scmi_allowed_clock_ids(&host, dangling.as_ref(), &[])
                .unwrap()
                .is_empty()
        );
        guest.node_mut(consumer).unwrap().remove_property("phys");
        let valid = guest.encode();
        assert_eq!(
            collect_scmi_allowed_clock_ids(&host, valid.as_ref(), &[]).unwrap(),
            std::vec![9]
        );
    }

    #[test]
    fn scmi_doorbell_requires_the_assigned_host_mailbox() {
        use super::{super::tree::prop_string, assigned_scmi_smc};

        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        let mailbox = fdt.add_node(root, Node::new("mailbox@4000"));
        fdt.view_typed_mut(mailbox)
            .unwrap()
            .set_regs(&[RegInfo::new(0x4000, Some(0x100))]);
        let node = fdt.node_mut(mailbox).unwrap();
        node.set_property(prop_string("compatible", "arm,scmi-shmem"));
        node.set_property(prop_u32("phandle", 3));
        let service = fdt.add_node(root, Node::new("scmi"));
        let node = fdt.node_mut(service).unwrap();
        node.set_property(prop_string("compatible", "arm,scmi-smc"));
        node.set_property(prop_u32("arm,smc-id", 0x8200_0042));
        node.set_property(prop_u32("shmem", 3));

        // Parse the published tree so phandles use the same index as boot.
        let fdt = Fdt::from_bytes(fdt.encode().as_ref()).unwrap();
        let mut assignments = [HostDeviceAssignment {
            name: "/mailbox@4000".into(),
            base_gpa: 0x4000,
            base_hpa: 0x4000,
            length: 0x100,
        }];
        assert_eq!(assigned_scmi_smc(&fdt, &[]), None);
        assert_eq!(assigned_scmi_smc(&fdt, &assignments), Some(0x8200_0042));
        assignments[0].base_hpa = 0x8000;
        assert_eq!(assigned_scmi_smc(&fdt, &assignments), None);
    }

    #[test]
    fn unbacked_reservations_are_removed_without_adding_mappings() {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        let reserved = fdt.add_node(root, Node::new("reserved-memory"));
        fdt.node_mut(reserved)
            .unwrap()
            .set_property(prop_u32("#address-cells", 2));
        fdt.node_mut(reserved)
            .unwrap()
            .set_property(prop_u32("#size-cells", 2));
        let region = fdt.add_node(reserved, Node::new("buffer@4000"));
        fdt.view_typed_mut(region)
            .unwrap()
            .set_regs(&[RegInfo::new(0x4000, Some(0x1000))]);
        let dynamic = fdt.add_node(reserved, Node::new("dynamic"));
        fdt.node_mut(dynamic)
            .unwrap()
            .set_property(prop_u32_list("size", &[0, 0x1000]));
        let shared = fdt.add_node(reserved, Node::new("pool@2000"));
        fdt.view_typed_mut(shared)
            .unwrap()
            .set_regs(&[RegInfo::new(0x2000, Some(0x2000))]);
        let cfg = GuestConfig::default();
        let bytes = super::update_provided_fdt(fdt.encode().as_ref(), None, &cfg).unwrap();
        super::validate_reserved_memory(&bytes).unwrap();
        let mut guest = super::super::tree::FdtTree::from_bytes(&bytes).unwrap();
        assert!(
            guest
                .inner()
                .get_by_path("/reserved-memory/buffer@4000")
                .is_some()
        );
        let memory = [0x2000usize, 0x3000].map(|base| crate::VMMemoryRegion {
            access: crate::GuestRamAccess::HostShared,
            gpa: base.into(),
            hpa: (base + 0x10000).into(),
            hva: (base + 0x20000).into(),
            size: 0x1000,
        });
        super::super::reserved::retain_backed(&mut guest, &memory).unwrap();
        assert!(
            guest
                .inner()
                .get_by_path("/reserved-memory/pool@2000")
                .is_some()
        );
        assert!(
            guest
                .inner()
                .get_by_path("/reserved-memory/dynamic")
                .is_some()
        );
        assert!(
            guest
                .inner()
                .get_by_path("/reserved-memory/buffer@4000")
                .is_none()
        );

        let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
            pass_through_devices: vec![HostDeviceAssignment {
                name: "/reserved-memory".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        parse_passthrough_devices_address(&mut vm_cfg, &cfg, &bytes, Some(&bytes)).unwrap();
        assert!(vm_cfg.pass_through_devices().is_empty());
        fdt.node_mut(region)
            .unwrap()
            .set_property(prop_u32("phandle", 7));
        let device = fdt.add_node(root, Node::new("consumer"));
        fdt.node_mut(device)
            .unwrap()
            .set_property(prop_u32("memory-region", 7));
        let mut referenced =
            super::super::tree::FdtTree::from_bytes(fdt.encode().as_ref()).unwrap();
        assert!(super::super::reserved::retain_backed(&mut referenced, &memory).is_err());
        fdt.node_mut(region)
            .unwrap()
            .set_property(prop_u32_list("reg", &[u32::MAX, u32::MAX, 0, 1]));
        assert!(super::validate_reserved_memory(fdt.encode().as_ref()).is_err());
    }

    #[test]
    fn provided_fdt_removes_disabled_device_subtrees() {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        let disabled = fdt.add_node(root, Node::new("interrupt-controller@1000"));
        fdt.add_node(disabled, Node::new("child"));
        fdt.node_mut(disabled)
            .unwrap()
            .set_property(fdt_edit::Property::new("interrupt-controller", std::vec![]));
        fdt.node_mut(disabled)
            .unwrap()
            .set_property(super::super::tree::prop_string(
                "compatible",
                "brcm,bcm2711-l2-intc",
            ));
        let consumer = fdt.add_node(root, Node::new("interrupt-controller@1000-other"));
        fdt.node_mut(disabled)
            .unwrap()
            .set_property(prop_u32("phandle", 1));
        fdt.node_mut(disabled)
            .unwrap()
            .set_property(prop_u32("#clock-cells", 0));
        let aliases = fdt.add_node(root, Node::new("aliases"));
        fdt.node_mut(aliases)
            .unwrap()
            .set_property(super::super::tree::prop_string(
                "serial0",
                "/interrupt-controller@1000",
            ));
        let mut cfg = GuestConfig::default();
        cfg.devices.disabled.push(PhysicalDeviceRef {
            path: "/interrupt-controller@1000".into(),
        });
        let bytes = super::update_provided_fdt(fdt.encode().as_ref(), None, &cfg).unwrap();
        let guest = Fdt::from_bytes(&bytes).unwrap();
        assert!(guest.get_by_path_id("/interrupt-controller@1000").is_none());
        assert!(
            guest
                .get_by_path_id("/interrupt-controller@1000-other")
                .is_some()
        );
        assert!(
            guest
                .node(guest.get_by_path_id("/aliases").unwrap())
                .unwrap()
                .get_property("serial0")
                .is_none()
        );
        fdt.node_mut(consumer)
            .unwrap()
            .set_property(prop_u32("clocks", 1));
        let error = super::update_provided_fdt(fdt.encode().as_ref(), None, &cfg).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("/interrupt-controller@1000-other:clocks"));
        assert!(message.contains("provider /interrupt-controller@1000"));
    }

    fn prop_u32(name: &str, value: u32) -> fdt_edit::Property {
        let mut prop = fdt_edit::Property::new(name, std::vec![]);
        prop.set_u32_ls(&[value]);
        prop
    }

    fn prop_u32_list(name: &str, values: &[u32]) -> fdt_edit::Property {
        let mut prop = fdt_edit::Property::new(name, std::vec![]);
        prop.set_u32_ls(values);
        prop
    }

    fn fdt_with_excluded_devices() -> Vec<u8> {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        fdt.node_mut(root)
            .unwrap()
            .set_property(prop_u32("#address-cells", 2));
        fdt.node_mut(root)
            .unwrap()
            .set_property(prop_u32("#size-cells", 2));

        for (name, base, size) in [
            ("serial@10001234", 0x1000_1234, 0x100),
            ("gpio@10002000", 0x1000_2000, 0x1000),
        ] {
            let node = fdt.add_node(root, Node::new(name));
            fdt.view_typed_mut(node)
                .unwrap()
                .set_regs(&[RegInfo::new(base, Some(size))]);
        }

        fdt.encode().as_ref().to_vec()
    }

    fn set_test_interrupt_controller(node: &mut Node) {
        let (compatible, cells) = if cfg!(target_arch = "aarch64") {
            ("arm,gic-v3", 3)
        } else {
            ("riscv,plic0", 1)
        };
        node.set_property(super::super::tree::prop_string("compatible", compatible));
        node.set_property(prop_u32("#interrupt-cells", cells));
        #[cfg(target_arch = "riscv64")]
        node.set_property(prop_u32("riscv,ndev", 1023));
    }

    fn test_external_interrupt(source: u32) -> Vec<u32> {
        if cfg!(target_arch = "aarch64") {
            vec![0, source, 4]
        } else {
            vec![source]
        }
    }

    fn fdt_with_pci_hosts_and_endpoint() -> Vec<u8> {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        fdt.node_mut(root)
            .unwrap()
            .set_property(prop_u32("#address-cells", 2));
        fdt.node_mut(root)
            .unwrap()
            .set_property(prop_u32("#size-cells", 2));
        // A host FDT advertises its CPUs, and the guest keeps one
        // `/cpus/cpu@<id>` node per configured vCPU id, so the fixture carries
        // the CPU node the `phys_cpu_ids: [0]` configs below refer to.
        let cpus = fdt.add_node(root, Node::new("cpus"));
        fdt.node_mut(cpus)
            .unwrap()
            .set_property(prop_u32("#address-cells", 1));
        fdt.node_mut(cpus)
            .unwrap()
            .set_property(prop_u32("#size-cells", 0));
        let cpu0 = fdt.add_node(cpus, Node::new("cpu@0"));
        fdt.node_mut(cpu0)
            .unwrap()
            .set_property(super::super::tree::prop_string("device_type", "cpu"));
        fdt.view_typed_mut(cpu0)
            .unwrap()
            .set_regs(&[RegInfo::new(0, None)]);
        let intc = fdt.add_node(root, Node::new("interrupt-controller@0"));
        fdt.node_mut(intc)
            .unwrap()
            .set_property(fdt_edit::Property::new("interrupt-controller", std::vec![]));
        set_test_interrupt_controller(fdt.node_mut(intc).unwrap());
        fdt.node_mut(intc)
            .unwrap()
            .set_property(prop_u32("phandle", 1));

        let soc = fdt.add_node(root, Node::new("soc"));
        fdt.node_mut(soc)
            .unwrap()
            .set_property(prop_u32("#address-cells", 2));
        fdt.node_mut(soc)
            .unwrap()
            .set_property(prop_u32("#size-cells", 2));
        fdt.node_mut(soc)
            .unwrap()
            .set_property(prop_u32_list("ranges", &[]));
        let pci = fdt.add_node(soc, Node::new("pci@30000000"));
        fdt.node_mut(pci)
            .unwrap()
            .set_property(super::super::tree::prop_string("device_type", "pci"));
        fdt.view_typed_mut(pci)
            .unwrap()
            .set_regs(&[RegInfo::new(0x3000_0000, Some(0x1000_0000))]);
        let nvme = fdt.add_node(pci, Node::new("nvme@0"));
        fdt.node_mut(nvme)
            .unwrap()
            .set_property(prop_u32("interrupt-parent", 1));
        fdt.node_mut(nvme)
            .unwrap()
            .set_property(prop_u32_list("interrupts", &test_external_interrupt(11)));
        // A second host bridge on a window that does not touch the first one:
        // the baseline strip has to remove every bridge the guest does not name,
        // and touching windows would merge into a single reserved range. Its
        // endpoint lets a test reject a selector under a bridge that is
        // enumerated after another strippable bridge.
        let second = fdt.add_node(soc, Node::new("pci@60000000"));
        fdt.node_mut(second)
            .unwrap()
            .set_property(super::super::tree::prop_string("device_type", "pci"));
        fdt.view_typed_mut(second)
            .unwrap()
            .set_regs(&[RegInfo::new(0x6000_0000, Some(0x1000_0000))]);
        let ethernet = fdt.add_node(second, Node::new("ethernet@0"));
        fdt.node_mut(ethernet)
            .unwrap()
            .set_property(prop_u32("interrupt-parent", 1));
        fdt.node_mut(ethernet)
            .unwrap()
            .set_property(prop_u32_list("interrupts", &test_external_interrupt(12)));
        let virtio = fdt.add_node(soc, Node::new("virtio_mmio@10001000"));
        fdt.node_mut(virtio)
            .unwrap()
            .set_property(super::super::tree::prop_string("compatible", "virtio,mmio"));
        fdt.node_mut(virtio)
            .unwrap()
            .set_property(prop_u32("interrupt-parent", 1));
        fdt.node_mut(virtio)
            .unwrap()
            .set_property(prop_u32_list("interrupts", &test_external_interrupt(11)));
        fdt.view_typed_mut(virtio)
            .unwrap()
            .set_regs(&[RegInfo::new(0x1000_1000, Some(0x1000))]);
        fdt.encode().as_ref().to_vec()
    }

    fn fdt_with_serial_and_device_interrupts() -> Vec<u8> {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        let intc = fdt.add_node(root, Node::new("interrupt-controller@0"));
        fdt.node_mut(intc)
            .unwrap()
            .set_property(fdt_edit::Property::new("interrupt-controller", std::vec![]));
        set_test_interrupt_controller(fdt.node_mut(intc).unwrap());
        fdt.node_mut(intc)
            .unwrap()
            .set_property(prop_u32("phandle", 1));

        for (name, compatible, irq) in [
            ("serial@10000000", "ns16550a", 10),
            ("virtio_mmio@10001000", "virtio,mmio", 11),
        ] {
            let node = fdt.add_node(root, Node::new(name));
            fdt.node_mut(node)
                .unwrap()
                .set_property(super::super::tree::prop_string("compatible", compatible));
            fdt.node_mut(node)
                .unwrap()
                .set_property(prop_u32("interrupt-parent", 1));
            fdt.node_mut(node)
                .unwrap()
                .set_property(prop_u32_list("interrupts", &test_external_interrupt(irq)));
        }

        fdt.encode().as_ref().to_vec()
    }

    fn fdt_with_console_and_assignable_serial() -> Vec<u8> {
        fdt_with_console_and_assignable_serial_irq(11)
    }

    fn fdt_with_console_and_assignable_serial_irq(assignable_irq: u32) -> Vec<u8> {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        fdt.node_mut(root)
            .unwrap()
            .set_property(prop_u32("#address-cells", 2));
        fdt.node_mut(root)
            .unwrap()
            .set_property(prop_u32("#size-cells", 2));

        let intc = fdt.add_node(root, Node::new("interrupt-controller@0"));
        fdt.node_mut(intc)
            .unwrap()
            .set_property(fdt_edit::Property::new("interrupt-controller", std::vec![]));
        set_test_interrupt_controller(fdt.node_mut(intc).unwrap());
        fdt.node_mut(intc)
            .unwrap()
            .set_property(prop_u32("phandle", 1));

        for (name, base, irq) in [
            ("serial@10000000", 0x1000_0000, 10),
            ("serial@10001000", 0x1000_1000, assignable_irq),
        ] {
            let node = fdt.add_node(root, Node::new(name));
            fdt.node_mut(node)
                .unwrap()
                .set_property(super::super::tree::prop_string("compatible", "ns16550a"));
            fdt.node_mut(node)
                .unwrap()
                .set_property(prop_u32("interrupt-parent", 1));
            fdt.node_mut(node)
                .unwrap()
                .set_property(prop_u32_list("interrupts", &test_external_interrupt(irq)));
            fdt.view_typed_mut(node)
                .unwrap()
                .set_regs(&[RegInfo::new(base, Some(0x100))]);
        }

        let chosen = fdt.add_node(root, Node::new("chosen"));
        fdt.node_mut(chosen)
            .unwrap()
            .set_property(super::super::tree::prop_string(
                "stdout-path",
                "/serial@10000000:115200",
            ));
        fdt.encode().as_ref().to_vec()
    }

    fn fdt_with_nested_console_and_assignable_serial() -> Vec<u8> {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        fdt.node_mut(root)
            .unwrap()
            .set_property(prop_u32("#address-cells", 2));
        fdt.node_mut(root)
            .unwrap()
            .set_property(prop_u32("#size-cells", 2));

        let intc = fdt.add_node(root, Node::new("interrupt-controller@0"));
        fdt.node_mut(intc)
            .unwrap()
            .set_property(fdt_edit::Property::new("interrupt-controller", std::vec![]));
        set_test_interrupt_controller(fdt.node_mut(intc).unwrap());
        fdt.node_mut(intc)
            .unwrap()
            .set_property(prop_u32("phandle", 1));

        let console_bus = fdt.add_node(root, Node::new("console-bus"));
        let peripheral_bus = fdt.add_node(root, Node::new("peripherals"));
        let lookalike_bus = fdt.add_node(root, Node::new("peripherals-extra"));
        for bus in [console_bus, peripheral_bus, lookalike_bus] {
            fdt.node_mut(bus)
                .unwrap()
                .set_property(prop_u32("#address-cells", 2));
            fdt.node_mut(bus)
                .unwrap()
                .set_property(prop_u32("#size-cells", 2));
            fdt.node_mut(bus)
                .unwrap()
                .set_property(prop_u32_list("ranges", &[]));
        }

        fdt.node_mut(console_bus)
            .unwrap()
            .set_property(prop_u32_list("ranges", &[]));
        fdt.node_mut(peripheral_bus)
            .unwrap()
            .set_property(prop_u32_list(
                "ranges",
                &[0, 0x1000_0000, 0, 0x2000_0000, 0, 0x10000],
            ));
        // A child register without a bus mapping is a local offset.
        let local = fdt.add_node(peripheral_bus, Node::new("syscon"));
        fdt.node_mut(local)
            .unwrap()
            .set_property(prop_u32("#address-cells", 1));
        fdt.node_mut(local)
            .unwrap()
            .set_property(prop_u32("#size-cells", 1));
        let phy = fdt.add_node(local, Node::new("phy@4000"));
        fdt.view_typed_mut(phy)
            .unwrap()
            .set_regs(&[RegInfo::new(0x4000, Some(0x10))]);

        for (parent, name, base, irq) in [
            (console_bus, "serial@10000000", 0x1000_0000, 10),
            (peripheral_bus, "serial@10001000", 0x1000_1000, 11),
            (lookalike_bus, "serial@10002000", 0x1000_2000, 12),
        ] {
            let node = fdt.add_node(parent, Node::new(name));
            fdt.node_mut(node)
                .unwrap()
                .set_property(super::super::tree::prop_string("compatible", "ns16550a"));
            fdt.node_mut(node)
                .unwrap()
                .set_property(prop_u32("interrupt-parent", 1));
            fdt.node_mut(node)
                .unwrap()
                .set_property(prop_u32_list("interrupts", &test_external_interrupt(irq)));
            fdt.view_typed_mut(node)
                .unwrap()
                .set_regs(&[RegInfo::new(base, Some(0x100))]);
        }

        let chosen = fdt.add_node(root, Node::new("chosen"));
        fdt.node_mut(chosen)
            .unwrap()
            .set_property(super::super::tree::prop_string(
                "stdout-path",
                "/console-bus/serial@10000000:115200",
            ));
        fdt.encode().as_ref().to_vec()
    }

    fn fdt_with_platform_timer_and_device_interrupts() -> Vec<u8> {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        fdt.node_mut(root)
            .unwrap()
            .set_property(prop_u32("#address-cells", 2));
        fdt.node_mut(root)
            .unwrap()
            .set_property(prop_u32("#size-cells", 2));

        let intc = fdt.add_node(root, Node::new("interrupt-controller@0"));
        fdt.node_mut(intc)
            .unwrap()
            .set_property(fdt_edit::Property::new("interrupt-controller", std::vec![]));
        set_test_interrupt_controller(fdt.node_mut(intc).unwrap());
        fdt.node_mut(intc)
            .unwrap()
            .set_property(prop_u32("phandle", 1));

        for (name, compatible, base, irq) in [
            ("timer@10002000", "vendor,soc-timer", 0x1000_2000, 12),
            ("virtio_mmio@10001000", "virtio,mmio", 0x1000_1000, 11),
            ("gpio@10003000", "vendor,gpio", 0x1000_3000, 13),
        ] {
            let node = fdt.add_node(root, Node::new(name));
            fdt.node_mut(node)
                .unwrap()
                .set_property(super::super::tree::prop_string("compatible", compatible));
            fdt.node_mut(node)
                .unwrap()
                .set_property(prop_u32("interrupt-parent", 1));
            fdt.node_mut(node)
                .unwrap()
                .set_property(prop_u32_list("interrupts", &test_external_interrupt(irq)));
            fdt.view_typed_mut(node)
                .unwrap()
                .set_regs(&[RegInfo::new(base, Some(0x1000))]);
        }

        fdt.encode().as_ref().to_vec()
    }

    fn fdt_with_selectable_and_machine_owned_devices() -> Vec<u8> {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        fdt.node_mut(root)
            .unwrap()
            .set_property(prop_u32("#address-cells", 2));
        fdt.node_mut(root)
            .unwrap()
            .set_property(prop_u32("#size-cells", 2));

        for (name, compatible, base, size, cells, phandle) in [
            (
                "interrupt-controller@c000000",
                "riscv,plic0",
                0x0c00_0000,
                0x40_0000,
                1,
                1,
            ),
            (
                "interrupt-controller@d000000",
                "riscv,aplic",
                0x0d00_0000,
                0x4000,
                2,
                2,
            ),
            (
                "interrupt-controller@28000000",
                "riscv,imsics",
                0x2800_0000,
                0x1000,
                0,
                3,
            ),
        ] {
            let intc = fdt.add_node(root, Node::new(name));
            let node = fdt.node_mut(intc).unwrap();
            node.set_property(super::super::tree::prop_string("compatible", compatible));
            node.set_property(fdt_edit::Property::new("interrupt-controller", vec![]));
            node.set_property(prop_u32("#interrupt-cells", cells));
            node.set_property(prop_u32("phandle", phandle));
            if compatible == "riscv,plic0" {
                node.set_property(prop_u32("riscv,ndev", 9));
            } else if compatible == "riscv,aplic" {
                node.set_property(prop_u32("msi-parent", 3));
            } else if compatible == "riscv,imsics" {
                node.set_property(fdt_edit::Property::new("msi-controller", vec![]));
                node.set_property(prop_u32_list("interrupts-extended", &[10, 9]));
            }
            fdt.view_typed_mut(intc)
                .unwrap()
                .set_regs(&[RegInfo::new(base, Some(size))]);
        }

        let cpus = fdt.add_node(root, Node::new("cpus"));
        fdt.node_mut(cpus)
            .unwrap()
            .set_property(prop_u32("#address-cells", 1));
        fdt.node_mut(cpus)
            .unwrap()
            .set_property(prop_u32("#size-cells", 0));
        let cpu = fdt.add_node(cpus, Node::new("cpu@0"));
        fdt.node_mut(cpu)
            .unwrap()
            .set_property(super::super::tree::prop_string("device_type", "cpu"));
        fdt.view_typed_mut(cpu)
            .unwrap()
            .set_regs(&[RegInfo::new(0, None)]);
        let local = fdt.add_node(cpu, Node::new("interrupt-controller"));
        let node = fdt.node_mut(local).unwrap();
        node.set_property(super::super::tree::prop_string(
            "compatible",
            "riscv,cpu-intc",
        ));
        node.set_property(fdt_edit::Property::new("interrupt-controller", vec![]));
        node.set_property(prop_u32("#interrupt-cells", 1));
        node.set_property(prop_u32("phandle", 10));

        for (name, base) in [
            ("ethernet@10001000", 0x1000_1000),
            ("gpio@10002000", 0x1000_2000),
        ] {
            let node = fdt.add_node(root, Node::new(name));
            fdt.view_typed_mut(node)
                .unwrap()
                .set_regs(&[RegInfo::new(base, Some(0x1000))]);
            if name.starts_with("ethernet") {
                let node = fdt.node_mut(node).unwrap();
                node.set_property(prop_u32("interrupt-parent", 1));
                node.set_property(prop_u32("interrupts", 9));
            }
        }

        fdt.encode().as_ref().to_vec()
    }

    #[test]
    fn align_reserved_region_keeps_aligned_range() {
        assert_eq!(
            align_reserved_region_4k(0x1000, 0x2000),
            Some((0x1000, 0x2000))
        );
    }

    #[test]
    fn align_reserved_region_expands_to_cover_unaligned_bounds() {
        assert_eq!(
            align_reserved_region_4k(0x1100, 0x2500),
            Some((0x1000, 0x3000))
        );
    }

    #[test]
    fn align_reserved_region_rejects_zero_sized_range() {
        assert_eq!(align_reserved_region_4k(0x1000, 0), None);
    }

    #[test]
    fn phys_cpu_set_uses_runtime_logical_index_instead_of_fdt_order() {
        let cpu_nodes = [0, 1, 2, 3];
        let runtime_indices_by_hardware_id = [1, 2, 3, 0];

        let (cpu_sets, guest_cpu_ids) =
            resolve_phys_cpu_sets(&[0], &cpu_nodes, 4, |hardware_cpu_id| {
                runtime_indices_by_hardware_id.get(hardware_cpu_id).copied()
            })
            .unwrap();

        assert_eq!(cpu_sets, vec![0b0010]);
        assert_eq!(guest_cpu_ids, vec![0]);
    }

    #[test]
    fn phys_cpu_set_rejects_cpu_missing_from_runtime_topology() {
        let error = resolve_phys_cpu_sets(&[3], &[3], 4, |_| None).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("hardware CPU ID 0x3 is missing from the runtime topology")
        );
    }

    #[test]
    fn phys_cpu_set_rejects_logical_index_outside_affinity_mask() {
        let error = resolve_phys_cpu_sets(&[3], &[3], usize::MAX, |_| Some(usize::BITS as usize))
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("does not fit the host CPU affinity mask")
        );
    }

    #[test]
    fn phys_cpu_set_rejects_logical_index_outside_usable_host_cpus() {
        let error = resolve_phys_cpu_sets(&[3], &[3], 4, |_| Some(4)).unwrap_err();

        assert!(error.to_string().contains("outside the 4 usable host CPUs"));
    }

    #[test]
    fn host_affinity_mask_covers_every_host_cpu_up_to_the_mask_width() {
        assert_eq!(host_affinity_mask(0), Some(0));
        assert_eq!(host_affinity_mask(1), Some(0b1));
        assert_eq!(host_affinity_mask(4), Some(0b1111));
        // A host CPU count equal to the mask width is legal: usize::MAX selects
        // exactly those CPUs, so it must not be rejected as out of range.
        assert_eq!(host_affinity_mask(usize::BITS as usize), Some(usize::MAX));
        assert_eq!(host_affinity_mask(usize::BITS as usize + 1), None);
    }

    #[test]
    fn explicit_fdt_affinity_rejects_multi_cpu_masks() {
        let mask = 0b0011usize;
        let valid_masks = host_affinity_mask(4).unwrap();
        let error = super::validate_phys_cpu_set(mask, valid_masks, 4).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("must select exactly one host CPU")
        );
    }

    #[test]
    fn excluded_device_ranges_become_reserved_vm_ranges() {
        let dtb = fdt_with_excluded_devices();
        let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
            id: 0,
            name: "test".to_string(),
            phys_cpu_ls: PhysCpuList::new(1, None, None),
            ..Default::default()
        });
        let crate_cfg = GuestConfig {
            devices: GuestDevices {
                disabled: vec![PhysicalDeviceRef {
                    path: "/serial@10001234".to_string(),
                }],
                ..Default::default()
            },
            ..Default::default()
        };

        reserve_excluded_device_ranges(&mut vm_cfg, &crate_cfg, &dtb).unwrap();

        let ranges = vm_cfg.reserved_address_ranges();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].base_gpa, 0x1000_1000);
        assert_eq!(ranges[0].length, 0x1000);
    }

    #[test]
    fn physical_uart_is_reserved_without_user_exclusion() {
        let dtb = fdt_with_excluded_devices();
        let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
            id: 0,
            name: "test".to_string(),
            phys_cpu_ls: PhysCpuList::new(1, None, None),
            ..Default::default()
        });

        reserve_excluded_device_ranges(&mut vm_cfg, &GuestConfig::default(), &dtb).unwrap();

        assert!(
            vm_cfg
                .excluded_devices()
                .iter()
                .flatten()
                .any(|path| path == "/serial@10001234")
        );
        assert!(
            vm_cfg
                .reserved_address_ranges()
                .iter()
                .any(|range| range.base_gpa == 0x1000_1000 && range.length == 0x1000)
        );
    }

    #[test]
    fn implicit_root_passthrough_excludes_unassigned_pci_resources() {
        let dtb = fdt_with_pci_hosts_and_endpoint();
        let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
            id: 0,
            name: "test".to_string(),
            phys_cpu_ls: PhysCpuList::new(1, Some(vec![0]), None),
            pass_through_devices: vec![HostDeviceAssignment {
                name: "/".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        });
        let crate_cfg = GuestConfig {
            base: axvmconfig::VMBaseConfig {
                phys_cpu_ids: Some(vec![0]),
                guest_type: GuestProfile::Passthrough,
                ..Default::default()
            },
            ..Default::default()
        };

        let guest_dtb = setup_guest_fdt_from_vmm(&dtb, &mut vm_cfg, &crate_cfg)
            .unwrap()
            .bytes;
        let guest = Fdt::from_bytes(&guest_dtb).unwrap();

        assert!(guest.get_by_path_id("/soc/pci@30000000").is_none());
        assert!(guest.get_by_path_id("/soc/pci@30000000/nvme@0").is_none());
        assert!(guest.get_by_path_id("/soc/virtio_mmio@10001000").is_some());
        assert!(
            vm_cfg
                .reserved_address_ranges()
                .iter()
                .any(|range| { range.base_gpa == 0x3000_0000 && range.length == 0x1000_0000 })
        );
        #[cfg(not(target_arch = "riscv64"))]
        assert!(vm_cfg.excluded_passthrough_irq_sources().contains(&11));

        parse_passthrough_devices_address(&mut vm_cfg, &crate_cfg, &guest_dtb, Some(&guest_dtb))
            .unwrap();
        let error =
            parse_vm_interrupt(&mut vm_cfg, &crate_cfg, &guest_dtb, Some(&dtb)).unwrap_err();
        assert_eq!(
            error,
            crate::AxVmError::InvalidConfig {
                detail: "passthrough device /soc/virtio_mmio@10001000 shares host-owned interrupt \
                         source 0xb"
                    .to_string(),
            }
        );
    }

    #[test]
    fn root_passthrough_keeps_named_pci_host_bridge_and_strips_the_others() {
        let dtb = fdt_with_pci_hosts_and_endpoint();
        // Naming the bridge alone already includes its endpoint; naming the
        // bridge together with one of its endpoints must be accepted the same
        // way, keeping the bridge and endpoint while the unnamed bridge stays
        // stripped.
        let bridge_only: &[&str] = &["/", "/soc/pci@30000000"];
        let bridge_with_endpoint: &[&str] = &["/", "/soc/pci@30000000", "/soc/pci@30000000/nvme@0"];
        for selectors in [bridge_only, bridge_with_endpoint] {
            let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
                id: 0,
                name: "test".to_string(),
                phys_cpu_ls: PhysCpuList::new(1, Some(vec![0]), None),
                pass_through_devices: selectors
                    .iter()
                    .map(|name| HostDeviceAssignment {
                        name: (*name).to_string(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            });
            let crate_cfg = GuestConfig {
                base: axvmconfig::VMBaseConfig {
                    phys_cpu_ids: Some(vec![0]),
                    guest_type: GuestProfile::Passthrough,
                    ..Default::default()
                },
                devices: GuestDevices {
                    passthrough: selectors
                        .iter()
                        .map(|path| PhysicalDeviceRef {
                            path: (*path).to_string(),
                        })
                        .collect(),
                    ..Default::default()
                },
                ..Default::default()
            };

            let guest_dtb = setup_guest_fdt_from_vmm(&dtb, &mut vm_cfg, &crate_cfg)
                .unwrap()
                .bytes;
            let guest = Fdt::from_bytes(&guest_dtb).unwrap();

            assert!(
                guest.get_by_path_id("/soc/pci@30000000").is_some(),
                "selectors {selectors:?} dropped the named bridge"
            );
            assert!(
                guest.get_by_path_id("/soc/pci@30000000/nvme@0").is_some(),
                "selectors {selectors:?} dropped the endpoint of the named bridge"
            );
            assert!(guest.get_by_path_id("/soc/virtio_mmio@10001000").is_some());
            assert!(
                guest.get_by_path_id("/soc/pci@60000000").is_none(),
                "selectors {selectors:?} kept an unnamed bridge"
            );
        }
    }

    #[test]
    fn root_passthrough_rejects_endpoint_below_an_unnamed_pci_host_bridge() {
        let dtb = fdt_with_pci_hosts_and_endpoint();
        // The selector is under the second bridge so the first bridge is queued
        // for stripping before the rejection fires.
        let selectors = ["/", "/soc/pci@60000000/ethernet@0"];
        let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
            id: 0,
            name: "test".to_string(),
            phys_cpu_ls: PhysCpuList::new(1, Some(vec![0]), None),
            pass_through_devices: selectors
                .iter()
                .map(|name| HostDeviceAssignment {
                    name: (*name).to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        });
        let crate_cfg = GuestConfig {
            base: axvmconfig::VMBaseConfig {
                phys_cpu_ids: Some(vec![0]),
                guest_type: GuestProfile::Passthrough,
                ..Default::default()
            },
            devices: GuestDevices {
                passthrough: selectors
                    .iter()
                    .map(|path| PhysicalDeviceRef {
                        path: (*path).to_string(),
                    })
                    .collect(),
                ..Default::default()
            },
            ..Default::default()
        };

        // An endpoint selector under a host bridge the baseline strips is
        // ambiguous: the guest could only reach it by keeping the whole bridge,
        // which would also expose the bridge's other endpoints. The config has
        // to name the bridge explicitly, so reject the selector instead of
        // silently widening the passthrough set.
        let endpoint = "/soc/pci@60000000/ethernet@0";
        let bridge = "/soc/pci@60000000";
        let exclusions_before = vm_cfg.excluded_devices().to_vec();
        let error = setup_guest_fdt_from_vmm(&dtb, &mut vm_cfg, &crate_cfg).unwrap_err();
        assert_eq!(
            error,
            crate::AxVmError::InvalidConfig {
                detail: format!(
                    "passthrough selector {endpoint} is below PCI host bridge {bridge}, which the \
                     root baseline strips: list {bridge} explicitly so the endpoint and its \
                     bridge stay assigned, or drop the selector"
                ),
            }
        );
        // The rejected configuration must not leave the first bridge stripped
        // behind: the failure happens before any exclusion is applied.
        assert_eq!(vm_cfg.excluded_devices(), exclusions_before.as_slice());
    }

    #[test]
    fn virtualized_guest_maps_no_physical_device_for_an_empty_or_root_selector() {
        let dtb = fdt_with_pci_hosts_and_endpoint();
        let base = axvmconfig::VMBaseConfig {
            phys_cpu_ids: Some(vec![0]),
            guest_type: GuestProfile::Virtualized,
            ..Default::default()
        };

        // A virtualized guest starts from no physical devices, so neither an
        // empty selector list nor a runtime root selector may widen it. The
        // axvmconfig boundary rejects "/" for a virtualized guest in TOML, but
        // GuestConfig can also be built directly, so the parser keeps its own
        // guard: only a passthrough guest carries the root baseline.
        for selectors in [
            Vec::new(),
            vec![PhysicalDeviceRef {
                path: "/".to_string(),
            }],
        ] {
            let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
                id: 0,
                name: "test".to_string(),
                phys_cpu_ls: PhysCpuList::new(1, Some(vec![0]), None),
                pass_through_devices: selectors
                    .iter()
                    .map(PhysicalDeviceRef::unresolved_assignment)
                    .collect(),
                ..Default::default()
            });
            let crate_cfg = GuestConfig {
                base: base.clone(),
                devices: GuestDevices {
                    passthrough: selectors.clone(),
                    ..Default::default()
                },
                ..Default::default()
            };

            let guest_dtb = setup_guest_fdt_from_vmm(&dtb, &mut vm_cfg, &crate_cfg)
                .unwrap()
                .bytes;
            let guest = Fdt::from_bytes(&guest_dtb).unwrap();

            assert!(
                guest.get_by_path_id("/soc/virtio_mmio@10001000").is_none(),
                "selector list {selectors:?} handed a physical device to a virtualized guest"
            );
            assert!(guest.get_by_path_id("/soc/pci@30000000").is_none());
        }
    }

    fn native_manifest_for_bindings() -> rdif_cpufreq::native::NativePowerResources {
        use rdif_cpufreq::native::*;
        let refs = vec![
            NativeProviderRef::new("operating-points-v2", 2, vec![]),
            NativeProviderRef::new("clocks", 3, vec![]),
            NativeProviderRef::new("cpu-supply", 4, vec![]),
        ];
        NativePowerResources {
            domains: vec![NativeDomainResource {
                id: rdif_cpufreq::DomainId::new(0),
                hardware_cpu_ids: vec![0],
                opp_frequencies_hz: vec![1_000_000_000, 2_000_000_000],
                provider_refs: refs.clone(),
            }],
            cpus: vec![NativeCpuResource {
                hardware_id: 0,
                domain_index: 0,
                opp_frequencies_hz: vec![1_000_000_000, 2_000_000_000],
                provider_refs: refs,
            }],
            providers: vec![
                NativeProviderResource {
                    phandle: 2,
                    path: "/opp-table".into(),
                    mutable: false,
                    mmio: vec![],
                    specifiers: vec![vec![]],
                    firmware_channel: None,
                },
                NativeProviderResource {
                    phandle: 3,
                    path: "/clock".into(),
                    mutable: false,
                    mmio: vec![],
                    specifiers: vec![vec![]],
                    firmware_channel: None,
                },
                NativeProviderResource {
                    phandle: 4,
                    path: "/regulator".into(),
                    mutable: false,
                    mmio: vec![],
                    specifiers: vec![vec![]],
                    firmware_channel: None,
                },
            ],
            firmware_channels: vec![],
            read_only_refs: vec![],
            voltage_domains: vec![],
            thermal_refs: vec![],
            unsupported: None,
        }
    }

    #[test]
    fn native_dvfs_bindings_require_explicit_grant_and_dependencies() {
        let mut host = Fdt::from_bytes(&fdt_with_pci_hosts_and_endpoint()).unwrap();
        let cpu = host.get_by_path_id("/cpus/cpu@0").unwrap();
        let bindings = [
            ("operating-points-v2", "opp-table", 2),
            ("clocks", "clock", 3),
            ("cpu-supply", "regulator", 4),
        ];
        for (property, provider, id) in bindings {
            let node = host.add_node(host.root_id(), Node::new(provider));
            host.node_mut(node)
                .unwrap()
                .set_property(prop_u32("phandle", id));
            if property == "clocks" {
                host.node_mut(node)
                    .unwrap()
                    .set_property(prop_u32("#clock-cells", 0));
            }
            host.node_mut(cpu)
                .unwrap()
                .set_property(prop_u32(property, id));
        }
        // Match the test provider paths: Node::new("opp-table") gives /opp-table.
        let dtb = host.encode();

        let make_config = |selectors: &[&str], grant: bool| {
            let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
                id: 1,
                name: "native".into(),
                phys_cpu_ls: PhysCpuList::new(1, Some(vec![0]), Some(vec![1]))
                    .with_exclusive_vcpus(if grant { vec![0] } else { vec![] }),
                pass_through_devices: selectors
                    .iter()
                    .map(|path| HostDeviceAssignment {
                        name: (*path).to_string(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            });
            if grant {
                vm_cfg.set_native_power_grant(Some(
                    crate::native_power::NativePowerGrant::for_test(
                        1,
                        native_manifest_for_bindings(),
                    ),
                ));
            }
            vm_cfg
        };
        let guest_config = |selectors: &[&str]| GuestConfig {
            base: axvmconfig::VMBaseConfig {
                guest_type: GuestProfile::Passthrough,
                phys_cpu_ids: Some(vec![0]),
                ..Default::default()
            },
            devices: GuestDevices {
                passthrough: selectors
                    .iter()
                    .map(|path| PhysicalDeviceRef {
                        path: (*path).into(),
                    })
                    .collect(),
                ..Default::default()
            },
            ..Default::default()
        };

        // Without the host grant, the root baseline strips all physical CPU
        // power bindings.
        let root_config = guest_config(&["/"]);
        let mut host_config = make_config(&["/"], false);
        let bytes = setup_guest_fdt_from_vmm(dtb.as_ref(), &mut host_config, &root_config)
            .unwrap()
            .bytes;
        let guest = Fdt::from_bytes(&bytes).unwrap();
        let cpu = guest.get_by_path("/cpus/cpu@0").unwrap().as_node();
        for (property, ..) in bindings {
            assert!(
                cpu.get_property(property).is_none(),
                "host exposed {property}"
            );
        }

        // An explicit grant keeps the bindings only when every dependency is
        // selected and described by the immutable manifest. An explicit
        // selector that omits one dependency fails instead of widening scope.
        let mut granted = make_config(&["/"], true);
        let bytes = setup_guest_fdt_from_vmm(dtb.as_ref(), &mut granted, &root_config)
            .unwrap()
            .bytes;
        let guest = Fdt::from_bytes(&bytes).unwrap();
        let cpu = guest.get_by_path("/cpus/cpu@0").unwrap().as_node();
        for (property, provider, _) in bindings {
            let handle = cpu.get_property(property).unwrap().get_u32().unwrap();
            assert_eq!(
                guest.get_by_phandle(handle.into()).unwrap().path(),
                format!("/{provider}"),
                "{property}"
            );
        }

        let exact_selectors = ["/cpus", "/opp-table", "/clock", "/regulator"];
        let mut exact = make_config(&exact_selectors, true);
        setup_guest_fdt_from_vmm(dtb.as_ref(), &mut exact, &guest_config(&exact_selectors))
            .unwrap();

        let missing_selectors = ["/cpus", "/opp-table", "/clock"];
        let mut missing = make_config(&missing_selectors, true);
        let error = setup_guest_fdt_from_vmm(
            dtb.as_ref(),
            &mut missing,
            &guest_config(&missing_selectors),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("provider") || error.to_string().contains("missing"),
            "{error}"
        );
    }

    #[test]
    fn explicit_pci_passthrough_is_published() {
        let dtb = fdt_with_pci_hosts_and_endpoint();
        let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
            id: 0,
            name: "test".to_string(),
            phys_cpu_ls: PhysCpuList::new(1, Some(vec![0]), None),
            pass_through_devices: vec![HostDeviceAssignment {
                name: "/soc/pci@30000000".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        });
        let crate_cfg = GuestConfig {
            base: axvmconfig::VMBaseConfig {
                phys_cpu_ids: Some(vec![0]),
                guest_type: GuestProfile::Passthrough,
                ..Default::default()
            },
            devices: GuestDevices {
                passthrough: vec![PhysicalDeviceRef {
                    path: "/soc/pci@30000000".to_string(),
                }],
                ..Default::default()
            },
            ..Default::default()
        };

        let guest_dtb = setup_guest_fdt_from_vmm(&dtb, &mut vm_cfg, &crate_cfg)
            .unwrap()
            .bytes;
        let mut guest = Fdt::from_bytes(&guest_dtb).unwrap();

        assert!(guest.get_by_path_id("/soc/pci@30000000/nvme@0").is_some());
        let bridge = guest.get_by_path_id("/soc/pci@30000000").unwrap();
        guest.node_mut(bridge).unwrap().set_property(prop_u32_list(
            "ranges",
            &[0x0200_0000, 0, 0x4000_0000, 0, 0x4000_0000, 0, 0x1000],
        ));
        let valid = guest.encode();
        let error = parse_passthrough_devices_address(&mut vm_cfg, &crate_cfg, &valid, Some(&dtb))
            .unwrap_err();
        assert!(error.to_string().contains("differs from host firmware"));

        // A truncated PCI range must not compare equal to a missing window.
        guest.node_mut(bridge).unwrap().set_property(prop_u32_list(
            "ranges",
            &[0x0200_0000, 0, 0x4000_0000, 0, 0x4000_0000, 0],
        ));
        assert!(
            parse_passthrough_devices_address(&mut vm_cfg, &crate_cfg, &guest.encode(), Some(&dtb))
                .is_err(),
            "accepted a truncated PCI window"
        );

        // A 96-bit size must not alias the host window through its low 64 bits.
        let pci = guest.node_mut(bridge).unwrap();
        pci.set_property(prop_u32("#size-cells", 3));
        pci.set_property(prop_u32_list(
            "ranges",
            &[0x0200_0000, 0, 0x4000_0000, 0, 0x4000_0000, 1, 0, 0x1000],
        ));
        assert!(
            parse_passthrough_devices_address(
                &mut vm_cfg,
                &crate_cfg,
                &guest.encode(),
                Some(&valid)
            )
            .is_err(),
            "accepted an oversized PCI window as a matching 4 KiB window"
        );
        parse_passthrough_devices_address(&mut vm_cfg, &crate_cfg, &valid, Some(&valid)).unwrap();
        assert!(
            vm_cfg
                .pass_through_devices()
                .iter()
                .any(|device| device.base_hpa == 0x4000_0000 && device.length == 0x1000)
        );
    }

    #[test]
    fn explicitly_selected_non_console_uart_receives_mmio_and_interrupt() {
        let dtb = fdt_with_console_and_assignable_serial();
        assert_uart_assignment(&dtb, &dtb, "/serial@10001000", 0x1000_1000, 11);

        #[cfg(target_arch = "aarch64")]
        {
            // Zephyr uses UART6, which is disabled in the OrangePi host DTB.
            let host = include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../../platforms/axplat-dyn/boards/orangepi-5-plus/hardware/orangepi-5-plus.\
                 dtb"
            ));
            let mut guest = Fdt::from_bytes(&dtb).unwrap();
            let uart = guest.add_node(guest.root_id(), Node::new("serial@feb90000"));
            guest
                .view_typed_mut(uart)
                .unwrap()
                .set_regs(&[RegInfo::new(0xfeb9_0000, Some(0x100))]);
            assert_uart_assignment(&guest.encode(), host, "/serial@feb90000", 0xfeb9_0000, 337);

            // Zephyr's four-cell GIC binding includes a priority and uses
            // different trigger flags from the physical GIC binding.
            let gic = guest.get_by_path_id("/interrupt-controller@0").unwrap();
            guest
                .node_mut(gic)
                .unwrap()
                .set_property(prop_u32("#interrupt-cells", 4));
            for (path, spi) in [
                ("/serial@10000000", 10),
                ("/serial@10001000", 11),
                ("/serial@feb90000", 337),
            ] {
                let id = guest.get_by_path_id(path).unwrap();
                let node = guest.node_mut(id).unwrap();
                node.set_property(prop_u32("interrupt-parent", 1));
                node.set_property(prop_u32_list("interrupts", &[0, spi, 2, 160]));
            }
            assert_uart_assignment(&guest.encode(), host, "/serial@feb90000", 0xfeb9_0000, 337);
        }
    }

    fn assert_uart_assignment(dtb: &[u8], host: &[u8], path: &str, base: usize, irq: u32) {
        let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
            id: 0,
            name: "test".to_string(),
            phys_cpu_ls: PhysCpuList::new(1, None, None),
            pass_through_devices: vec![HostDeviceAssignment {
                name: path.to_string(),
                ..Default::default()
            }],
            ..Default::default()
        });
        let crate_cfg = GuestConfig {
            devices: GuestDevices {
                passthrough: vec![PhysicalDeviceRef {
                    path: path.to_string(),
                }],
                ..Default::default()
            },
            ..Default::default()
        };

        reserve_excluded_device_ranges(&mut vm_cfg, &crate_cfg, dtb).unwrap();
        let mut redirected = Fdt::from_bytes(dtb).unwrap();
        let uart = redirected.get_by_path_id(path).unwrap();
        #[cfg(target_arch = "aarch64")]
        {
            let mut guest = Fdt::from_bytes(dtb).unwrap();
            let guest_uart = guest.get_by_path_id(path).unwrap();
            let node = guest.node_mut(guest_uart).unwrap();
            node.set_property(prop_u32("interrupt-parent", 1));
            let mut specifier = node
                .get_property("interrupts")
                .map(|property| property.get_u32_iter().collect::<Vec<_>>())
                .unwrap_or_else(|| test_external_interrupt(irq));
            specifier[1] = irq + 1;
            node.set_property(prop_u32_list("interrupts", &specifier));
            super::resolve_passthrough(&mut vm_cfg, &crate_cfg, &guest.encode(), Some(host))
                .expect_err("guest UART SPI has no matching host route");
            assert!(vm_cfg.pass_through_irqs().is_empty());
            assert_eq!(vm_cfg.pass_through_devices()[0].length, 0);
        }
        redirected
            .view_typed_mut(uart)
            .unwrap()
            .set_regs(&[RegInfo::new(base as u64 + 0x1000, Some(0x100))]);
        let error =
            super::resolve_passthrough(&mut vm_cfg, &crate_cfg, &redirected.encode(), Some(host))
                .expect_err("host UART IRQ accepted with redirected guest registers");
        assert!(error.to_string().contains("differs from host firmware"));
        assert!(vm_cfg.pass_through_irqs().is_empty());
        assert_eq!(vm_cfg.pass_through_devices()[0].length, 0);
        super::resolve_passthrough(&mut vm_cfg, &crate_cfg, dtb, Some(host)).unwrap();

        assert_eq!(vm_cfg.pass_through_devices().len(), 1);
        let uart = &vm_cfg.pass_through_devices()[0];
        assert_eq!(uart.name, path);
        assert_eq!(uart.base_gpa, base);
        assert_eq!(uart.base_hpa, base);
        assert_eq!(uart.length, 0x100);
        let routes = vm_cfg.pass_through_irqs();
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].source, irq);
        #[cfg(target_arch = "aarch64")]
        assert_eq!(
            routes[0].trigger,
            axdevice_base::InterruptTriggerMode::LevelTriggered
        );
        assert!(
            vm_cfg
                .excluded_devices()
                .iter()
                .flatten()
                .all(|excluded| excluded != path)
        );
    }

    #[cfg(target_arch = "riscv64")]
    #[test]
    fn passthrough_mmio_resolves_the_full_parent_bus_chain() {
        let fixture = |outer_base: u32, length: u64| {
            let mut fdt = Fdt::new();
            let root = fdt.root_id();
            let outer = fdt.add_node(root, Node::new("bus@0"));
            let inner = fdt.add_node(outer, Node::new("bus@1000"));
            let device = fdt.add_node(inner, Node::new("device@0"));
            for node in [root, outer, inner] {
                let node = fdt.node_mut(node).unwrap();
                node.set_property(prop_u32("#address-cells", 1));
                node.set_property(prop_u32("#size-cells", 1));
            }
            fdt.node_mut(outer)
                .unwrap()
                .set_property(prop_u32_list("ranges", &[0, outer_base, 0x2000]));
            fdt.node_mut(inner)
                .unwrap()
                .set_property(prop_u32_list("ranges", &[0, 0x1000, 0x1000]));
            fdt.view_typed_mut(device)
                .unwrap()
                .set_regs(&[RegInfo::new(0, Some(length))]);
            fdt.encode()
        };

        let parse = |host: &[u8], guest: &[u8]| {
            let mut config = AxVMConfig::new(AxVMConfigParams {
                pass_through_devices: vec![HostDeviceAssignment {
                    name: "/bus@0/bus@1000/device@0".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            });
            super::resolve_passthrough(&mut config, &GuestConfig::default(), guest, Some(host))?;
            Ok::<_, crate::AxVmError>(config.pass_through_devices().to_vec())
        };
        let host = fixture(0x2000_0000, 0x100);
        let devices = parse(&host, &host).unwrap();
        assert_eq!(devices[0].base_gpa, 0x2000_1000);
        assert_eq!(devices[0].base_hpa, 0x2000_1000);

        let relocated = fixture(0x3000_0000, 0x100);
        assert!(parse(&host, &relocated).is_err());

        let crosses_window = fixture(0x2000_0000, 0x1001);
        assert!(parse(&crosses_window, &crosses_window).is_err());

        let mut ambiguous = Fdt::from_bytes(&host).unwrap();
        let bus = ambiguous.get_by_path_id("/bus@0").unwrap();
        // The guest may translate the first byte through a shorter window
        // even though the following window covers the entire register span.
        ambiguous.node_mut(bus).unwrap().set_property(prop_u32_list(
            "ranges",
            &[0x1000, 0x3000_0000, 0x80, 0, 0x2000_0000, 0x2000],
        ));
        assert!(parse(&host, &ambiguous.encode()).is_err());

        ambiguous.node_mut(bus).unwrap().set_property(prop_u32_list(
            "ranges",
            &[0, 0x2000_0000, 0x2000, 0, 0x3000_0000, 0x2000],
        ));
        let ambiguous = ambiguous.encode();
        assert!(
            parse(&ambiguous, &ambiguous)
                .unwrap_err()
                .to_string()
                .contains("ambiguous FDT ranges mapping")
        );
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    #[test]
    fn supplied_guest_console_cannot_displace_the_physical_host_console() {
        let host = fdt_with_console_and_assignable_serial();
        let mut guest = Fdt::from_bytes(&host).unwrap();
        let chosen = guest.get_by_path_id("/chosen").unwrap();
        guest
            .node_mut(chosen)
            .unwrap()
            .set_property(super::super::tree::prop_string(
                "stdout-path",
                "/serial@10001000",
            ));
        let path = "/serial@10000000";
        let uart = guest.get_by_path_id(path).unwrap();
        guest.node_mut(uart).unwrap().remove_property("interrupts");
        let guest = guest.encode();
        let mut vm = AxVMConfig::new(AxVMConfigParams {
            pass_through_devices: vec![HostDeviceAssignment {
                name: path.into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        let mut cfg = GuestConfig::default();
        cfg.devices
            .passthrough
            .push(PhysicalDeviceRef { path: path.into() });
        reserve_excluded_device_ranges(&mut vm, &cfg, &guest).unwrap();
        let error = super::resolve_passthrough(&mut vm, &cfg, &guest, Some(&host))
            .expect_err("guest imported the physical console IRQ");
        assert!(vm.pass_through_irqs().is_empty());
        assert_eq!(vm.pass_through_devices()[0].length, 0);
        assert_eq!(
            error,
            crate::AxVmError::HostOwnedDevice { path: path.into() }
        );
    }

    #[test]
    fn selected_uart_sharing_host_owned_irq_is_rejected() {
        let dtb = fdt_with_console_and_assignable_serial_irq(10);
        let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
            id: 0,
            name: "test".to_string(),
            phys_cpu_ls: PhysCpuList::new(1, None, None),
            pass_through_devices: vec![HostDeviceAssignment {
                name: "/serial@10001000".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        });
        let crate_cfg = GuestConfig {
            devices: GuestDevices {
                passthrough: vec![PhysicalDeviceRef {
                    path: "/serial@10001000".to_string(),
                }],
                ..Default::default()
            },
            ..Default::default()
        };

        reserve_excluded_device_ranges(&mut vm_cfg, &crate_cfg, &dtb).unwrap();
        let error = parse_vm_interrupt(&mut vm_cfg, &crate_cfg, &dtb, None).unwrap_err();
        let expected_detail =
            "passthrough device /serial@10001000 shares host-owned interrupt source 0xa";

        assert_eq!(
            error,
            crate::AxVmError::InvalidConfig {
                detail: expected_detail.to_string(),
            }
        );
        assert!(vm_cfg.pass_through_irqs().is_empty());
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn guest_omitting_console_irq_cannot_import_shared_host_spi() {
        let host = fdt_with_console_and_assignable_serial_irq(10);
        let path = "/serial@10001000";
        let mut guest = Fdt::from_bytes(&host).unwrap();
        for uart in ["/serial@10000000", path] {
            let id = guest.get_by_path_id(uart).unwrap();
            guest.node_mut(id).unwrap().remove_property("interrupts");
        }
        let guest = guest.encode();
        let mut vm = AxVMConfig::new(AxVMConfigParams {
            pass_through_devices: vec![HostDeviceAssignment {
                name: path.into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        let mut cfg = GuestConfig::default();
        cfg.devices
            .passthrough
            .push(PhysicalDeviceRef { path: path.into() });
        reserve_excluded_device_ranges(&mut vm, &cfg, &guest).unwrap();
        let error = super::resolve_passthrough(&mut vm, &cfg, &guest, Some(&host))
            .expect_err("guest imported the host console SPI");
        assert!(
            error
                .to_string()
                .contains("shares host-owned interrupt source 0xa")
        );
        assert!(vm.pass_through_irqs().is_empty());
        assert_eq!(vm.pass_through_devices()[0].length, 0);
        assert_eq!(vm.pass_through_devices()[0].name, path);
    }

    #[test]
    fn explicitly_selected_console_uart_remains_host_owned() {
        let dtb = fdt_with_console_and_assignable_serial();
        let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
            id: 0,
            name: "test".to_string(),
            phys_cpu_ls: PhysCpuList::new(1, None, None),
            ..Default::default()
        });
        let crate_cfg = GuestConfig {
            devices: GuestDevices {
                passthrough: vec![PhysicalDeviceRef {
                    path: "/serial@10000000".to_string(),
                }],
                ..Default::default()
            },
            ..Default::default()
        };

        let error = reserve_excluded_device_ranges(&mut vm_cfg, &crate_cfg, &dtb).unwrap_err();

        assert_eq!(
            error,
            crate::AxVmError::HostOwnedDevice {
                path: "/serial@10000000".to_string(),
            }
        );
    }

    #[test]
    fn parent_selector_assigns_non_console_uart_descendant_only() {
        let dtb = fdt_with_nested_console_and_assignable_serial();
        let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
            id: 0,
            name: "test".to_string(),
            phys_cpu_ls: PhysCpuList::new(1, None, None),
            pass_through_devices: vec![HostDeviceAssignment {
                name: "/peripherals".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        });
        let crate_cfg = GuestConfig {
            devices: GuestDevices {
                passthrough: vec![PhysicalDeviceRef {
                    path: "/peripherals".to_string(),
                }],
                ..Default::default()
            },
            ..Default::default()
        };

        reserve_excluded_device_ranges(&mut vm_cfg, &crate_cfg, &dtb).unwrap();
        let mut host = Fdt::from_bytes(&dtb).unwrap();
        let uart = host.get_by_path_id("/peripherals/serial@10001000").unwrap();
        host.node_mut(uart)
            .unwrap()
            .set_property(super::super::tree::prop_string("status", "disabled"));
        let host = host.encode();
        assert!(parse_vm_interrupt(&mut vm_cfg, &crate_cfg, &dtb, Some(&host)).is_err());
        assert!(
            parse_passthrough_devices_address(&mut vm_cfg, &crate_cfg, &dtb, Some(&host)).is_err()
        );
        assert!(vm_cfg.pass_through_irqs().is_empty());
        assert_eq!(vm_cfg.pass_through_devices()[0].length, 0);

        parse_vm_interrupt(&mut vm_cfg, &crate_cfg, &dtb, None).unwrap();
        parse_passthrough_devices_address(&mut vm_cfg, &crate_cfg, &dtb, Some(&dtb)).unwrap();

        assert_eq!(vm_cfg.pass_through_devices().len(), 1);
        let uart = &vm_cfg.pass_through_devices()[0];
        assert_eq!(uart.name, "/peripherals/serial@10001000");
        assert_eq!(uart.base_gpa, 0x2000_1000);
        assert_eq!(uart.base_hpa, 0x2000_1000);
        assert_eq!(uart.length, 0x100);
        assert_eq!(
            vm_cfg
                .pass_through_irqs()
                .iter()
                .map(|interrupt| interrupt.source)
                .collect::<Vec<_>>(),
            [11]
        );

        let mut generated_vm_cfg = AxVMConfig::new(AxVMConfigParams {
            id: 0,
            name: "test".to_string(),
            phys_cpu_ls: PhysCpuList::new(1, None, None),
            pass_through_devices: vec![HostDeviceAssignment {
                name: "/peripherals".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        });
        let mut generated_crate_cfg = crate_cfg.clone();
        generated_crate_cfg.base.phys_cpu_ids = Some(vec![]);
        let guest_dtb = setup_guest_fdt_from_vmm(&dtb, &mut generated_vm_cfg, &generated_crate_cfg)
            .unwrap()
            .bytes;
        let guest_fdt = Fdt::from_bytes(&guest_dtb).unwrap();
        assert!(
            guest_fdt
                .get_by_path("/peripherals/serial@10001000")
                .is_some()
        );
        assert!(
            guest_fdt
                .get_by_path("/console-bus/serial@10000000")
                .is_none()
        );
        assert!(
            guest_fdt
                .get_by_path("/peripherals-extra/serial@10002000")
                .is_none()
        );
    }

    #[test]
    fn parent_selector_covering_console_uart_is_rejected() {
        let dtb = fdt_with_nested_console_and_assignable_serial();
        let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
            id: 0,
            name: "test".to_string(),
            phys_cpu_ls: PhysCpuList::new(1, None, None),
            pass_through_devices: vec![HostDeviceAssignment {
                name: "/console-bus".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        });
        let crate_cfg = GuestConfig {
            devices: GuestDevices {
                passthrough: vec![PhysicalDeviceRef {
                    path: "/console-bus".to_string(),
                }],
                ..Default::default()
            },
            ..Default::default()
        };

        let error = reserve_excluded_device_ranges(&mut vm_cfg, &crate_cfg, &dtb).unwrap_err();

        assert_eq!(
            error,
            crate::AxVmError::HostOwnedDevice {
                path: "/console-bus".to_string(),
            }
        );
    }

    #[test]
    fn virtualized_guest_maps_only_the_explicit_physical_device() {
        let dtb = fdt_with_selectable_and_machine_owned_devices();
        let mut host_fdt = Fdt::from_bytes(&dtb).unwrap();
        let ethernet = host_fdt.get_by_path_id("/ethernet@10001000").unwrap();
        let node = host_fdt.node_mut(ethernet).unwrap();
        node.set_property(prop_u32("interrupt-parent", 2));
        node.set_property(prop_u32_list("interrupts", &[9, 4]));
        let host_dtb = host_fdt.encode();
        let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
            id: 2,
            name: "virtualized".to_string(),
            phys_cpu_ls: PhysCpuList::new(1, None, None),
            pass_through_devices: vec![HostDeviceAssignment {
                name: "/ethernet@10001000".to_string(),
                ..Default::default()
            }],
            guest_profile: GuestProfile::Virtualized,
            ..Default::default()
        });
        let crate_cfg = GuestConfig {
            devices: GuestDevices {
                passthrough: vec![PhysicalDeviceRef {
                    path: "/ethernet@10001000".to_string(),
                }],
                ..Default::default()
            },
            ..Default::default()
        };

        reserve_excluded_device_ranges(&mut vm_cfg, &crate_cfg, &dtb).unwrap();
        let mut reserved = Fdt::from_bytes(&dtb).unwrap();
        let device = reserved.get_by_path_id("/ethernet@10001000").unwrap();
        reserved
            .node_mut(device)
            .unwrap()
            .set_property(super::super::tree::prop_string("status", "reserved"));
        let reserved = reserved.encode();
        #[cfg(target_arch = "riscv64")]
        super::resolve_passthrough(&mut vm_cfg, &crate_cfg, &dtb, None)
            .expect_err("guest firmware alone authorized physical resources");
        super::resolve_passthrough(&mut vm_cfg, &crate_cfg, &dtb, Some(&reserved))
            .expect_err("reserved host device accepted");
        assert!(vm_cfg.pass_through_irqs().is_empty());
        assert_eq!(vm_cfg.pass_through_devices()[0].length, 0);

        #[cfg(target_arch = "riscv64")]
        for (controller, physical_dtb) in [("PLIC", dtb.as_slice()), ("APLIC", host_dtb.as_ref())] {
            for property in [
                prop_u32("riscv,ndev", 8),
                super::super::tree::prop_string("status", "disabled"),
            ] {
                let mut guest = Fdt::from_bytes(&dtb).unwrap();
                let plic = guest
                    .get_by_path_id("/interrupt-controller@c000000")
                    .unwrap();
                guest.node_mut(plic).unwrap().set_property(property);
                assert!(
                    super::resolve_passthrough(
                        &mut vm_cfg,
                        &crate_cfg,
                        guest.encode().as_ref(),
                        Some(physical_dtb),
                    )
                    .is_err(),
                    "{controller} accepted an unavailable guest PLIC source"
                );
                assert!(vm_cfg.pass_through_irqs().is_empty());
            }
            for (property, sources) in [
                ("interrupts", &[8][..]),
                ("interrupts", &[9, 8][..]),
                ("interrupts", &[][..]),
                ("interrupts-extended", &[1, 8][..]),
            ] {
                let mut guest = Fdt::from_bytes(&dtb).unwrap();
                let ethernet = guest.get_by_path_id("/ethernet@10001000").unwrap();
                guest
                    .node_mut(ethernet)
                    .unwrap()
                    .set_property(prop_u32_list(property, sources));
                let result = super::resolve_passthrough(
                    &mut vm_cfg,
                    &crate_cfg,
                    guest.encode().as_ref(),
                    Some(physical_dtb),
                );
                assert!(
                    result.is_err(),
                    "{controller} accepted guest PLIC sources {sources:?}"
                );
                assert!(vm_cfg.pass_through_irqs().is_empty());
            }
        }
        #[cfg(target_arch = "riscv64")]
        {
            for (parent, cells) in [(1u32, &[9, 1][..]), (2, &[9][..]), (2, &[9, 3][..])] {
                let mut invalid = Fdt::from_bytes(&dtb).unwrap();
                let provider = invalid.get_by_phandle_id(parent.into()).unwrap();
                invalid
                    .node_mut(provider)
                    .unwrap()
                    .set_property(prop_u32("#interrupt-cells", cells.len() as u32));
                let device = invalid.get_by_path_id("/ethernet@10001000").unwrap();
                let node = invalid.node_mut(device).unwrap();
                node.set_property(prop_u32("interrupt-parent", parent));
                node.set_property(prop_u32_list("interrupts", cells));
                super::resolve_passthrough(&mut vm_cfg, &crate_cfg, &dtb, Some(&invalid.encode()))
                    .expect_err("invalid host interrupt binding was accepted");
                assert!(vm_cfg.pass_through_irqs().is_empty());
                assert_eq!(vm_cfg.pass_through_devices()[0].length, 0);
            }
            // A valid first APLIC route cannot hide a truncated second one.
            host_fdt
                .node_mut(ethernet)
                .unwrap()
                .set_property(prop_u32_list("interrupts", &[9, 4, 10]));
            assert!(
                super::resolve_passthrough(&mut vm_cfg, &crate_cfg, &dtb, Some(&host_fdt.encode()))
                    .is_err(),
                "accepted a truncated APLIC interrupt"
            );
            assert!(vm_cfg.pass_through_irqs().is_empty());
            host_fdt
                .node_mut(ethernet)
                .unwrap()
                .set_property(prop_u32_list("interrupts", &[]));
            assert!(
                super::resolve_passthrough(&mut vm_cfg, &crate_cfg, &dtb, Some(&host_fdt.encode()))
                    .is_err(),
                "accepted a guest PLIC source without a physical route"
            );
            assert!(vm_cfg.pass_through_irqs().is_empty());
            let mut plic_vm = AxVMConfig::new(AxVMConfigParams {
                pass_through_devices: vm_cfg.pass_through_devices().to_vec(),
                ..Default::default()
            });
            super::resolve_passthrough(&mut plic_vm, &crate_cfg, &dtb, Some(&dtb)).unwrap();
            let [plic_irq] = plic_vm.pass_through_irqs() else {
                panic!("matching host PLIC source must create exactly one route");
            };
            assert_eq!(plic_irq.source, 9);
            assert!(plic_irq.controller_trigger.is_none());
        }
        let mut mismatched = Fdt::from_bytes(&dtb).unwrap();
        let ethernet = mismatched.get_by_path_id("/ethernet@10001000").unwrap();
        for (address, size) in [(0x1000_2000, 0x1000), (0x1000_1000, 0x2000)] {
            mismatched
                .view_typed_mut(ethernet)
                .unwrap()
                .set_regs(&[RegInfo::new(address, Some(size))]);
            let provided = mismatched.encode();
            #[cfg(target_arch = "riscv64")]
            let result =
                super::resolve_passthrough(&mut vm_cfg, &crate_cfg, &provided, Some(&host_dtb));
            #[cfg(not(target_arch = "riscv64"))]
            let result = parse_passthrough_devices_address(
                &mut vm_cfg,
                &crate_cfg,
                &provided,
                Some(host_dtb.as_ref()),
            );
            let Err(error) = result else {
                panic!("accepted conflicting guest register address or length");
            };
            assert!(error.to_string().contains("differs from host firmware"));
            // A valid route must not survive a rejected register mapping.
            assert!(vm_cfg.pass_through_irqs().is_empty());
            assert_eq!(vm_cfg.pass_through_devices()[0].length, 0);
        }

        super::resolve_passthrough(&mut vm_cfg, &crate_cfg, &dtb, Some(&host_dtb)).unwrap();

        assert_eq!(vm_cfg.pass_through_devices().len(), 1);
        assert_eq!(vm_cfg.pass_through_devices()[0].base_gpa, 0x1000_1000);
        #[cfg(target_arch = "riscv64")]
        assert!(vm_cfg.pass_through_irqs().iter().any(|irq| {
            irq.source == 9
                && irq.host_controller == 2
                && irq.controller_trigger == Some(crate::config::ControllerIrqTrigger::LevelHigh)
        }));
    }

    #[cfg(target_arch = "riscv64")]
    #[test]
    fn host_irq_exclusions_use_physical_controller_identity() {
        let fixture = fdt_with_selectable_and_machine_owned_devices();
        let mut guest = Fdt::from_bytes(&fixture).unwrap();
        let ethernet = guest.get_by_path_id("/ethernet@10001000").unwrap();
        let gpio = guest.get_by_path_id("/gpio@10002000").unwrap();
        let disabled = "/gpio@10002000";
        let node = guest.node_mut(gpio).unwrap();
        node.set_property(prop_u32("interrupt-parent", 1));
        node.set_property(prop_u32_list("interrupts", &[9]));
        let provided = guest.encode();
        guest.remove_by_path(disabled);
        let guest = guest.encode();

        for parent in [1, 2] {
            let mut host = Fdt::from_bytes(&fixture).unwrap();
            let node = host.node_mut(ethernet).unwrap();
            node.set_property(prop_u32("interrupt-parent", 2));
            node.set_property(prop_u32_list("interrupts", &[9, 4]));
            let node = host.node_mut(gpio).unwrap();
            node.set_property(prop_u32("interrupt-parent", parent));
            let cells: &[u32] = if parent == 1 { &[9] } else { &[9, 4] };
            node.set_property(prop_u32_list("interrupts", cells));
            let mut vm = AxVMConfig::new(AxVMConfigParams {
                pass_through_devices: vec![HostDeviceAssignment {
                    name: "/ethernet@10001000".into(),
                    ..Default::default()
                }],
                guest_profile: GuestProfile::Virtualized,
                ..Default::default()
            });
            let cfg = GuestConfig {
                devices: GuestDevices {
                    disabled: vec![PhysicalDeviceRef {
                        path: disabled.into(),
                    }],
                    ..Default::default()
                },
                ..Default::default()
            };
            reserve_excluded_device_ranges(&mut vm, &cfg, &provided).unwrap();
            let result = super::resolve_passthrough(&mut vm, &cfg, &guest, Some(&host.encode()));
            if parent == 1 {
                result.expect("same source number in another controller must be assignable");
                assert_eq!(vm.pass_through_irqs()[0].host_controller, 2);
            } else {
                let error = result.unwrap_err();
                assert!(error.to_string().contains("shares host-owned interrupt"));
                assert!(vm.pass_through_irqs().is_empty());
            }
        }
    }

    #[cfg(target_arch = "riscv64")]
    #[test]
    fn passthrough_interrupts_deduplicate_only_identical_routes() {
        let mut host = Fdt::from_bytes(&fdt_with_selectable_and_machine_owned_devices()).unwrap();
        let ethernet = host.get_by_path_id("/ethernet@10001000").unwrap();
        let config = || {
            AxVMConfig::new(AxVMConfigParams {
                pass_through_devices: vec![HostDeviceAssignment {
                    name: "/ethernet@10001000".into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
        };
        for (flags, conflicting) in [(4, false), (8, true)] {
            let node = host.node_mut(ethernet).unwrap();
            node.set_property(prop_u32("interrupt-parent", 2));
            node.set_property(prop_u32_list("interrupts", &[9, 4, 9, flags]));
            let mut vm = config();
            let result = parse_vm_interrupt(&mut vm, &GuestConfig::default(), &host.encode(), None);
            if conflicting {
                assert!(
                    result.is_err(),
                    "accepted two trigger settings for source 9"
                );
                assert!(vm.pass_through_irqs().is_empty());
            } else {
                result.unwrap();
                assert_eq!(vm.pass_through_irqs().len(), 1);
            }
        }
    }

    #[test]
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    fn passthrough_interrupts_preserve_nested_controller_domains() {
        // Child pins may be zero or collide with an unrelated external source.
        // Only the GPIO controller's upstream line belongs in the host routes.
        #[cfg(target_arch = "riscv64")]
        let controllers = [
            ("riscv,plic0", vec![9], vec![35]),
            ("starfive,jh7110-plic", vec![9], vec![35]),
            ("riscv,aplic", vec![9, 4], vec![35, 4]),
        ];
        #[cfg(target_arch = "aarch64")]
        let controllers = [("arm,gic-v3", vec![0, 9, 4], vec![0, 35, 4])];

        for (compatible, device_irq, gpio_irq) in controllers {
            let mut fdt =
                Fdt::from_bytes(&fdt_with_selectable_and_machine_owned_devices()).unwrap();
            let external = fdt.get_by_path_id("/interrupt-controller@c000000").unwrap();
            let node = fdt.node_mut(external).unwrap();
            // Both interrupt encodings must resolve a legacy provider identically.
            node.remove_property("phandle");
            node.set_property(prop_u32("linux,phandle", 1));
            node.set_property(super::super::tree::prop_string("compatible", compatible));
            node.set_property(prop_u32("#interrupt-cells", device_irq.len() as u32));
            let ethernet = fdt.get_by_path_id("/ethernet@10001000").unwrap();
            let node = fdt.node_mut(ethernet).unwrap();
            node.remove_property("interrupts");
            let mut extended = vec![1];
            extended.extend_from_slice(&device_irq);
            node.set_property(prop_u32_list("interrupts-extended", &extended));

            let gpio = fdt.get_by_path_id("/gpio@10002000").unwrap();
            let node = fdt.node_mut(gpio).unwrap();
            node.set_property(fdt_edit::Property::new("interrupt-controller", vec![]));
            node.set_property(prop_u32("#interrupt-cells", 2));
            node.set_property(prop_u32("phandle", 20));
            node.set_property(prop_u32("interrupt-parent", 1));
            node.set_property(prop_u32_list("interrupts", &gpio_irq));

            // A direct child implicitly uses the GPIO domain, even when the
            // GPIO controller has its own upstream interrupt-parent.
            let pin = fdt.add_node(gpio, Node::new("input"));
            fdt.node_mut(pin)
                .unwrap()
                .set_property(prop_u32_list("interrupts", &[7, 4]));

            for (name, extended) in [
                ("gpio-input", false),
                ("gpio-input-extended", true),
                ("excluded-gpio-input", false),
                ("excluded-gpio-input-extended", true),
            ] {
                let id = fdt.add_node(fdt.root_id(), Node::new(name));
                let node = fdt.node_mut(id).unwrap();
                if extended {
                    node.set_property(prop_u32_list("interrupts-extended", &[20, 0, 8, 20, 9, 8]));
                } else {
                    node.set_property(prop_u32("interrupt-parent", 20));
                    node.set_property(prop_u32_list("interrupts", &[0, 8, 9, 8]));
                }
            }
            let dtb = fdt.encode();
            let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
                id: 1,
                name: "passthrough".to_string(),
                phys_cpu_ls: PhysCpuList::new(1, None, None),
                pass_through_devices: vec![HostDeviceAssignment {
                    name: "/".to_string(),
                    ..Default::default()
                }],
                excluded_devices: vec![vec![
                    "/excluded-gpio-input".to_string(),
                    "/excluded-gpio-input-extended".to_string(),
                ]],
                guest_profile: GuestProfile::Passthrough,
                ..Default::default()
            });
            let mut crate_cfg = GuestConfig::default();
            crate_cfg.base.guest_type = GuestProfile::Passthrough;

            reserve_excluded_device_ranges(&mut vm_cfg, &crate_cfg, &dtb).unwrap();
            parse_vm_interrupt(&mut vm_cfg, &crate_cfg, &dtb, None).unwrap();
            let mut sources = vm_cfg
                .pass_through_irqs()
                .iter()
                .map(|irq| irq.source)
                .collect::<Vec<_>>();
            sources.sort_unstable();
            assert_eq!(sources, [9, 35], "{compatible}");
            assert!(vm_cfg.excluded_passthrough_irq_sources().is_empty());
        }
    }

    #[test]
    fn passthrough_guest_reserves_host_interrupt_controllers() {
        let dtb = fdt_with_selectable_and_machine_owned_devices();
        let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
            id: 3,
            name: "passthrough".to_string(),
            phys_cpu_ls: PhysCpuList::new(1, None, None),
            pass_through_devices: vec![HostDeviceAssignment {
                name: "/".to_string(),
                ..Default::default()
            }],
            guest_profile: GuestProfile::Passthrough,
            ..Default::default()
        });
        let mut crate_cfg = GuestConfig::default();
        crate_cfg.base.guest_type = GuestProfile::Passthrough;
        crate_cfg.base.phys_cpu_ids = Some(vec![0]);

        let guest_dtb = setup_guest_fdt_from_vmm(&dtb, &mut vm_cfg, &crate_cfg)
            .unwrap()
            .bytes;
        #[cfg(target_arch = "riscv64")]
        {
            let mut guest = Fdt::from_bytes(&guest_dtb).unwrap();
            let reserved = guest.add_node(guest.root_id(), Node::new("reserved-memory"));
            let node = guest.node_mut(reserved).unwrap();
            node.set_property(prop_u32("#address-cells", 2));
            node.set_property(prop_u32("#size-cells", 2));
            node.set_property(fdt_edit::Property::new("ranges", vec![]));
            let buffer = guest.add_node(reserved, Node::new("guest-buffer@90000000"));
            guest
                .view_typed_mut(buffer)
                .unwrap()
                .set_regs(&[RegInfo::new(0x9000_0000, Some(0x1000))]);
            parse_vm_interrupt(&mut vm_cfg, &crate_cfg, guest.encode().as_ref(), Some(&dtb))
                .unwrap();
        }
        parse_passthrough_devices_address(&mut vm_cfg, &crate_cfg, &guest_dtb, Some(&guest_dtb))
            .unwrap();

        for (base, length) in [
            (0x0c00_0000, 0x40_0000),
            (0x0d00_0000, 0x4000),
            (0x2800_0000, 0x1000),
        ] {
            assert!(
                vm_cfg
                    .pass_through_devices()
                    .iter()
                    .all(|device| device.base_gpa != base)
            );
            assert!(
                vm_cfg
                    .reserved_address_ranges()
                    .iter()
                    .any(|range| range.base_gpa == base && range.length == length)
            );
        }
        let guest = Fdt::from_bytes(&guest_dtb).unwrap();
        assert!(
            guest
                .get_by_path_id("/interrupt-controller@c000000")
                .is_some()
        );
        assert!(
            guest
                .get_by_path_id("/interrupt-controller@d000000")
                .is_none()
        );
        assert!(
            guest
                .get_by_path_id("/interrupt-controller@28000000")
                .is_none()
        );
        assert!(
            vm_cfg
                .pass_through_devices()
                .iter()
                .any(|device| device.base_gpa == 0x1000_1000)
        );
        // IMSIC's CPU-local external interrupt is not physical device source 9.
        assert!(!vm_cfg.excluded_passthrough_irq_sources().contains(&9));
    }

    #[test]
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    fn provided_guest_dtb_cannot_hide_host_interrupt_controller_ranges() {
        use crate::layout::{GuestOwnedRegion, VmRegionKind, build_address_layout};

        #[cfg(feature = "host-test")]
        initialize_single_cpu_host();
        let host_dtb = fdt_with_selectable_and_machine_owned_devices();
        let mut guest_fdt = Fdt::from_bytes(&host_dtb).unwrap();
        guest_fdt.remove_by_path("/interrupt-controller@d000000");
        guest_fdt.remove_by_path("/interrupt-controller@28000000");
        // The virtual PLIC window need not have the host controller's size.
        let plic = guest_fdt
            .get_by_path_id("/interrupt-controller@c000000")
            .unwrap();
        guest_fdt
            .view_typed_mut(plic)
            .unwrap()
            .set_regs(&[RegInfo::new(0x0c00_0000, Some(0x80_0000))]);
        let host_dtb = Box::leak(host_dtb.into_boxed_slice());
        for guest_type in [GuestProfile::Passthrough, GuestProfile::Virtualized] {
            let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
                phys_cpu_ls: PhysCpuList::new(1, None, None),
                guest_profile: guest_type,
                ..Default::default()
            });
            let mut crate_cfg = GuestConfig::default();
            crate_cfg.base.guest_type = guest_type;
            crate_cfg.base.phys_cpu_ids = Some(vec![0]);
            crate_cfg.base.phys_cpu_sets = Some(vec![1]);
            let guest = super::super::build_guest_dtb(
                &mut vm_cfg,
                &crate_cfg,
                Some(guest_fdt.encode().as_ref().to_vec()),
                Some(host_dtb),
            )
            .unwrap()
            .unwrap();
            let guest = Fdt::from_bytes(&guest.bytes).unwrap();
            assert!(
                guest
                    .get_by_path_id("/interrupt-controller@c000000")
                    .is_some()
            );
            for base in [0x0d00_0000, 0x2800_0000] {
                assert_eq!(
                    vm_cfg
                        .reserved_address_ranges()
                        .iter()
                        .any(|range| range.base_gpa == base),
                    guest_type == GuestProfile::Passthrough,
                );
            }
            let owned = vm_cfg
                .reserved_address_ranges()
                .iter()
                .map(|range| {
                    GuestOwnedRegion::new(range.base_gpa, range.length, VmRegionKind::Reserved)
                })
                .collect::<Vec<_>>();
            if guest_type == GuestProfile::Passthrough {
                for address in [0x0c00_0000, 0x0d00_0000, 0x2800_0000] {
                    let mapping =
                        axdevice::HostPassthroughMapping::new(address, address, 0x1000).unwrap();
                    assert!(
                        build_address_layout(0, 0x1_0000_0000, [mapping], &owned, &[])
                            .unwrap()
                            .mappings()
                            .is_empty()
                    );
                }
            }
        }
    }

    #[test]
    fn explicit_host_interrupt_controller_passthrough_is_rejected() {
        let dtb = fdt_with_selectable_and_machine_owned_devices();
        for path in [
            "/interrupt-controller@c000000",
            "/interrupt-controller@d000000",
            "/interrupt-controller@28000000",
        ] {
            let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
                pass_through_devices: vec![HostDeviceAssignment {
                    name: path.into(),
                    ..Default::default()
                }],
                ..Default::default()
            });
            let crate_cfg = GuestConfig {
                devices: GuestDevices {
                    passthrough: vec![PhysicalDeviceRef { path: path.into() }],
                    ..Default::default()
                },
                ..Default::default()
            };
            assert_eq!(
                reserve_excluded_device_ranges(&mut vm_cfg, &crate_cfg, &dtb),
                Err(crate::AxVmError::HostOwnedDevice { path: path.into() })
            );
            // A supplied tree can describe the same register window without
            // identifying it as an interrupt controller.
            let mut guest = Fdt::from_bytes(&dtb).unwrap();
            let id = guest.get_by_path_id(path).unwrap();
            guest
                .node_mut(id)
                .unwrap()
                .remove_property("interrupt-controller");
            let guest = guest.encode();
            reserve_excluded_device_ranges(&mut vm_cfg, &crate_cfg, &guest).unwrap();
            assert_eq!(
                parse_passthrough_devices_address(&mut vm_cfg, &crate_cfg, &guest, Some(&dtb)),
                Err(crate::AxVmError::HostOwnedDevice { path: path.into() })
            );
        }
    }

    #[test]
    fn passthrough_guest_reserves_platform_timers_owned_by_the_machine() {
        let dtb = fdt_with_platform_timer_and_device_interrupts();
        let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
            id: 4,
            name: "passthrough".to_string(),
            phys_cpu_ls: PhysCpuList::new(1, None, None),
            pass_through_devices: vec![HostDeviceAssignment {
                name: "/".to_string(),
                ..Default::default()
            }],
            guest_profile: GuestProfile::Passthrough,
            ..Default::default()
        });
        let mut crate_cfg = GuestConfig::default();
        crate_cfg.base.guest_type = GuestProfile::Passthrough;

        reserve_excluded_device_ranges(&mut vm_cfg, &crate_cfg, &dtb).unwrap();
        parse_vm_interrupt(&mut vm_cfg, &crate_cfg, &dtb, None).unwrap();
        parse_passthrough_devices_address(&mut vm_cfg, &crate_cfg, &dtb, Some(&dtb)).unwrap();

        assert!(
            vm_cfg
                .excluded_devices()
                .iter()
                .flatten()
                .any(|path| path == "/timer@10002000")
        );
        assert!(
            vm_cfg
                .reserved_address_ranges()
                .iter()
                .any(|range| range.base_gpa == 0x1000_2000 && range.length == 0x1000)
        );
        assert!(
            vm_cfg
                .pass_through_devices()
                .iter()
                .all(|device| device.base_gpa != 0x1000_2000)
        );
        assert!(
            vm_cfg
                .pass_through_irqs()
                .iter()
                .all(|interrupt| interrupt.source != 12)
        );
        assert!(
            vm_cfg
                .pass_through_irqs()
                .iter()
                .any(|interrupt| interrupt.source == 11)
        );
    }

    #[test]
    fn physical_uart_interrupt_is_not_added_to_passthrough_routes() {
        let dtb = fdt_with_serial_and_device_interrupts();
        let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
            id: 1,
            name: "test".to_string(),
            phys_cpu_ls: PhysCpuList::new(1, None, None),
            pass_through_devices: vec![HostDeviceAssignment {
                name: "/virtio_mmio@10001000".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        });
        let crate_cfg = GuestConfig {
            devices: GuestDevices {
                passthrough: vec![PhysicalDeviceRef {
                    path: "/virtio_mmio@10001000".to_string(),
                }],
                ..Default::default()
            },
            ..Default::default()
        };

        reserve_excluded_device_ranges(&mut vm_cfg, &crate_cfg, &dtb).unwrap();
        parse_vm_interrupt(&mut vm_cfg, &crate_cfg, &dtb, None).unwrap();

        assert_eq!(
            vm_cfg
                .pass_through_irqs()
                .iter()
                .map(|interrupt| interrupt.source)
                .collect::<Vec<_>>(),
            [11]
        );
    }

    #[cfg(target_arch = "riscv64")]
    #[test]
    fn passthrough_does_not_merge_equal_source_numbers_from_different_controllers() {
        let mut fdt = Fdt::from_bytes(&fdt_with_platform_timer_and_device_interrupts()).unwrap();
        let second = fdt.add_node(fdt.root_id(), Node::new("interrupt-controller@1"));
        let intc = fdt.node_mut(second).unwrap();
        set_test_interrupt_controller(intc);
        intc.set_property(fdt_edit::Property::new("interrupt-controller", vec![]));
        intc.set_property(prop_u32("phandle", 2));
        let gpio = fdt.get_by_path_id("/gpio@10003000").unwrap();
        let device = fdt.node_mut(gpio).unwrap();
        device.set_property(prop_u32("interrupt-parent", 2));
        device.set_property(prop_u32_list("interrupts", &[11]));
        let mut config = AxVMConfig::new(AxVMConfigParams {
            id: 1,
            name: "passthrough".to_string(),
            phys_cpu_ls: PhysCpuList::new(1, None, None),
            pass_through_devices: ["/virtio_mmio@10001000", "/gpio@10003000"]
                .into_iter()
                .map(|path| HostDeviceAssignment {
                    name: path.to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        });
        // Both host devices share the same physical line. A projected
        // second guest controller would silently merge distinct identities.
        let mut host = Fdt::from_bytes(&fdt_with_platform_timer_and_device_interrupts()).unwrap();
        let host_gpio = host.get_by_path_id("/gpio@10003000").unwrap();
        host.node_mut(host_gpio)
            .unwrap()
            .set_property(prop_u32_list("interrupts", &[11]));
        let result = super::resolve_passthrough(
            &mut config,
            &GuestConfig::default(),
            &fdt.encode(),
            Some(&host.encode()),
        );
        assert!(
            matches!(result, Err(crate::AxVmError::Unsupported { .. })),
            "{result:?}"
        );
        assert!(config.pass_through_irqs().is_empty());
        assert!(
            config
                .pass_through_devices()
                .iter()
                .all(|device| device.length == 0)
        );
        super::resolve_passthrough(
            &mut config,
            &GuestConfig::default(),
            &host.encode(),
            Some(&host.encode()),
        )
        .unwrap();
        assert_eq!(config.pass_through_irqs().len(), 1);
        assert_eq!(config.pass_through_devices().len(), 2);
    }

    #[test]
    fn excluded_passthrough_device_interrupt_is_not_added_to_routes() {
        let dtb = fdt_with_platform_timer_and_device_interrupts();
        let mut vm_cfg = AxVMConfig::new(AxVMConfigParams {
            id: 1,
            name: "passthrough".to_string(),
            phys_cpu_ls: PhysCpuList::new(1, None, None),
            pass_through_devices: vec![HostDeviceAssignment {
                name: "/".to_string(),
                ..Default::default()
            }],
            excluded_devices: vec![vec!["/virtio_mmio@10001000".to_string()]],
            guest_profile: GuestProfile::Passthrough,
            ..Default::default()
        });
        let crate_cfg = GuestConfig::default();

        reserve_excluded_device_ranges(&mut vm_cfg, &crate_cfg, &dtb).unwrap();
        parse_vm_interrupt(&mut vm_cfg, &crate_cfg, &dtb, None).unwrap();

        #[cfg(not(target_arch = "riscv64"))]
        assert!(vm_cfg.excluded_passthrough_irq_sources().contains(&11));
        assert!(
            vm_cfg
                .pass_through_irqs()
                .iter()
                .all(|interrupt| interrupt.source != 11)
        );
        assert!(
            vm_cfg
                .pass_through_irqs()
                .iter()
                .all(|interrupt| interrupt.source != 12)
        );
        assert!(
            vm_cfg
                .pass_through_irqs()
                .iter()
                .any(|interrupt| interrupt.source == 13)
        );
    }

    #[test]
    fn root_baseline_matches_an_empty_passthrough_list() {
        let dtb = fdt_with_pci_hosts_and_endpoint();

        // An empty passthrough list takes the baseline implicitly, and the host
        // resolves that to the same runtime root selector "/" it installs for an
        // explicit "/". Both spellings therefore reach the parser with the root
        // selector already on the AxVM config, and must produce the same guest
        // tree.
        let empty_cfg = GuestConfig {
            base: axvmconfig::VMBaseConfig {
                phys_cpu_ids: Some(vec![0]),
                guest_type: GuestProfile::Passthrough,
                ..Default::default()
            },
            ..Default::default()
        };
        let root_cfg = GuestConfig {
            base: axvmconfig::VMBaseConfig {
                phys_cpu_ids: Some(vec![0]),
                guest_type: GuestProfile::Passthrough,
                ..Default::default()
            },
            devices: GuestDevices {
                passthrough: vec![PhysicalDeviceRef {
                    path: "/".to_string(),
                }],
                ..Default::default()
            },
            ..Default::default()
        };

        let mut empty_vm = AxVMConfig::new(AxVMConfigParams {
            id: 0,
            name: "empty".to_string(),
            phys_cpu_ls: PhysCpuList::new(1, Some(vec![0]), None),
            pass_through_devices: vec![HostDeviceAssignment {
                name: "/".to_string(),
                ..Default::default()
            }],
            guest_profile: GuestProfile::Passthrough,
            ..Default::default()
        });
        let mut root_vm = AxVMConfig::new(AxVMConfigParams {
            id: 0,
            name: "root".to_string(),
            phys_cpu_ls: PhysCpuList::new(1, Some(vec![0]), None),
            pass_through_devices: vec![HostDeviceAssignment {
                name: "/".to_string(),
                ..Default::default()
            }],
            guest_profile: GuestProfile::Passthrough,
            ..Default::default()
        });

        let empty_dtb = setup_guest_fdt_from_vmm(&dtb, &mut empty_vm, &empty_cfg)
            .unwrap()
            .bytes;
        let root_dtb = setup_guest_fdt_from_vmm(&dtb, &mut root_vm, &root_cfg)
            .unwrap()
            .bytes;
        assert_eq!(empty_dtb, root_dtb);

        let guest = Fdt::from_bytes(&root_dtb).unwrap();
        // Both spellings keep the guest-assignable devices and strip the PCI
        // host bridges the baseline never keeps.
        assert!(guest.get_by_path_id("/soc/virtio_mmio@10001000").is_some());
        assert!(guest.get_by_path_id("/soc/pci@30000000").is_none());
        assert!(guest.get_by_path_id("/soc/pci@60000000").is_none());
    }
}
