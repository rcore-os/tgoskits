//! AArch64 VM resource creation and initialization.

use std::{sync::Arc, vec::Vec};

use axvm_types::NestedPagingConfig;

use super::{Aarch64Arch, Aarch64VgicRuntimeKey, Aarch64VmPlan, npt};
use crate::{
    AxVmError, AxVmResult,
    arch::aarch64::policy::{ArmTimerVmConfig, ArmVcpuCreateConfig, ArmVcpuSetupConfig},
    ax_err,
    config::AxVMConfig,
    machine::GuestTimerProfile,
    vm::{
        AxVM, AxVMResources,
        prepare::{PreparedVm, devices::PreparedDevices, vcpus::PreparedVcpus},
    },
};

impl Aarch64Arch {
    pub(crate) fn create_vm_resources(
        config: &mut AxVMConfig,
        _fw_cfg_payload: Arc<axdevice::FwCfgPayloadSlot>,
    ) -> AxVmResult<AxVMResources> {
        let device_plan = Aarch64VmPlan::new(config)?;
        let placements = config.phys_cpu_ls.get_vcpu_affinities_pcpu_ids();
        let levels = guest_page_table_levels(&placements)?;
        let page_table = npt::NestedPageTable::new(levels)?;
        AxVMResources::from_page_table(page_table, device_plan, |root_paddr| {
            nested_paging_config(root_paddr, levels, &placements)
        })
    }

    pub(crate) fn init_vm(vm: &mut AxVM) -> AxVmResult {
        let vm_id = vm.id();
        let ports = vm.device_access_ports();
        vm.prepare_resources_with(|resources, config| {
            let vcpu_mappings = config.phys_cpu_ls.get_vcpu_affinities_pcpu_ids();
            let placements = resources.vcpu_placements(config);
            let timer_profile = config.timer_profile().cloned().ok_or_else(|| {
                AxVmError::invalid_config("AArch64 machine profile has no architectural timer")
            })?;
            let timer_config = timer_vm_config(&timer_profile, &vcpu_mappings)?;
            let host_irq_config = super::gic::host_irq_config()
                .map_err(|error| AxVmError::interrupt("discover host IRQ CPU interface", error))?;
            let direct_timer_cpus = direct_timer_placement(
                config.phys_cpu_ls.direct_timer_vcpus(),
                &placements,
                host_irq_config,
            )?;
            let dtb_addr = config.image_config().dtb_load_gpa.unwrap_or_default();
            let mut vcpus = PreparedVcpus::create(vm_id, &placements, |placement| {
                Ok(ArmVcpuCreateConfig {
                    mpidr_el1: placement.phys_cpu_id as _,
                    dtb_addr: dtb_addr.as_usize(),
                })
            })?;
            let devices = PreparedDevices::build_planned(resources, ports)?;
            let vgic_runtime = devices
                .devices()
                .services()
                .require::<Aarch64VgicRuntimeKey>()?;
            for vcpu in &mut vcpus {
                let binding = vgic_runtime
                    .attach_vcpu(vcpu.id(), &timer_profile)
                    .map_err(|error| {
                        crate::AxVmError::interrupt("attach vCPU to virtual GIC", error)
                    })?;
                let direct_timer_cpu = direct_timer_cpus[vcpu.id()];
                vcpu.with_backend(|backend| {
                    backend.attach_vgic(vgic_runtime.native().clone(), binding, timer_config)?;
                    backend.set_direct_timer_cpu(direct_timer_cpu);
                    Ok::<_, AxVmError>(())
                })?;
            }

            resources.prepare_guest_address_space(
                vm_id,
                config,
                &[],
                &devices
                    .devices()
                    .direct_mappings()
                    .iter()
                    .map(|(_, mapping)| *mapping)
                    .collect::<std::vec::Vec<_>>(),
            )?;
            vcpus.setup(resources, config, move |_config, _memory_regions| {
                Ok(ArmVcpuSetupConfig::new(timer_config, host_irq_config))
            })?;

            let interrupt_controller: Arc<dyn axdevice_base::VirtualInterruptController> =
                vgic_runtime.clone();
            Ok(PreparedVm::new(vcpus, devices, interrupt_controller))
        })
    }
}

