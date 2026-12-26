//! RISC-V VM resource creation and initialization.

use axdevice::{DeviceFirmwareBinding, DeviceNodeId, DeviceNodeSpec};
use axvm_types::{NestedPagingConfig, VmArchVcpuOps};

use super::{
    fdt::{GuestVectorProfile, VectorIsa},
    policy::RiscvVcpuCreateConfig,
    *,
};
use crate::{
    AxVmError, AxVmResult, ax_err,
    config::*,
    vm::{
        prepare::{address_space::HostMappingInstall, device_plan::*, devices::*, vcpus::*, *},
        *,
    },
};

pub(crate) type RiscvVmPlan = SimpleVmPlan;

impl Riscv64Arch {
    pub(crate) fn create_vm_resources(
        config: &mut AxVMConfig,
        _fw_cfg_payload: std::sync::Arc<axdevice::FwCfgPayloadSlot>,
        vcpu_mappings: &[(usize, Option<usize>, usize)],
    ) -> AxVmResult<AxVMResources> {
        let device_plan = plan_devices(config, vcpu_mappings)?;
        let levels = guest_page_table_levels(vcpu_mappings)?;
        let page_table = npt::NestedPageTable::new(levels)?;
        AxVMResources::from_page_table(page_table, device_plan, |root_paddr| {
            nested_paging_config(root_paddr, levels)
        })
    }

    pub(crate) fn init_vm(vm: &mut AxVM) -> AxVmResult {
        let key = vm.key();
        let vm_id = key.vm_id();
        let ports = vm.device_access_ports();
        vm.prepare_resources_with(|resources, config| {
            let placements = &resources.vcpu_placements;
            let dtb_addr = config.image_config().dtb_load_gpa.unwrap_or_default();
            let vector = guest_vector_profile(
                resources
                    .boot_description
                    .device_tree()
                    .map(|tree| tree.bytes()),
                placements,
            )?;
            let mut vcpus = PreparedVcpus::create(vm_id, placements, |placement| {
                let (vector_register_bytes, vector_host_cpu_id) = match vector {
                    GuestVectorProfile::Disabled => (0, None),
                    GuestVectorProfile::Enabled { register_bytes } => (
                        register_bytes,
                        Some(placement.placement.affinity().trailing_zeros() as usize),
                    ),
                };
                Ok(RiscvVcpuCreateConfig {
                    hart_id: placement.phys_cpu_id,
                    dtb_addr: dtb_addr.as_usize(),
                    vector_register_bytes,
                    vector_host_cpu_id,
                    imsic: config.virtual_aia,
                })
            })?;
            let devices = PreparedDevices::build_planned(resources, ports)?;
            let interrupt_controller = devices
                .devices()
                .interrupt_controller(axdevice_base::InterruptControllerId::new(0))?;
            resources.prepare_guest_address_space(
                key,
                config,
                &[],
                devices.devices(),
                HostMappingInstall::Immediate,
            )?;
            vcpus.setup(resources, config, build_vcpu_setup_config)?;

            Ok(PreparedVm::new(vcpus, devices, interrupt_controller))
        })
    }
}

fn guest_vector_profile(
    guest: Option<&[u8]>,
    placements: &[VcpuPlacement],
) -> AxVmResult<GuestVectorProfile> {
    use crate::boot::fdt::core;

    // Parse the host tree lazily. Scalar-only guests need neither the host
    // vector description nor telemetry from the hardware vector probe.
    let host = std::cell::OnceCell::new();
    GuestVectorProfile::select(
        guest,
        placements
            .iter()
            .map(|placement| placement.placement.affinity()),
        |cpu| {
            let bytes = crate::percpu::cpu_vector_register_bytes(cpu)?;
            let host = host
                .get_or_init(|| {
                    core::try_get_host_fdt()
                        .and_then(|bytes| core::tree::FdtTree::from_bytes(bytes).ok())
                })
                .as_ref()?
                .inner();
            let (id, _) = core::tree::cpu_nodes(host).find(|&(id, hart_id)| {
                core::node_enabled(host, id)
                    && super::capabilities::resolve_cpu_index(hart_id as usize) == Some(cpu)
            })?;
            Some((bytes, VectorIsa::from_cpu(host.node(id)?)))
        },
    )
}

