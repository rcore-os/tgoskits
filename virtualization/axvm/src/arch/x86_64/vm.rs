//! x86_64 VM resource creation and initialization.

use ax_memory_addr::PAGE_SIZE_4K;
#[cfg(all(test, feature = "host-fs"))]
use axdevice::FwCfgPayloadSlot;
use axdevice::{DeviceFirmwareBinding, DeviceNodeId, DeviceNodeSpec};

use super::*;
use crate::{
    config::*,
    layout::*,
    vm::{
        prepare::{address_space::HostMappingInstall, device_plan::*, devices::*, vcpus::*, *},
        *,
    },
};

pub(crate) type X86VmPlan = SimpleVmPlan;

const ARCH_OWNED_REGIONS: [GuestOwnedRegion; 1] = [GuestOwnedRegion::new(
    X86_LOCAL_APIC_GPA,
    X86_LOCAL_APIC_SIZE,
    crate::layout::VmRegionKind::Reserved,
)];

/// PC firmware probes the five 4 KiB TIS localities even without a TPM.
/// Trap these accesses without publishing a TPM or mapping host registers.
const TPM_TIS_MMIO_BASE: usize = 0xfed4_0000;
const TPM_TIS_MMIO_SIZE: usize = 0x5000;

/// AMD FCH fixed system-management register aperture.
const AMD_FCH_MMIO_BASE: usize = 0xfed8_0000;
const AMD_FCH_MMIO_SIZE: usize = 0x1_0000;

impl X86_64Arch {
    pub(crate) fn create_vm_resources(
        config: &mut AxVMConfig,
        fw_cfg_payload: std::sync::Arc<axdevice::FwCfgPayloadSlot>,
        vcpu_mappings: &[(usize, Option<usize>, usize)],
    ) -> AxVmResult<AxVMResources> {
        // Reject a placement this target cannot describe before the device plan
        // or any firmware artifact embeds a different memory picture.
        crate::vm::memory::require_fixed_ram(config.memory_regions(), "x86_64")?;
        #[cfg(feature = "host-fs")]
        apply_host_serial(config)?;
        let device_plan = plan_devices(config, fw_cfg_payload)?;
        let levels = guest_page_table_levels(vcpu_mappings)?;
        let page_table = nested_paging::NestedPageTable::new(levels)?;
        AxVMResources::from_page_table(page_table, device_plan, |root_paddr| {
            let gpa_bits = match levels {
                3 => 39,
                4 => 48,
                _ => {
                    return ax_err!(InvalidInput, "unsupported x86 nested page-table levels");
                }
            };
            Ok(NestedPagingConfig::new(root_paddr, levels, gpa_bits, 0))
        })
    }

    pub(crate) fn init_vm(vm: &mut AxVM) -> AxVmResult {
        let key = vm.key();
        let vm_id = key.vm_id();
        let ports = vm.device_access_ports();
        vm.prepare_resources_with(|resources, config| {
            let devices = PreparedDevices::build_planned(resources, ports)?;
            let interrupt_controller = devices
                .devices()
                .interrupt_controller(axdevice_base::InterruptControllerId::new(0))?;
            // Every vCPU-owned x86 interrupt device (vLAPIC, PIT) shares the
            // run-scoped port owned by the IOAPIC interrupt domain, so timers and
            // IPIs resolve a pre-bound run binding instead of a global VM lookup.
            let binding = devices
                .devices()
                .services()
                .require::<X86InterruptDomainRuntimeKey>()?
                .run_binding();
            let placements = &resources.vcpu_placements;
            let mut vcpus = PreparedVcpus::create(vm_id, placements, |placement| {
                Ok(X86VcpuCreateConfig::new(AxvmX86VlapicRuntime::new(
                    vm_id,
                    placement.id,
                    std::sync::Arc::clone(&binding),
                )))
            })?;
            // Defer implicit mappings only if there are no explicit assignments.
            let install = if config.pass_through_devices().is_empty()
                && config.pass_through_addresses().is_empty()
                && config.pass_through_ports().is_empty()
            {
                HostMappingInstall::OnFirstFault
            } else {
                HostMappingInstall::Immediate
            };
            resources.prepare_guest_address_space(
                key,
                config,
                &ARCH_OWNED_REGIONS,
                devices.devices(),
                install,
            )?;
            resources.map_arch_address_space()?;
            let intercepted_ports = resources.resolved_port_intercepts()?;
            let intercepted_mmio = resources.resolved_mmio_intercepts()?;
            vcpus.setup(resources, config, |config, memory_regions| {
                build_vcpu_setup_config(
                    config,
                    memory_regions,
                    &intercepted_ports,
                    &intercepted_mmio,
                )
            })?;

            Ok(PreparedVm::new(vcpus, devices, interrupt_controller))
        })
    }
}