fn direct_timer_placement(
    vcpus: &[usize],
    placements: &[crate::vm::prepare::vcpus::VcpuPlacement],
    host_irq: ax_cpu::virtualization::HostIrqConfig,
) -> AxVmResult<Vec<Option<usize>>> {
    let mut cpus = std::vec![None; placements.len()];
    if !vcpus.is_empty() && host_irq != ax_cpu::virtualization::HostIrqConfig::gicv3() {
        return Err(AxVmError::invalid_config(
            "direct_timer_vcpus requires GICv3",
        ));
    }
    for &id in vcpus {
        let Some(placement) = placements.get(id).filter(|placement| placement.id == id) else {
            return Err(AxVmError::invalid_config(std::format!(
                "direct_timer_vcpus names nonexistent vCPU {id}"
            )));
        };
        let mask = placement
            .phys_cpu_set
            .filter(|mask| mask.is_power_of_two())
            .ok_or_else(|| {
                AxVmError::invalid_config(std::format!(
                    "direct timer vCPU {id} requires single-CPU affinity"
                ))
            })?;
        if placements.iter().any(|other| {
            other.id != id
                && other
                    .phys_cpu_set
                    .is_none_or(|affinity| affinity & mask != 0)
        }) {
            return Err(AxVmError::invalid_config(std::format!(
                "direct timer vCPU {id} shares its host CPU with another vCPU of the VM"
            )));
        }
        cpus[id] = Some(mask.trailing_zeros() as usize);
    }
    Ok(cpus)
}

fn guest_page_table_levels(vcpu_mappings: &[(usize, Option<usize>, usize)]) -> AxVmResult<usize> {
    let selected = crate::architecture::minimum_recorded_target_cpu_capability(
        "AArch64 stage-2 page-table levels",
        vcpu_mappings,
        |cpu_id| {
            crate::percpu::select_cpu_virtualization_capability(cpu_id, |levels, _, _| {
                levels as u64
            })
        },
    )
    .map_err(|error| {
        crate::architecture::unsupported_target_cpu_capability(
            "select AArch64 target CPU capability",
            error,
        )
    })? as usize;
    match selected {
        0 => ax_err!(
            Unsupported,
            "AArch64 nested paging is not enabled on target CPU"
        ),
        3 | 4 => Ok(selected),
        _ => ax_err!(Unsupported, "unsupported AArch64 stage-2 page-table levels"),
    }
}

fn nested_paging_config(
    root_paddr: ax_memory_addr::PhysAddr,
    levels: usize,
    vcpu_mappings: &[(usize, Option<usize>, usize)],
) -> AxVmResult<NestedPagingConfig> {
    let pa_bits = crate::architecture::minimum_recorded_target_cpu_capability(
        "AArch64 physical-address width",
        vcpu_mappings,
        |cpu_id| {
            crate::percpu::select_cpu_virtualization_capability(cpu_id, |_, pa_bits, _| {
                pa_bits as u64
            })
        },
    )
    .map_err(|error| {
        crate::architecture::unsupported_target_cpu_capability(
            "select AArch64 target CPU capability",
            error,
        )
    })? as usize;

    let gpa_bits = match levels {
        3 => 39,
        4 => 48,
        _ => return ax_err!(InvalidInput, "unsupported AArch64 stage-2 levels"),
    };
    Ok(NestedPagingConfig::new(
        root_paddr, levels, gpa_bits, pa_bits,
    ))
}

fn timer_vm_config(
    profile: &GuestTimerProfile,
    vcpu_mappings: &[(usize, Option<usize>, usize)],
) -> AxVmResult<ArmTimerVmConfig> {
    let target_frequencies = crate::architecture::capabilities::recorded_target_cpu_capabilities(
        "AArch64 architectural counter frequency",
        vcpu_mappings,
        |cpu_id| {
            crate::percpu::select_cpu_virtualization_capability(cpu_id, |_, _, frequency| frequency)
                .flatten()
        },
    )
    .map_err(|error| {
        crate::architecture::unsupported_target_cpu_capability(
            "select AArch64 target CPU capability",
            error,
        )
    })?;
    let frequency_values = target_frequencies
        .iter()
        .map(|(_, frequency)| *frequency)
        .collect::<Vec<_>>();
    let hardware_frequency =
        ArmTimerVmConfig::uniform_frequency(&frequency_values).map_err(|_| {
            AxVmError::unsupported(
                "configure AArch64 architectural timers",
                std::format!(
                    "target CPUs report different counter frequencies: {target_frequencies:?}"
                ),
            )
        })?;
    let guest_frequency = profile
        .clock_frequency_hz
        .map(u64::from)
        .unwrap_or(hardware_frequency);
    ArmTimerVmConfig::new(guest_frequency, super::vtimer::physical_counter(), 0).map_err(|error| {
        AxVmError::unsupported(
            "configure AArch64 architectural timers",
            std::format!("{error:?}"),
        )
    })
}
