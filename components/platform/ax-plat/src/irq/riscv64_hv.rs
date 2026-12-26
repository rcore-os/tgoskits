//! RISC-V hypervisor physical-external-IRQ lifecycle extension.

use super::{ControllerIrqTrigger, IrqDomainId, IrqError, IrqId};

/// Fixed IRQ-safe ingress implemented by the hypervisor runtime.
///
/// The dynamic platform invokes this interface only after it has detached and
/// retained the matching host external IRQ completion. Implementations must perform no
/// allocation, VM lookup, ordinary-lock acquisition, or subscriber callback.
#[trait_ffi::def_extern_trait(gen_caller, mod_path = "irq::riscv64_hv")]
pub trait RiscvHvIrqSink {
    /// Publishes one claimed physical source to its pre-registered VM binding.
    fn publish_physical_external_claim(source: u32) -> bool;
}

/// Dynamic-platform operations for guest-owned physical external IRQ sources.
#[trait_ffi::def_extern_trait(gen_caller, mod_path = "irq::riscv64_hv")]
pub trait RiscvHvIrqIf {
    /// Resolves a host FDT controller phandle and source in the active
    /// supervisor external domain without configuring the hardware.
    fn resolve_guest_external_irq(controller: u32, source: u32) -> Result<IrqId, IrqError>;

    /// Routes and enables a batch after every VM binding is ready. Failure
    /// leaves all sources unchanged. APLIC requires a trigger for each source.
    fn activate_guest_external_sources(
        domain: IrqDomainId,
        sources: &[(u32, Option<ControllerIrqTrigger>)],
        target_cpu: usize,
    ) -> Result<(), IrqError>;

    /// Masks and retires a guest-owned source until platform reset.
    /// The device's DMA may still be active after this operation.
    fn deactivate_guest_external_source(domain: IrqDomainId, source: u32) -> Result<(), IrqError>;

    /// Completes the outstanding host claim for `source`, if one exists.
    fn complete_guest_external_source(source: u32) -> Result<(), IrqError>;
}