#[cfg(feature = "host-fs")]
fn apply_host_serial(config: &mut AxVMConfig) -> AxVmResult {
    let Some(serial) = ax_driver::probe::acpi::with_acpi(|acpi| acpi.serial_console()) else {
        return Ok(());
    };
    let Some(serial) = serial.map_err(|error| {
        AxVmError::invalid_config(std::format!(
            "failed to parse host ACPI serial console: {error}"
        ))
    })?
    else {
        return Ok(());
    };
    let snapshot = crate::machine::host_serial_from_acpi(serial, config.serial_profile())?;
    config.replace_machine_serial(snapshot.profile, Some(snapshot.identity))
}

fn plan_devices(
    config: &AxVMConfig,
    fw_cfg_payload: std::sync::Arc<axdevice::FwCfgPayloadSlot>,
) -> AxVmResult<X86VmPlan> {
    let low_memory_size = super::cmos::guest_low_memory_size(config)?;
    let controller_id = DeviceNodeId::new("ioapic")?;
    // One run binding is shared by the IOAPIC interrupt domain, the PIT and
    // every vCPU-owned interrupt device, so each device resolves this run's
    // signal target instead of looking up a VM identity by number.
    let interrupt_binding = std::sync::Arc::new(super::X86RunBinding::new());
    let mut nodes = std::vec![
        DeviceNodeSpec::virtual_device(
            DeviceNodeId::new("tpm-tis-mmio")?,
            super::unassigned_mmio_model(TPM_TIS_MMIO_BASE, TPM_TIS_MMIO_SIZE),
        ),
        DeviceNodeSpec::virtual_device(
            DeviceNodeId::new("amd-fch-mmio")?,
            super::unassigned_mmio_model(AMD_FCH_MMIO_BASE, AMD_FCH_MMIO_SIZE),
        ),
        DeviceNodeSpec::virtual_device(
            controller_id.clone(),
            super::ioapic_model(
                config.id(),
                0xfec0_0000,
                0x1000,
                std::sync::Arc::clone(&interrupt_binding),
            ),
        )
        .with_firmware_binding(DeviceFirmwareBinding::AcpiDevice("IOAPIC".into())),
        DeviceNodeSpec::virtual_device(
            DeviceNodeId::new("fw-cfg")?,
            std::sync::Arc::new(axdevice::FwCfgPayloadFactory::deferred_pio(
                GuestPhysAddr::from(0x510),
                0x0c,
                fw_cfg_payload,
            )),
        )
        .with_firmware_binding(DeviceFirmwareBinding::AcpiDevice("\\_SB.FWCF".into())),
        DeviceNodeSpec::virtual_device(
            DeviceNodeId::new("pit")?,
            super::pit_model(config.id(), std::sync::Arc::clone(&interrupt_binding)),
        ),
        DeviceNodeSpec::virtual_device(
            DeviceNodeId::new("pic")?,
            std::sync::Arc::new(super::pic::X86PicModel),
        ),
        DeviceNodeSpec::virtual_device(
            DeviceNodeId::new("cmos")?,
            std::sync::Arc::new(super::cmos::X86CmosModel::new(low_memory_size)),
        ),
        DeviceNodeSpec::virtual_device(
            DeviceNodeId::new("acpi-pm-timer")?,
            std::sync::Arc::new(super::acpi_pm_timer::X86AcpiPmTimerModel),
        )
        .with_dependency(controller_id.clone()),
    ];
    let ovmf = matches!(
        config.boot_policy(),
        GuestBootPolicy::AdjustKernelForBootProtocol {
            protocol: axvmconfig::VMBootProtocol::Uefi,
        }
    );
    if ovmf {
        // Q35 has no virtual TPM. Keep firmware discovery off the host TPM.
        nodes.push(DeviceNodeSpec::virtual_device(
            DeviceNodeId::new("unassigned-tpm")?,
            super::unassigned_mmio_model(0xfed4_0000, 0x1_0000),
        ));
    }
    for port in config.pass_through_ports() {
        let id = DeviceNodeId::new(std::format!("host-port-{:x}", port.base))?;
        nodes.push(DeviceNodeSpec::forwarded_host_device(
            id,
            std::sync::Arc::new(super::port::HostPortPassthroughDeviceModel::new(
                port.base,
                port.length,
            )),
        ));
    }
    crate::configured::append_configured_devices(
        config,
        &mut nodes,
        &controller_id,
        axdevice_base::InterruptControllerId::new(0),
        Some(super::pci_config::host_key()),
        None,
    )?;
    Ok(SimpleVmPlan::new(VmDevicePlan::with_pci_host_for_vm(
        config,
        nodes,
        &[],
        super::resource_pools::create(config)?,
        super::pci_config::provider(ovmf)?,
    )?))
}