fn plan_devices(
    config: &AxVMConfig,
    placements: &[(usize, Option<usize>, usize)],
) -> AxVmResult<RiscvVmPlan> {
    let profile = config
        .plic_profile()
        .ok_or_else(|| AxVmError::invalid_config("RISC-V machine profile has no PLIC"))?;
    // The boot vCPU's resolved affinity already intersects the enabled host
    // CPU set. Its guest-visible hart ID need not name a host CPU.
    let physical_target_cpu = placements
        .first()
        .and_then(|(_, affinity, _)| *affinity)
        .filter(|mask| *mask != 0)
        .map(|mask| mask.trailing_zeros() as usize)
        .ok_or_else(|| AxVmError::invalid_config("missing RISC-V boot vCPU placement"))?;
    if let Some(file) = config.virtual_aia
        && (placements.len() != 1
            || placements[0].1 != Some(1 << physical_target_cpu)
            || file.cpu != physical_target_cpu
            || !config.pass_through_irqs().is_empty()
            || !config.pass_through_addresses().is_empty())
    {
        return Err(AxVmError::invalid_config(
            "virtual AIA requires one pinned vCPU without passthrough",
        ));
    }
    if let Some(file) = config.virtual_aia
        && crate::percpu::cpu_imsic_banks(file.cpu) != Some(file.banks())
    {
        return ax_err!(
            Unsupported,
            "IMSIC guest file capacity does not match the target CPU"
        );
    }
    use ax_irq::riscv64_hv::GuestIrqUse;

    // Only an interrupt input with no guest access to physical I/O may
    // be borrowed again. Shutdown alone cannot establish DMA retirement.
    let usage = if config.pass_through_devices().is_empty()
        && config.pass_through_addresses().is_empty()
        && config.pass_through_ports().is_empty()
        && !config.uses_passthrough_address_space()
    {
        GuestIrqUse::InterruptOnly
    } else {
        GuestIrqUse::AssignedDevice
    };
    let length = if config.virtual_aia.is_some() {
        0x5000
    } else {
        profile.length
    };
    let controller_id = DeviceNodeId::new(if config.virtual_aia.is_some() {
        "aplic"
    } else {
        "plic"
    })?;
    let controller = DeviceNodeSpec::host_replacement(
        controller_id.clone(),
        irq::model(
            config.virtual_aia,
            config.id(),
            placements.len(),
            (profile.base, length),
            config.pass_through_irqs(),
            physical_target_cpu,
            usage,
        )?,
    )
    .with_firmware_binding(DeviceFirmwareBinding::FdtNode(profile.node_path.clone()));
    let replacement_ranges = std::vec![profile.base as u64..profile.base as u64 + length as u64,];
    let mut nodes = std::vec![controller];
    crate::configured::append_configured_devices(
        config,
        &mut nodes,
        &controller_id,
        axdevice_base::InterruptControllerId::new(0),
        None,
        None,
    )?;
    Ok(SimpleVmPlan::new(VmDevicePlan::with_pools_for_vm(
        config,
        nodes,
        &replacement_ranges,
        super::resource_pools::create(config)?,
    )?))
}

fn build_vcpu_setup_config(
    _config: &AxVMConfig,
    _memory_regions: &[crate::vm::VMMemoryRegion],
) -> AxVmResult<<super::AxvmRiscvVcpu as VmArchVcpuOps>::SetupConfig> {
    Ok(())
}

fn guest_page_table_levels(vcpu_mappings: &[(usize, Option<usize>, usize)]) -> AxVmResult<usize> {
    let levels = crate::architecture::minimum_recorded_target_cpu_capability(
        "RISC-V G-stage page-table levels",
        vcpu_mappings,
        |cpu_id| {
            crate::percpu::select_cpu_virtualization_capability(cpu_id, |levels, _, _| {
                levels as u64
            })
        },
    )
    .map_err(|error| {
        crate::architecture::unsupported_target_cpu_capability(
            "select RISC-V target CPU capability",
            error,
        )
    })? as usize;
    match levels {
        3 | 4 => Ok(levels),
        _ => ax_err!(Unsupported, "no supported RISC-V G-stage paging mode"),
    }
}

fn nested_paging_config(
    root_paddr: ax_memory_addr::PhysAddr,
    levels: usize,
) -> AxVmResult<NestedPagingConfig> {
    match levels {
        3 => Ok(NestedPagingConfig::new(root_paddr, 3, 41, 8)),
        4 => Ok(NestedPagingConfig::new(root_paddr, 4, 50, 9)),
        _ => ax_err!(InvalidInput, "unsupported RISC-V G-stage levels"),
    }
}

#[cfg(all(feature = "aia-runtime-test", not(feature = "host-test")))]
mod aia_tests;
