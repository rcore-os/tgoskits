//! Architecture-neutral guest device-tree preparation.

use std::format;
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
use std::vec::Vec;

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
use axvmconfig::{GuestConfig, VMBootProtocol};

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
use crate::boot::{BootImageProvider, fdt::GuestDtbImage};
use crate::{
    AxVmError, AxVmResult, ax_err_type,
    config::AxVMConfig,
    machine::{GuestGicCpuRegion, GuestGicProfile, GuestPlicProfile, GuestSerialFdtInterrupt},
};

#[cfg(any(target_arch = "aarch64", test))]
pub(crate) mod cpu;
pub(crate) mod create;
mod device;
#[cfg(target_arch = "riscv64")]
pub(crate) use device::node_enabled;
mod disabled;
#[cfg(target_arch = "riscv64")]
pub(crate) use disabled::validate_runtime;
mod import;
pub(crate) mod interrupt;
mod parser;
#[cfg(any(target_arch = "aarch64", test))]
pub(crate) mod pci;
mod policy;
mod print;
mod references;
#[cfg(target_arch = "riscv64")]
pub(crate) use references::expand_plic_interrupts;
mod registers;
mod reserved;
pub(crate) mod serial;
pub(crate) mod timer;
pub(crate) mod tree;

#[cfg(test)]
mod tree_tests;

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub use parser::*;
pub use policy::{DecodedInterrupt, GuestFdtPolicy};

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub fn prepare_dtb_guest(
    vm_config: &mut AxVMConfig,
    vm_create_config: &mut GuestConfig,
    provider: &dyn BootImageProvider,
) -> AxVmResult<Option<GuestDtbImage>> {
    let host_fdt_bytes = try_get_host_fdt();
    if let Some(host_fdt_bytes) = host_fdt_bytes {
        let host_fdt = parse_host_fdt(host_fdt_bytes)?;
        crate::boot::fdt::core::validate_native_power_protection(&host_fdt)?;
    }
    resolve_machine_resources_from_host(vm_config, host_fdt_bytes)?;

    let uefi = vm_create_config.kernel.effective_boot_protocol() == VMBootProtocol::Uefi;
    // Load the developer-supplied DTB at most once so the console contract and
    // the guest image are always derived from the same bytes.
    let provided_dtb = if uefi {
        None
    } else {
        get_developer_provided_dtb(vm_config, vm_create_config, provider)?
    };
    // Explicit guest firmware owns the virtualized GIC and UART resources.
    // Resolve them exactly once so the console contract validated below is the
    // one the immutable device plan is actually built from. Adopting supplied
    // firmware overwrites the machine profiles, so the controller baseline is
    // captured first: the console contract has to be serviceable by the
    // controller this VM would otherwise provide.
    #[cfg(target_arch = "riscv64")]
    if let Some(bytes) = provided_dtb.as_deref() {
        let template = tree::FdtTree::from_bytes(bytes)?;
        if template
            .inner()
            .node(template.inner().root_id())
            .is_some_and(|node| node.get_property("axvisor,virtual-aia").is_some())
        {
            let placements = vm_config.phys_cpu_ls.get_vcpu_affinities_pcpu_ids();
            let mask = placements
                .first()
                .and_then(|p| p.1)
                .filter(|m| m.count_ones() == 1)
                .ok_or_else(|| {
                    crate::AxVmError::invalid_config("virtual AIA requires a pinned vCPU")
                })?;
            let host = try_get_host_fdt().ok_or_else(|| {
                crate::AxVmError::invalid_config("virtual AIA requires host firmware")
            })?;
            vm_config.virtual_aia = Some(crate::arch::current::validate_imsic_host(
                mask.trailing_zeros() as usize,
                host,
            )?);
        }
    }
    let baseline_gic = vm_config.gic_profile().cloned();
    let baseline_plic = vm_config.plic_profile().cloned();
    if !uefi {
        select_guest_machine_resources(vm_config, provided_dtb.as_deref())?;
    }
    // An optional ITS consumes guest command queues. Suppress its runtime
    // binding together with its firmware node, after selecting the final DTB.
    if !uefi && let Some(mut gic) = vm_config.gic_profile().cloned() {
        gic.its.retain(|its| {
            !vm_create_config
                .devices
                .disabled
                .iter()
                .any(|device| device::selector_includes_path(&device.path, &its.node_path))
        });
        vm_config.replace_machine_gic(gic)?;
    }
    resolve_console_profile(
        vm_config,
        host_fdt_bytes,
        provided_dtb.as_deref(),
        baseline_gic,
        baseline_plic,
    )?;

    if uefi {
        skip_guest_dtb(vm_config, vm_create_config);
        return Ok(None);
    }

    let guest_dtb = build_guest_dtb(vm_config, vm_create_config, provided_dtb, host_fdt_bytes)?;
    let Some(guest) = guest_dtb else {
        clear_unresolved_dtb_config(vm_config, vm_create_config);
        return Ok(None);
    };
    guest
        .resolve_passthrough(vm_config, vm_create_config, host_fdt_bytes)
        .map(Some)
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
impl create::ProjectedFdt {
    /// Consume the projection with its own phandles before publishing the voltage domains.
    fn resolve_passthrough(
        self,
        vm_config: &mut AxVMConfig,
        vm_create_config: &GuestConfig,
        host_dtb: Option<&[u8]>,
    ) -> AxVmResult<GuestDtbImage> {
        validate_reserved_memory(&self.bytes)?;
        parser::resolve_projected_passthrough(
            vm_config,
            vm_create_config,
            &self.bytes,
            host_dtb,
            &self.power.gpio_phandles,
        )?;
        reject_mutable_native_power_overlap(vm_config)?;
        vm_config.set_mediated_voltage_domains(self.power.domains);
        Ok(GuestDtbImage::new(self.bytes))
    }
}

/// Applies the console-source priority to the machine serial profile.
///
/// An explicit `console0` virtual device wins outright. Otherwise a supplied
/// guest DTB console contract is honored before the host-selected serial, and a
/// machine profile is preserved when neither firmware source selects one.
fn resolve_console_profile(
    vm_config: &mut AxVMConfig,
    host_fdt_bytes: Option<&[u8]>,
    provided_dtb: Option<&[u8]>,
    baseline_gic: Option<GuestGicProfile>,
    baseline_plic: Option<GuestPlicProfile>,
) -> AxVmResult {
    let machine = crate::machine::current_machine_profile(vm_config.phys_cpu_ls.cpu_num());
    let Some(interrupt_encoding) = machine.serial_fdt_interrupt else {
        return Ok(());
    };
    let explicit_console = has_explicit_console(vm_config);
    let Some(resolved) = serial::resolve_console_source(
        vm_config.serial_profile(),
        interrupt_encoding,
        explicit_console,
        provided_dtb,
        host_fdt_bytes,
    )?
    else {
        return Ok(());
    };

    let source = resolved.source;
    if source == serial::ConsoleSource::Supplied {
        validate_supplied_console_controller(
            baseline_gic,
            baseline_plic,
            &resolved,
            interrupt_encoding,
        )?;
    }
    let controller_phandle = vm_config
        .gic_profile()
        .and_then(|gic| gic.node_phandle)
        .or_else(|| vm_config.plic_profile().and_then(|plic| plic.node_phandle));
    let mut snapshot = resolved.snapshot;
    if source == serial::ConsoleSource::Supplied {
        serial::normalize_console_identity(
            &mut snapshot.identity,
            interrupt_encoding,
            controller_phandle,
        );
    }
    if snapshot.profile != vm_config.serial_profile() {
        info!(
            "VM[{}] virtual UART follows the firmware-selected UART: {:?}",
            vm_config.id(),
            snapshot.profile
        );
    }
    vm_config.replace_machine_serial(snapshot.profile, Some(snapshot.identity))?;
    Ok(())
}

/// Rejects a supplied DTB whose selected console names an interrupt controller
/// the prepared per-VM controller cannot serve.
fn has_explicit_console(vm_config: &AxVMConfig) -> bool {
    vm_config
        .virtual_device_requests()
        .iter()
        .any(|request| request.id == "console0")
}

/// Checks that supplied firmware's console controller can be served here.
///
/// `baseline_gic`/`baseline_plic` are the controller profiles captured before
/// supplied firmware was adopted, so the comparison is against the controller
/// this VM would otherwise provide rather than against a copy of the same
/// firmware. Path and phandle differences are normalized later and therefore
/// do not take part in the comparison.
fn validate_supplied_console_controller(
    baseline_gic: Option<GuestGicProfile>,
    baseline_plic: Option<GuestPlicProfile>,
    resolved: &serial::ResolvedConsole,
    interrupt_encoding: GuestSerialFdtInterrupt,
) -> AxVmResult {
    match interrupt_encoding {
        GuestSerialFdtInterrupt::GicSpi => {
            let supplied = resolved.supplied_gic.as_ref().ok_or_else(|| {
                ax_err_type!(
                    InvalidData,
                    "supplied guest DTB console has no usable GIC interrupt controller"
                )
            })?;
            let runtime = baseline_gic.ok_or_else(|| {
                ax_err_type!(
                    InvalidData,
                    "per-VM AArch64 GIC is unavailable for the supplied console"
                )
            })?;
            if !gic_controller_layout_compatible(&runtime, supplied) {
                return Err(ax_err_type!(
                    InvalidData,
                    "supplied guest DTB console GIC layout cannot be served by the per-VM GIC"
                ));
            }
        }
        GuestSerialFdtInterrupt::PlicSource => {
            let supplied = resolved.supplied_plic.as_ref().ok_or_else(|| {
                ax_err_type!(
                    InvalidData,
                    "supplied guest DTB console has no usable PLIC interrupt controller"
                )
            })?;
            let runtime = baseline_plic.ok_or_else(|| {
                ax_err_type!(
                    InvalidData,
                    "per-VM RISC-V PLIC is unavailable for the supplied console"
                )
            })?;
            if supplied.base != runtime.base || supplied.length != runtime.length {
                return Err(ax_err_type!(
                    InvalidData,
                    "supplied guest DTB console PLIC window cannot be served by the per-VM PLIC"
                ));
            }
        }
    }
    Ok(())
}

/// Returns whether the prepared per-VM GIC can serve a supplied console's GIC.
///
/// The node path and phandle are normalized later, so only the compatible model
/// and the runtime distributor/per-CPU geometry have to agree.
fn gic_controller_layout_compatible(runtime: &GuestGicProfile, supplied: &GuestGicProfile) -> bool {
    let cpu_region_matches = match (&runtime.cpu_region, &supplied.cpu_region) {
        (GuestGicCpuRegion::CpuInterface(runtime), GuestGicCpuRegion::CpuInterface(supplied)) => {
            runtime == supplied
        }
        (
            GuestGicCpuRegion::Redistributors(runtime),
            GuestGicCpuRegion::Redistributors(supplied),
        ) => runtime == supplied,
        _ => false,
    };
    runtime.compatible == supplied.compatible
        && runtime.distributor == supplied.distributor
        && cpu_region_matches
}

fn resolve_machine_resources_from_host(
    vm_config: &mut AxVMConfig,
    host_fdt_bytes: Option<&[u8]>,
) -> AxVmResult {
    let Some(host_fdt_bytes) = host_fdt_bytes else {
        return Ok(());
    };
    let host_fdt = fdt_edit::Fdt::from_bytes(host_fdt_bytes).map_err(|err| {
        ax_err_type!(
            InvalidData,
            format!("Failed to parse host FDT while resolving machine resources: {err:#?}")
        )
    })?;
    let machine = crate::machine::current_machine_profile(vm_config.phys_cpu_ls.cpu_num());
    // An explicit `console0` device declares the console geometry itself, so the
    // strict console resolver below intentionally leaves the machine profile
    // untouched for it. Adopt the host-selected UART as that baseline first: the
    // request inherits the register shift/width, clock and IRQ it does not spell
    // out, and the plan needs the host firmware identity to replace the physical
    // UART. Guests without `console0` keep the documented priority, where the
    // strict resolver alone applies the supplied guest DTB and then host firmware.
    if has_explicit_console(vm_config) {
        let current = vm_config.serial_profile();
        if let Some(interrupt_encoding) = machine.serial_fdt_interrupt
            && let Some(resolved) =
                serial::host_selected_serial(&host_fdt, current, interrupt_encoding)?
        {
            if resolved.profile != current {
                info!(
                    "VM[{}] virtual UART follows the host-selected UART: {:?}",
                    vm_config.id(),
                    resolved.profile
                );
            }
            vm_config.replace_machine_serial(resolved.profile, Some(resolved.identity))?;
        }
    }
    if let Some(gic) = interrupt::host_gic_profile(&host_fdt)? {
        info!(
            "VM[{}] virtual GIC follows host firmware resources: {:?}",
            vm_config.id(),
            gic
        );
        vm_config.replace_machine_gic(gic)?;
    }
    if machine.timer.is_some() {
        let timer = timer::host_timer_profile(&host_fdt)?.ok_or_else(|| {
            ax_err_type!(
                InvalidData,
                "host FDT does not provide a valid arm,armv8-timer node"
            )
        })?;
        info!(
            "VM[{}] architectural timer follows host firmware PPIs",
            vm_config.id()
        );
        vm_config.replace_machine_timer(timer)?;
    }
    if let Some(plic) = interrupt::host_plic_profile(&host_fdt)? {
        info!(
            "VM[{}] virtual PLIC follows host firmware resources: {:?}",
            vm_config.id(),
            plic
        );
        vm_config.replace_machine_plic(plic)?;
    }
    Ok(())
}

pub(crate) fn selected_guest_fdt_policy() -> GuestFdtPolicy {
    super::guest_fdt_policy()
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn skip_guest_dtb(vm_config: &mut AxVMConfig, vm_create_config: &mut GuestConfig) {
    info!(
        "VM[{}] uses UEFI boot protocol, skipping guest DTB handling",
        vm_config.id()
    );
    vm_config.clear_dtb_load_gpa();
    vm_create_config.kernel.dtb_load_addr = None;
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn build_guest_dtb(
    vm_config: &mut AxVMConfig,
    vm_create_config: &GuestConfig,
    provided_dtb: Option<Vec<u8>>,
    host_fdt_bytes: Option<&'static [u8]>,
) -> AxVmResult<Option<create::ProjectedFdt>> {
    match (host_fdt_bytes, provided_dtb) {
        (Some(host_bytes), Some(provided)) => {
            let host_fdt = parse_host_fdt(host_bytes)?;
            set_phys_cpu_sets(vm_config, &host_fdt, vm_create_config)?;
            info!("VM[{}] found DTB, parsing...", vm_config.id());
            let provided_fdt = parse_host_fdt(&provided)?;
            create::validate_provided_native_power(&provided_fdt, vm_config)?;
            if vm_config.uses_host_profile() {
                // Physical holes belong to the host, even when the supplied
                // firmware omits a controller or selects a different console.
                if selected_guest_fdt_policy().require_host_resources {
                    reserve_excluded_device_ranges(vm_config, vm_create_config, host_bytes)?;
                } else {
                    parser::reserve_host_interrupt_controllers(
                        vm_config,
                        vm_create_config,
                        &host_fdt,
                    )?;
                }
            }
            reserve_excluded_device_ranges(vm_config, vm_create_config, &provided)?;
            let updated = update_provided_fdt(&provided, Some(host_bytes), vm_create_config)?;
            let updated =
                create::sanitize_provided_guest_fdt(&updated, vm_config, Some(&host_fdt))?;
            crate::boot::fdt::core::parser::configure_explicit_scmi_whitelist(
                &host_fdt,
                &updated.bytes,
                vm_config,
            )?;
            Ok(Some(updated))
        }
        (Some(host_bytes), None) => {
            let host_fdt = parse_host_fdt(host_bytes)?;
            set_phys_cpu_sets(vm_config, &host_fdt, vm_create_config)?;
            info!(
                "VM[{}] DTB not found, generating from the VM configuration",
                vm_config.id()
            );
            setup_guest_fdt_from_vmm(host_bytes, vm_config, vm_create_config).map(Some)
        }
        (None, Some(provided)) => {
            info!("VM[{}] found DTB, parsing...", vm_config.id());
            let provided_fdt = parse_host_fdt(&provided)?;
            create::validate_provided_native_power(&provided_fdt, vm_config)?;
            reserve_excluded_device_ranges(vm_config, vm_create_config, &provided)?;
            let updated = update_provided_fdt(&provided, None, vm_create_config)?;
            let updated = create::sanitize_provided_guest_fdt(&updated, vm_config, None)?;
            Ok(Some(updated))
        }
        (None, None) => {
            warn!(
                "VM[{}] no guest DTB provided; continuing without generated DTB",
                vm_config.id()
            );
            Ok(None)
        }
    }
}

// Explicit guest firmware owns the virtualized GIC. Resolve it before reserving
// MMIO ranges and constructing the immutable device plan; the console contract
// is resolved exactly once below by `resolve_console_profile`, without a second
// independent selection path that could silently disagree with it.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn select_guest_machine_resources(
    vm_config: &mut AxVMConfig,
    provided_dtb: Option<&[u8]>,
) -> AxVmResult {
    if let Some(current) = vm_config.gic_profile() {
        let gic =
            interrupt::select_guest_gic(current, provided_dtb, vm_config.uses_host_profile())?;
        vm_config.replace_machine_gic(gic)?;
    }
    Ok(())
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn parse_host_fdt(host_fdt_bytes: &[u8]) -> AxVmResult<fdt_edit::Fdt> {
    fdt_edit::Fdt::from_bytes(host_fdt_bytes)
        .map_err(|err| ax_err_type!(InvalidData, format!("Failed to parse host FDT: {err:#?}")))
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn host_power_manifest_for_overlap_check()
-> AxVmResult<Option<rdif_cpufreq::native::NativePowerResources>> {
    let Some(bytes) = try_get_host_fdt() else {
        let Some(manifest) = rdif_cpufreq::native::native_power_resources() else {
            return Ok(None);
        };
        manifest
            .validate_structure()
            .map_err(AxVmError::invalid_config)?;
        return Ok(Some(manifest));
    };
    let host_fdt = parse_host_fdt(bytes)?;
    validate_native_power_protection(&host_fdt)
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "riscv64")))]
fn host_power_manifest_for_overlap_check()
-> AxVmResult<Option<rdif_cpufreq::native::NativePowerResources>> {
    let Some(manifest) = rdif_cpufreq::native::native_power_resources() else {
        return Ok(None);
    };
    manifest
        .validate_structure()
        .map_err(AxVmError::invalid_config)?;
    Ok(Some(manifest))
}

fn reject_mutable_native_power_overlap(vm_config: &AxVMConfig) -> AxVmResult<()> {
    if vm_config.native_power_grant().is_some() {
        return Ok(());
    }
    let manifest = host_power_manifest_for_overlap_check()?;
    let Some(manifest) = manifest else {
        return Ok(());
    };
    let mediated_scmi_shmem =
        rdif_cpufreq::native::scmi_proxy().is_some() && vm_config.uses_passthrough_address_space();
    reject_overlap_with_manifest(vm_config, &manifest, mediated_scmi_shmem)
}

fn reject_overlap_with_manifest(
    vm_config: &AxVMConfig,
    manifest: &rdif_cpufreq::native::NativePowerResources,
    mediated_scmi_shmem: bool,
) -> AxVmResult<()> {
    let mut ranges: Vec<_> = manifest
        .providers
        .iter()
        .filter(|provider| provider.mutable)
        .flat_map(|provider| provider.mmio.iter().copied())
        .collect();
    if !mediated_scmi_shmem {
        ranges.extend(
            manifest
                .firmware_channels
                .iter()
                .map(|channel| channel.shmem)
                .filter(|range| range.is_valid()),
        );
    }
    let overlaps = |start: u64, length: u64, range: rdif_cpufreq::native::NativeMmioRange| {
        let end = start.saturating_add(length);
        let range_end = range.end().unwrap_or(u64::MAX);
        start < range_end && range.base < end
    };
    for device in vm_config.pass_through_devices() {
        let start = device.base_gpa as u64;
        let length = device.length as u64;
        if let Some(range) = ranges
            .iter()
            .copied()
            .find(|range| overlaps(start, length, *range))
        {
            return Err(AxVmError::invalid_config(format!(
                "passthrough device {} range {:#x}..{:#x} overlaps host-owned native power \
                 resource {:#x}+{:#x}",
                device.name,
                start,
                start.saturating_add(length),
                range.base,
                range.length
            )));
        }
    }
    let all_owned = manifest.mutable_mmio_ranges();
    for address in vm_config.pass_through_addresses() {
        let start = address.base_gpa as u64;
        let length = address.length as u64;
        if let Some(range) = all_owned
            .iter()
            .copied()
            .find(|range| overlaps(start, length, *range))
        {
            return Err(AxVmError::invalid_config(format!(
                "explicit passthrough address range {:#x}+{length:#x} overlaps host-owned native \
                 power resource {:#x}+{:#x}",
                start, range.base, range.length
            )));
        }
    }
    for region in vm_config.memory_regions() {
        let Some((start, end)) = region.fixed_range() else {
            continue;
        };
        let length = end - start;
        if let Some(range) = all_owned
            .iter()
            .copied()
            .find(|range| overlaps(start, length, *range))
        {
            return Err(AxVmError::invalid_config(format!(
                "guest memory region {:#x}+{length:#x} overlaps host-owned native power resource \
                 {:#x}+{:#x}",
                start, range.base, range.length
            )));
        }
    }
    Ok(())
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn clear_unresolved_dtb_config(vm_config: &mut AxVMConfig, vm_create_config: &mut GuestConfig) {
    error!(
        "VM[{}] DTB not found in memory, skipping...",
        vm_config.id()
    );
    let unresolved_devices = vm_config
        .pass_through_devices()
        .iter()
        .filter(|device| device.length == 0)
        .cloned()
        .collect::<Vec<_>>();
    if !unresolved_devices.is_empty() {
        warn!(
            "VM[{}] clearing {} unresolved passthrough discovery device(s)",
            vm_config.id(),
            unresolved_devices.len()
        );
        for device in unresolved_devices {
            vm_config.remove_pass_through_device(device);
        }
    }
    vm_config.clear_dtb_load_gpa();
    vm_create_config.kernel.dtb_load_addr = None;
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn get_developer_provided_dtb(
    _vm_config: &AxVMConfig,
    config: &GuestConfig,
    provider: &dyn BootImageProvider,
) -> AxVmResult<Option<Vec<u8>>> {
    config
        .kernel
        .dtb_path
        .as_deref()
        .map(|path| provider.read_file(path))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::{
        gic_controller_layout_compatible, resolve_console_profile,
        resolve_machine_resources_from_host,
    };
    use crate::{
        config::{AxVMConfig, AxVMConfigParams, GuestProfile},
        machine::{
            GuestGicCpuRegion, GuestGicProfile, GuestGicRedistributorProfile, GuestMmioRegion,
        },
    };

    fn gic_profile(distributor: (usize, usize), redistributor: (usize, usize)) -> GuestGicProfile {
        GuestGicProfile {
            compatible: "arm,gic-v3".into(),
            node_path: "/interrupt-controller@fe600000".into(),
            node_phandle: Some(1),
            distributor: GuestMmioRegion {
                base: distributor.0,
                length: distributor.1,
            },
            cpu_region: GuestGicCpuRegion::Redistributors(GuestGicRedistributorProfile {
                regions: vec![GuestMmioRegion {
                    base: redistributor.0,
                    length: redistributor.1,
                }],
                stride: 0x2_0000,
            }),
            its: Vec::new(),
        }
    }

    #[test]
    fn virtualized_guest_without_host_debug_uart_keeps_machine_profile() {
        let mut config = AxVMConfig::new(AxVMConfigParams {
            guest_profile: GuestProfile::Virtualized,
            ..Default::default()
        });
        let original = config.serial_profile();
        resolve_machine_resources_from_host(&mut config, None).unwrap();
        let baseline_gic = config.gic_profile().cloned();
        let baseline_plic = config.plic_profile().cloned();
        resolve_console_profile(&mut config, None, None, baseline_gic, baseline_plic).unwrap();
        assert_eq!(config.serial_profile(), original);
    }

    /// Builds a supplied DTB with a console outside the machine's default window.
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    fn supplied_console_firmware() -> Vec<u8> {
        use fdt_edit::{Node, Property};
        use fdt_raw::RegInfo;

        use super::tree::{FdtTree, prop_string};

        fn prop_u32(name: &str, value: u32) -> Property {
            let mut prop = Property::new(name, std::vec![]);
            prop.set_u32_ls(&[value]);
            prop
        }

        fn prop_u32_list(name: &str, values: &[u32]) -> Property {
            let mut prop = Property::new(name, std::vec![]);
            prop.set_u32_ls(values);
            prop
        }

        let mut tree = FdtTree::new();
        let root = tree.inner().root_id();
        tree.set_property(root, prop_u32("#address-cells", 2))
            .unwrap();
        tree.set_property(root, prop_u32("#size-cells", 2)).unwrap();
        tree.set_property(root, prop_u32("interrupt-parent", 7))
            .unwrap();
        let (name, compatible, interrupts, regs): (_, _, &[u32], &[RegInfo]) =
            if cfg!(target_arch = "riscv64") {
                (
                    "interrupt-controller@c000000",
                    "riscv,plic0",
                    &[5],
                    &[RegInfo::new(0x0c00_0000, Some(0x400_0000))],
                )
            } else {
                (
                    "intc@8000000",
                    "arm,gic-v3",
                    &[0, 1, 4],
                    &[
                        RegInfo::new(0x0800_0000, Some(0x1_0000)),
                        RegInfo::new(0x080a_0000, Some(0xf6_0000)),
                    ],
                )
            };
        let controller = tree.add_node(root, Node::new(name));
        tree.set_property(controller, prop_string("compatible", compatible))
            .unwrap();
        tree.set_property(
            controller,
            Property::new("interrupt-controller", std::vec![]),
        )
        .unwrap();
        tree.set_property(
            controller,
            prop_u32("#interrupt-cells", interrupts.len() as u32),
        )
        .unwrap();
        tree.set_property(controller, prop_u32("phandle", 7))
            .unwrap();
        tree.inner_mut()
            .view_typed_mut(controller)
            .unwrap()
            .set_regs(regs);

        let compatible = if cfg!(target_arch = "riscv64") {
            "ns16550a"
        } else {
            "arm,pl011"
        };
        let serial = tree.add_node(root, Node::new("serial@fe000000"));
        tree.set_property(serial, prop_string("compatible", compatible))
            .unwrap();
        tree.inner_mut()
            .view_typed_mut(serial)
            .unwrap()
            .set_regs(&[RegInfo::new(0xfe00_0000, Some(0x1000))]);
        tree.set_property(serial, prop_u32_list("interrupts", interrupts))
            .unwrap();
        let chosen = tree.ensure_path("/chosen").unwrap();
        tree.set_property(chosen, prop_string("stdout-path", "/serial@fe000000"))
            .unwrap();
        tree.finish()
    }

    #[test]
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    fn explicit_console0_keeps_the_machine_serial_profile() {
        use axvmconfig::VirtualDeviceRequest;

        let supplied = supplied_console_firmware();
        let request = || VirtualDeviceRequest {
            id: String::from("console0"),
            model: String::from("mmio-serial"),
            options: Default::default(),
        };
        let config_with = |requests: Vec<VirtualDeviceRequest>| {
            AxVMConfig::new(AxVMConfigParams {
                guest_profile: GuestProfile::Virtualized,
                virtual_device_requests: requests,
                ..Default::default()
            })
        };
        // Use the fixture's controller geometry as the per-VM baseline.
        let supplied_fdt = fdt_edit::Fdt::from_bytes(&supplied).unwrap();
        let baseline_gic = super::interrupt::host_gic_profile(&supplied_fdt).unwrap();
        let baseline_plic = super::interrupt::host_plic_profile(&supplied_fdt).unwrap();

        // Control: without an explicit console0 the supplied firmware owns the
        // virtual UART, which is what makes the assertion below meaningful.
        let mut adopted = config_with(Vec::new());
        let before = adopted.serial_profile();
        resolve_console_profile(
            &mut adopted,
            None,
            Some(&supplied),
            baseline_gic.clone(),
            baseline_plic.clone(),
        )
        .expect("supplied firmware must be adoptable");
        assert_ne!(
            adopted.serial_profile(),
            before,
            "control: supplied firmware owns the virtual UART when no console0 is declared"
        );

        // An explicit `console0` outranks supplied firmware: the machine serial
        // profile must stay the source of truth for the console resolution.
        let mut explicit = config_with(vec![request()]);
        let original = explicit.serial_profile();
        resolve_console_profile(
            &mut explicit,
            None,
            Some(&supplied),
            baseline_gic,
            baseline_plic,
        )
        .unwrap();
        assert_eq!(explicit.serial_profile(), original);
    }

    #[test]
    fn supplied_console_gic_layout_must_be_served_by_the_per_vm_controller() {
        let runtime = gic_profile((0xfe60_0000, 0x1_0000), (0xfe68_0000, 0x10_0000));

        // Path and phandle differences are normalized later and must not fail.
        let mut renamed = gic_profile((0xfe60_0000, 0x1_0000), (0xfe68_0000, 0x10_0000));
        renamed.node_path = "/soc/interrupt-controller@fe600000".into();
        renamed.node_phandle = Some(0x99);
        assert!(gic_controller_layout_compatible(&runtime, &renamed));

        // A QEMU-style GIC window cannot be served by the RK3588 per-VM GIC.
        let mismatched = gic_profile((0x0800_0000, 0x1_0000), (0x080a_0000, 0xf6_0000));
        assert!(!gic_controller_layout_compatible(&runtime, &mismatched));
    }

    #[test]
    fn native_overlap_check_is_noop_without_manifest() {
        let config = AxVMConfig::default_for_test(1, "overlap");
        super::reject_mutable_native_power_overlap(&config).unwrap();
    }

    #[test]
    fn explicit_memory_and_address_overlap_with_host_power_is_rejected() {
        use axvm_types::{GuestRamRequest, HostAddressAssignment, HostDeviceAssignment};
        use rdif_cpufreq::native::{
            NativeDomainResource, NativeFirmwareChannel, NativeMmioRange, NativePowerResources,
            NativeProviderResource,
        };

        let manifest = NativePowerResources {
            domains: std::vec![NativeDomainResource {
                id: rdif_cpufreq::DomainId::new(0),
                hardware_cpu_ids: std::vec![0],
                opp_frequencies_hz: std::vec![1_000_000_000],
                provider_refs: std::vec![],
            }],
            cpus: std::vec![rdif_cpufreq::native::NativeCpuResource {
                hardware_id: 0,
                domain_index: 0,
                provider_refs: std::vec![],
                opp_frequencies_hz: std::vec![1_000_000_000],
            }],
            providers: std::vec![NativeProviderResource {
                phandle: 1,
                path: "/syscon@fd590000".into(),
                mutable: true,
                mmio: std::vec![NativeMmioRange::new(0xfd59_0000, 0x100)],
                specifiers: std::vec![std::vec![]],
                firmware_channel: None,
            }],
            firmware_channels: std::vec![NativeFirmwareChannel {
                node_path: "/firmware/scmi".into(),
                compatible: "arm,scmi-smc".into(),
                function_id: 0x8200_0010,
                shmem: NativeMmioRange::new(0x10f000, 0x100),
            }],
            read_only_refs: std::vec![],
            voltage_domains: std::vec![],
            thermal_refs: std::vec![],
            unsupported: None,
        };
        let mut config = AxVMConfig::default_for_test(1, "overlap");
        config.add_pass_through_device(HostDeviceAssignment {
            name: "/syscon@fd590000".into(),
            base_gpa: 0xfd59_0000,
            base_hpa: 0xfd59_0000,
            length: 0x100,
        });
        let error = super::reject_overlap_with_manifest(&config, &manifest, true).unwrap_err();
        assert!(error.to_string().contains("host-owned native power"));

        let config = AxVMConfig::new(AxVMConfigParams {
            pass_through_addresses: std::vec![HostAddressAssignment {
                base_gpa: 0x10f000,
                length: 0x100,
            }],
            ..Default::default()
        });
        let error = super::reject_overlap_with_manifest(&config, &manifest, true).unwrap_err();
        assert!(error.to_string().contains("explicit passthrough address"));

        let mut config = AxVMConfig::default_for_test(1, "overlap");
        config.set_memory_regions(std::vec![
            GuestRamRequest::fixed(0xfd59_0000, 0x1000).unwrap()
        ]);
        let error = super::reject_overlap_with_manifest(&config, &manifest, true).unwrap_err();
        assert!(error.to_string().contains("guest memory region"));
    }

    #[test]
    fn only_mediated_scmi_shmem_passthrough_is_allowed() {
        use axvm_types::HostDeviceAssignment;
        use rdif_cpufreq::native::{NativeFirmwareChannel, NativeMmioRange, NativePowerResources};

        let manifest = NativePowerResources {
            firmware_channels: std::vec![NativeFirmwareChannel {
                node_path: "/firmware/scmi".into(),
                compatible: "arm,scmi-smc".into(),
                function_id: 0x8200_0010,
                shmem: NativeMmioRange::new(0x10f000, 0x100),
            }],
            ..Default::default()
        };
        let mut config = AxVMConfig::default_for_test(1, "scmi-shmem");
        config.add_pass_through_device(HostDeviceAssignment {
            name: "/sram@10f000".into(),
            base_gpa: 0x10f000,
            base_hpa: 0x10f000,
            length: 0x100,
        });
        super::reject_overlap_with_manifest(&config, &manifest, true).unwrap();
        let error = super::reject_overlap_with_manifest(&config, &manifest, false).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("host-owned native power resource")
        );
    }
}
