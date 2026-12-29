//! Architecture-neutral vCPU collection construction and setup.

use std::{boxed::Box, vec::Vec};

use axvm_types::VmArchVcpuOps;

use super::super::{AxVMResources, VCpu};
use crate::{AxVmError, AxVmResult, config::PhysCpuList};

#[derive(Clone, Copy, Debug)]
pub(crate) enum VcpuPlacementRequest {
    Shared { affinity: usize },
    Exclusive { cpu: usize },
}

impl VcpuPlacementRequest {
    pub(crate) const fn affinity(self) -> usize {
        match self {
            Self::Shared { affinity } => affinity,
            Self::Exclusive { cpu } => 1 << cpu,
        }
    }

    pub(crate) const fn exclusive_cpu(self) -> Option<usize> {
        match self {
            Self::Shared { .. } => None,
            Self::Exclusive { cpu } => Some(cpu),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct VcpuPlacement {
    pub(crate) id: usize,
    pub(crate) placement: VcpuPlacementRequest,
    pub(crate) phys_cpu_id: usize,
}

pub(crate) struct PreparedVcpus {
    vcpus: Vec<VCpu>,
}

impl PreparedVcpus {
    pub(crate) fn create(
        vm_id: usize,
        placements: &[VcpuPlacement],
        mut build_config: impl FnMut(
            VcpuPlacement,
        ) -> AxVmResult<
            <crate::arch::current::ArchVCpu as VmArchVcpuOps>::CreateConfig,
        >,
    ) -> AxVmResult<Self> {
        debug!("id: {vm_id}, vCPU placements: {placements:#x?}");

        let mut vcpus = Vec::with_capacity(placements.len());
        for placement in placements.iter().copied() {
            trace!(
                "Creating VM[{vm_id}] vCPU[{}] for physical CPU {}",
                placement.id, placement.phys_cpu_id
            );
            let arch_config = build_config(placement)?;

            vcpus.push(VCpu::new(
                vm_id,
                placement.id,
                Some(placement.placement.affinity()),
                arch_config,
            )?);
        }

        Ok(Self { vcpus })
    }

    pub(crate) fn setup(
        &mut self,
        resources: &AxVMResources,
        config: &crate::config::AxVMConfig,
        mut build_config: impl FnMut(
            &crate::config::AxVMConfig,
            &[crate::vm::VMMemoryRegion],
        ) -> AxVmResult<
            <crate::arch::current::ArchVCpu as VmArchVcpuOps>::SetupConfig,
        >,
    ) -> AxVmResult {
        for vcpu in &mut self.vcpus {
            let entry = if vcpu.id() == 0 {
                config.bsp_entry()
            } else {
                config.ap_entry()
            };

            debug!("Setting up vCPU[{}] entry at {:#x}", vcpu.id(), entry);
            vcpu.setup(
                entry,
                resources.nested_paging,
                build_config(config, &resources.memory_regions)?,
            )?;
        }
        Ok(())
    }

    pub(crate) fn into_boxed_slice(self) -> Box<[VCpu]> {
        self.vcpus.into_boxed_slice()
    }
}

impl<'a> IntoIterator for &'a mut PreparedVcpus {
    type Item = &'a mut VCpu;
    type IntoIter = std::slice::IterMut<'a, VCpu>;

    fn into_iter(self) -> Self::IntoIter {
        self.vcpus.iter_mut()
    }
}

impl VcpuPlacement {
    pub(crate) fn plan(config: &PhysCpuList) -> AxVmResult<Vec<Self>> {
        use crate::host::task;
        let enabled = crate::percpu::enabled_cpu_mask();
        let shared = task::active_cpu_set()
            .map_err(|error| AxVmError::host("read shared CPU availability", error))?
            .iter()
            .filter(|cpu| cpu.as_usize() < usize::BITS as usize)
            .fold(0usize, |mask, cpu| mask | (1usize << cpu.as_usize()))
            & enabled;
        let pool = task::exclusive_cpu_pool()
            .map_err(|error| AxVmError::host("read host exclusive CPU pool", error))?
            as usize
            & enabled;
        let mappings = config.get_vcpu_affinities_pcpu_ids();
        let mut requested = std::vec![false; mappings.len()];
        for &id in config.exclusive_vcpus() {
            let selected = requested.get_mut(id).ok_or_else(|| {
                AxVmError::invalid_config(std::format!(
                    "exclusive_vcpus names nonexistent vCPU {id}"
                ))
            })?;
            if core::mem::replace(selected, true) {
                return Err(AxVmError::invalid_config(std::format!(
                    "vCPU {id} is selected twice"
                )));
            }
        }
        let mut assigned = 0usize;
        mappings
            .into_iter()
            .map(|(id, affinity, phys_cpu_id)| {
                let placement = if requested[id] {
                    let mask = affinity
                        .filter(|mask| mask.is_power_of_two() && mask & pool == *mask)
                        .ok_or_else(|| {
                            AxVmError::invalid_config(std::format!(
                                "exclusive vCPU {id} needs a single enabled CPU in the exclusive \
                                 pool"
                            ))
                        })?;
                    if assigned & mask != 0 {
                        return Err(AxVmError::invalid_config(
                            "multiple vCPUs request the same exclusive CPU",
                        ));
                    }
                    assigned |= mask;
                    VcpuPlacementRequest::Exclusive {
                        cpu: mask.trailing_zeros() as usize,
                    }
                } else {
                    let affinity = affinity.unwrap_or(shared);
                    if affinity == 0 || affinity & shared != affinity {
                        return Err(AxVmError::invalid_config(std::format!(
                            "shared vCPU {id} affinity must select enabled CPUs in the shared \
                             partition"
                        )));
                    }
                    VcpuPlacementRequest::Shared { affinity }
                };
                Ok(Self {
                    id,
                    placement,
                    phys_cpu_id,
                })
            })
            .collect()
    }

    pub(crate) fn mappings(placements: &[Self]) -> Vec<(usize, Option<usize>, usize)> {
        placements
            .iter()
            .map(|p| (p.id, Some(p.placement.affinity()), p.phys_cpu_id))
            .collect()
    }
}
