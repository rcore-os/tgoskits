//! Boot probe, endpoint publication and the final dispatch barrier.
use core::sync::atomic::{AtomicBool, Ordering};

use super::IrqError;
use crate::{arch::Plat, common::PlatOp};

static IRQ_READY: AtomicBool = AtomicBool::new(false);

pub(super) fn discover_controllers() -> Result<(), IrqError> {
    if rdrive::is_initialized() {
        finish_boot_irq_probe_stage(
            BootIrqProbeStage::Required("CLK/INTC/TIMER"),
            rdrive::probe_pre_kernel_until(rdrive::register::ProbePriority::TIMER, true),
        )?;
        finish_boot_irq_probe_stage(
            BootIrqProbeStage::Optional("MSI"),
            rdrive::probe_pre_kernel_until(rdrive::register::ProbePriority::MSI, false),
        )?;
    } else {
        warn!("rdrive is not initialized; skip boot IRQ probe");
    }
    Ok(())
}

pub(super) fn publish_endpoints(primary_cpu: usize) -> Result<(), IrqError> {
    if rdrive::is_initialized() && primary_cpu >= someboot::smp::cpu_count() {
        return Err(IrqError::InvalidCpu);
    }
    Plat::finalize_boot_irq_topology(primary_cpu)
}

// Readers must observe both the immutable boot topology and the successful
// primary interface initialization before any external IRQ can be dispatched.
pub(super) fn publish_runtime() {
    IRQ_READY.store(true, Ordering::Release);
}

pub(super) fn runtime_ready() -> bool {
    IRQ_READY.load(Ordering::Acquire)
}

/// Merge the instance-local routing plans without assigning empty CPU slots
/// to an arbitrary controller. Only the boot CPU is required to have a port.
#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) fn build_cpu_endpoints<T>(
    cpu_count: usize,
    primary_cpu: usize,
    bindings: impl IntoIterator<Item = (usize, T)>,
) -> Result<super::endpoint::CpuEndpoints<T>, IrqError> {
    use super::endpoint::{CpuEndpointBindError, CpuEndpointsBuilder};
    let mut builder = CpuEndpointsBuilder::new(cpu_count);
    for (cpu, endpoint) in bindings {
        builder.bind(cpu, endpoint).map_err(|error| match error {
            CpuEndpointBindError::AlreadyBound { .. } => IrqError::Busy,
            CpuEndpointBindError::CpuOutOfRange { .. } => IrqError::InvalidCpu,
        })?;
    }
    if !builder.is_bound(primary_cpu) {
        warn!("no external interrupt endpoint for boot CPU {primary_cpu}");
        return Err(IrqError::Controller);
    }
    Ok(builder.freeze())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BootIrqProbeStage {
    Required(&'static str),
    Optional(&'static str),
}

fn finish_boot_irq_probe_stage(
    stage: BootIrqProbeStage,
    result: Result<(), rdrive::ProbeError>,
) -> Result<(), IrqError> {
    let Err(err) = result else {
        return Ok(());
    };

    match stage {
        BootIrqProbeStage::Required(name) => {
            warn!("failed to run required boot IRQ {name} probes: {err:?}");
            Err(IrqError::Controller)
        }
        BootIrqProbeStage::Optional(name) => {
            warn!("optional boot IRQ {name} probes failed; continuing without them: {err:?}");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_plic_plans_preserve_source_identity_and_reject_ambiguous_entry() {
        use crate::{
            irq::{HwIrq, IrqDomainId, IrqId},
            irq_routing::plan_plic_contexts,
        };
        let left = plan_plic_contexts([(1, 11), (1, 9)], 4, |_| Ok(Some(0))).unwrap();
        let right = plan_plic_contexts([(2, 9)], 4, |_| Ok(Some(2))).unwrap();
        let bindings = || {
            [left.contexts(), right.contexts()]
                .into_iter()
                .enumerate()
                .flat_map(|(instance, contexts)| {
                    contexts.iter().map(move |(cpu, context)| {
                        let id = IrqId::new(IrqDomainId(2 + instance as u16), HwIrq(10));
                        (cpu, (id, context.ordinal()))
                    })
                })
        };
        let ports = build_cpu_endpoints(4, 2, bindings()).unwrap();
        assert_ne!(ports.get(0).unwrap().0, ports.get(2).unwrap().0);
        assert_eq!(ports.get(0).unwrap().1, 1);
        assert_eq!(ports.get(2).unwrap().1, 0);
        assert!(ports.get(1).is_none());
        assert_eq!(
            build_cpu_endpoints(4, 1, bindings()),
            Err(IrqError::Controller)
        );
        assert_eq!(
            build_cpu_endpoints(4, 2, bindings().chain(bindings())),
            Err(IrqError::Busy)
        );
        assert_eq!(
            build_cpu_endpoints(2, 0, bindings()),
            Err(IrqError::InvalidCpu)
        );
    }

    #[test]
    fn boot_irq_optional_msi_probe_failure_is_nonfatal() {
        let result = finish_boot_irq_probe_stage(
            BootIrqProbeStage::Optional("MSI"),
            Err(rdrive::ProbeError::OnProbe(
                rdrive::probe::OnProbeError::Unsupported("missing MSI controller"),
            )),
        );

        assert_eq!(result, Ok(()));
    }
}