#[cfg(all(test, feature = "host-fs"))]
pub(crate) fn test_plan_devices(config: &AxVMConfig) -> AxVmResult<X86VmPlan> {
    plan_devices(config, std::sync::Arc::new(FwCfgPayloadSlot::new()))
}

fn build_vcpu_setup_config(
    _config: &AxVMConfig,
    memory_regions: &[crate::vm::VMMemoryRegion],
    intercepted_ports: &[(u16, u16)],
    intercepted_mmio: &[(X86GuestPhysAddr, usize)],
) -> AxVmResult<<super::AxvmX86Vcpu as VmArchVcpuOps>::SetupConfig> {
    let mut setup_config = X86VcpuSetupConfig {
        guest_memory_regions: memory_regions
            .iter()
            .map(|region| X86GuestMemoryRegion {
                gpa: X86GuestPhysAddr::from_usize(region.gpa.as_usize()),
                hva: X86HostVirtAddr::from_usize(region.hva.as_usize()),
                size: region.size(),
            })
            .collect(),
        ..Default::default()
    };
    for &(base, size) in intercepted_ports {
        x86_result(setup_config.add_intercepted_port_range(base, size))
            .map_err(|error| AxVmError::vcpu("configure resolved device port intercept", error))?;
    }
    for &(base, size) in intercepted_mmio {
        x86_result(setup_config.add_intercepted_mmio_range(base, size))
            .map_err(|error| AxVmError::vcpu("configure resolved device MMIO intercept", error))?;
    }
    Ok(setup_config)
}

impl AxVMResources {
    fn resolved_port_intercepts(&self) -> AxVmResult<std::vec::Vec<(u16, u16)>> {
        let graph = self.planned_devices().graph();
        let mut ranges = std::vec::Vec::new();
        for node in graph.nodes() {
            ranges.extend(
                graph
                    .resources_for(node.id())?
                    .pio_ranges()
                    .map(|(_, base, size)| (base, size)),
            );
        }
        Ok(ranges)
    }

    fn resolved_mmio_intercepts(&self) -> AxVmResult<std::vec::Vec<(X86GuestPhysAddr, usize)>> {
        let graph = self.planned_devices().graph();
        let mut ranges = std::vec::Vec::new();
        for node in graph.nodes() {
            for (_, base, size) in graph.resources_for(node.id())?.mmio_ranges() {
                let base = usize::try_from(base).map_err(|_| {
                    AxVmError::invalid_config("planned device MMIO GPA does not fit usize")
                })?;
                let size = usize::try_from(size).map_err(|_| {
                    AxVmError::invalid_config("planned device MMIO size does not fit usize")
                })?;
                ranges.push((X86GuestPhysAddr::from_usize(base), size));
            }
        }
        Ok(ranges)
    }

    fn map_arch_address_space(&mut self) -> AxVmResult {
        if x86_requires_apic_access_page()? {
            let gpa = x86_apic_access_page_gpa()?;
            self.address_space
                .lock_irqsave()
                .map_linear(
                    gpa,
                    x86_apic_access_page_addr()?,
                    PAGE_SIZE_4K,
                    MappingFlags::DEVICE | MappingFlags::READ | MappingFlags::WRITE,
                )
                .map_err(|error| AxVmError::memory("map x86 APIC access page", error))?;
        }
        Ok(())
    }
}

