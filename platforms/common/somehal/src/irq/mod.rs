//! Interrupt-domain, controller, routing, and IPI management.

pub use irq_framework::{
    AcpiGsiController, AcpiGsiRoute, AcpiIrqPolarity, AcpiIrqTrigger, CpuId, CpuMask, HwIrq,
    IrqAffinity, IrqDomainId, IrqError, IrqId, IrqLineState, IrqSource, IrqTrigger,
};
pub use rdif_intc;

use crate::{arch::Plat, common::PlatOp};

mod domain;
#[cfg(all(test, target_arch = "x86_64"))]
pub(crate) fn with_test_domains(f: impl FnOnce()) {
    let _guard = domain::TEST_LOCK.lock().unwrap();
    domain::reset_for_test();
    f();
    domain::reset_for_test();
}
#[cfg(any(test, target_arch = "riscv64", target_arch = "aarch64"))]
pub(crate) mod endpoint;
#[cfg(any(test, target_arch = "riscv64"))]
pub(crate) use topology::build_cpu_endpoints;

mod active;
mod control;
pub(crate) mod route;
mod topology;

pub use active::ActiveIrq;
#[cfg(target_arch = "riscv64")]
pub use active::RiscvPlicClaim;
pub(crate) use control::with_intc_by_domain;
pub use control::{
    global_state, intc_by_domain, irq_set_affinity, irq_set_enable, irq_setup_by_fdt,
    reachable_cpus, set_controller_irq_enabled, validate_controller_irq,
};
#[cfg(axtest)]
pub use domain::with_irq_domains_locked_for_test;
pub use domain::{
    CPU_LOCAL_IRQ_DOMAIN, IrqDomain, IrqDomainInstanceKey, IrqDomainKind, IrqDomainLookupError,
    X86_LAPIC_DOMAIN, domain_by_id, domain_is_kind, domains_by_kind, domains_by_owner,
    register_child, register_root, unique_domain,
};
pub use route::{parent_irq_for_leaf, resolve_irq_route};

/// Target specification for one inter-processor interrupt delivery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IpiTarget {
    /// Send to the current CPU.
    Current,
    /// Send to a specific CPU.
    Cpu(
        /// Logical identifier of the target CPU.
        CpuId,
    ),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
/// Boot role of the CPU whose interrupt state is being initialized.
pub enum CpuBootRole {
    /// The primary boot CPU.
    Primary,
    /// A secondary CPU released after the primary boot.
    Secondary,
}

/// Probes pre-kernel interrupt controllers and initializes boot IRQ state for
/// the primary CPU identified by logical index `cpu_id`.
///
/// If the device registry is not initialized, probes are skipped and only
/// architecture CPU state is initialized. Returns [`IrqError::Controller`] when
/// a required controller probe fails; optional MSI probe failures are ignored.
pub fn init_boot_irqs(cpu_id: usize) -> Result<(), IrqError> {
    topology::discover_controllers()?;
    domain::validate_hierarchy()?;
    topology::publish_endpoints(cpu_id)?;
    domain::finalize_boot_domains();
    Plat::init_boot_irq_cpu(cpu_id, CpuBootRole::Primary)?;
    topology::publish_runtime();
    Ok(())
}

/// Claims the currently pending interrupt for the calling CPU.
///
/// `raw` is the architecture trap vector or interrupt cause supplied by the
/// trap entry. Returns `None` for a spurious or unrecognized interrupt.
pub fn begin_irq(raw: usize) -> Option<ActiveIrq> {
    if !topology::runtime_ready() {
        return None;
    }
    ActiveIrq::begin(raw)
}

/// Initializes boot interrupt state for the secondary CPU at logical index
/// `cpu_id`.
pub fn init_secondary_boot_irqs(cpu_id: usize) -> Result<(), IrqError> {
    if !topology::runtime_ready() {
        return Err(IrqError::Controller);
    }
    Plat::init_boot_irq_cpu(cpu_id, CpuBootRole::Secondary)
}

/// Sends the inter-processor interrupt identified by `irq` to `target`.
pub fn send_ipi(irq: IrqId, target: IpiTarget) -> Result<(), IrqError> {
    Plat::send_ipi(irq, target)
}

/// Returns the framework IRQ identifier used for inter-processor interrupts.
pub fn ipi_irq() -> IrqId {
    Plat::ipi_irq()
}

/// Returns the framework IRQ identifier used by the system timer.
pub fn systick_irq() -> IrqId {
    Plat::systick_irq()
}
#[cfg(target_arch = "aarch64")]
/// Builds an IRQ identifier in the registered AArch64 GIC domain for `hwirq`.
///
/// Panics if no GIC domain has been registered.
pub fn aarch64_gic_irq_id(hwirq: HwIrq) -> IrqId {
    crate::arch::gic_irq_id(hwirq)
}

#[cfg(target_arch = "aarch64")]
/// Builds an IRQ identifier in the registered AArch64 GIC domain for `hwirq`.
///
/// Returns [`IrqError::Unsupported`] if no GIC domain has been registered.
pub fn aarch64_gic_irq_id_checked(hwirq: HwIrq) -> Result<IrqId, IrqError> {
    crate::arch::gic_irq_id_checked(hwirq)
}

/// Resolves a firmware or controller interrupt source to a framework IRQ
/// identifier in its owning domain.
pub fn resolve_irq_source(source: IrqSource) -> Result<IrqId, IrqError> {
    Plat::resolve_irq_source(source)
}

/// Sends the platform inter-processor interrupt to the logical CPU at
/// `cpu_id`.
pub fn send_ipi_to_cpu(cpu_id: usize) -> Result<(), IrqError> {
    Plat::send_ipi_to_cpu(cpu_id)
}