fn guest_page_table_levels(vcpu_mappings: &[(usize, Option<usize>, usize)]) -> AxVmResult<usize> {
    crate::architecture::minimum_recorded_target_cpu_capability(
        "x86 nested page-table levels",
        vcpu_mappings,
        |cpu_id| {
            crate::percpu::select_cpu_virtualization_capability(cpu_id, |levels, _, _| {
                levels as u64
            })
        },
    )
    .map(|levels| levels as usize)
    .map_err(|error| {
        crate::architecture::unsupported_target_cpu_capability(
            "select x86 target CPU capability",
            error,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x86_device_plan_distinguishes_emulated_traps_from_host_passthrough() {
        use crate::vm::prepare::device_plan::ArchitectureVmPlan;

        let mut catalog = crate::ConfiguredDeviceCatalog::new();
        crate::machine::register_devices(&mut catalog).unwrap();
        let catalog = std::sync::Arc::new(catalog);
        let plan = |pass_through_ports| {
            let config = AxVMConfig::new(AxVMConfigParams {
                pass_through_ports,
                id: 1,
                name: "x86-platform-mmio-test".into(),
                phys_cpu_ls: PhysCpuList::new(1, None, None),
                memory_regions: std::vec![
                    axvm_types::GuestRamRequest::fixed(0, 0x2000_0000).unwrap()
                ],
                virtual_device_catalog: std::sync::Arc::clone(&catalog),
                ..Default::default()
            });
            plan_devices(
                &config,
                std::sync::Arc::new(axdevice::FwCfgPayloadSlot::new()),
            )
            .unwrap()
        };
        let emulated = plan(std::vec![]);
        assert!(!emulated.devices().has_host_passthrough());
        let graph = emulated.devices().graph();
        for (name, base, size) in [
            ("amd-fch-mmio", 0xfed8_0000, 0x1_0000),
            ("tpm-tis-mmio", 0xfed4_0000, 0x5000),
        ] {
            let resources = graph
                .resources_for(&DeviceNodeId::new(name).unwrap())
                .unwrap_or_else(|err| panic!("missing MMIO trap for {name}: {err}"));
            assert_eq!(
                resources
                    .mmio_ranges()
                    .map(|(slot, base, size)| (slot.clone(), base, size))
                    .collect::<std::vec::Vec<_>>(),
                std::vec![(ResourceSlot::new("registers").unwrap(), base, size)]
            );
        }

        let forwarded = plan(std::vec![HostPortAssignment {
            base: 0x6000,
            length: 0x80
        }]);
        assert!(forwarded.devices().graph().host_mappings().next().is_none());
        assert!(forwarded.devices().has_host_passthrough());
    }

    #[test]
    fn svm_reserves_the_local_apic_trap_region() {
        let layout = crate::layout::build_address_layout(
            0,
            0x1_0000_0000,
            [axdevice::HostPassthroughMapping::new(
                (X86_LOCAL_APIC_GPA - 0x1000) as u64,
                (X86_LOCAL_APIC_GPA - 0x1000) as u64,
                (X86_LOCAL_APIC_SIZE + 0x2000) as u64,
            )
            .unwrap()],
            &ARCH_OWNED_REGIONS,
            &[],
        )
        .unwrap();
        assert_eq!(
            layout
                .mappings()
                .iter()
                .map(|mapping| (mapping.gpa.as_usize(), mapping.size))
                .collect::<std::vec::Vec<_>>(),
            [
                (X86_LOCAL_APIC_GPA - 0x1000, 0x1000),
                (X86_LOCAL_APIC_GPA + X86_LOCAL_APIC_SIZE, 0x1000,),
            ]
        );
    }

    #[test]
    fn build_vcpu_setup_config_forwards_resolved_device_mmio_ranges() {
        let config = AxVMConfig::default_for_test(1, "x86-mmio-setup-test");
        let bar0_base = X86GuestPhysAddr::from_usize(0x8000_0000);
        let bar0_size = 0x1000;

        let setup_config =
            build_vcpu_setup_config(&config, &[], &[], &[(bar0_base, bar0_size)]).unwrap();

        let ranges = setup_config.intercepted_mmio;
        assert_eq!(
            ranges,
            std::vec![X86InterceptedMmioRange {
                base: bar0_base,
                size: bar0_size,
            }]
        );
    }
}
