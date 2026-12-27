//! Hardware interrupt controller interface.

pub use irq_framework::{
    AcpiGsiController, AcpiGsiRoute, AcpiIrqPolarity, AcpiIrqTrigger, CpuId, CpuMask, HwIrq,
    IrqAffinity, IrqDomainId, IrqError, IrqId, IrqLineState, IrqOrigin, IrqSource, IrqTrigger,
    TrapVector,
};
/// Full electrical trigger semantics of a physical interrupt controller.
pub use rdif_intc::Trigger as ControllerIrqTrigger;
use trait_ffi::def_extern_trait;

#[cfg(target_arch = "loongarch64")]
pub mod loongarch64_hv;
#[cfg(target_arch = "loongarch64")]
pub use loongarch64_hv::LoongArchHvIrqIf;
#[cfg(target_arch = "riscv64")]
pub mod riscv64_hv;
#[cfg(target_arch = "riscv64")]
pub use riscv64_hv::RiscvHvIrqIf;

/// Compatibility IRQ domain used while non-domainized platforms migrate.
pub const LEGACY_IRQ_DOMAIN: IrqDomainId = IrqDomainId(0);

/// CPU-local interrupt domain for architecture trap causes such as timers/IPIs.
pub const CPU_LOCAL_IRQ_DOMAIN: IrqDomainId = IrqDomainId(u16::MAX);

/// x86 local APIC interrupt domain.
pub const X86_LAPIC_DOMAIN: IrqDomainId = IrqDomainId(1);

// External controller domains are assigned when the controller is registered.

/// Target specification for one inter-processor interrupt (IPI) delivery.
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

/// IRQ management interface.
#[def_extern_trait(gen_caller, mod_path = "irq")]
pub trait IrqIf {
    /// Prepares CPU-local runtime state before the common IRQ handler touches
    /// per-CPU runtime data.
    fn prepare(vector: TrapVector);

    /// Initializes boot-time IRQ controller domains before runtime IRQ handlers
    /// are registered.
    fn init_boot_irqs(cpu_id: usize) -> Result<(), IrqError>;

    /// Initializes early IRQ state for a secondary CPU.
    #[cfg(feature = "smp")]
    fn init_secondary_boot_irqs(cpu_id: usize) -> Result<(), IrqError>;

    /// Enables or disables the given IRQ.
    fn set_enable(irq: IrqId, enabled: bool) -> Result<(), IrqError>;

    /// Configures the trigger mode of the given IRQ.
    fn set_trigger(irq: IrqId, trigger: IrqTrigger) -> Result<(), IrqError>;

    /// Reads the logical CPUs addressable by this controller without routing.
    fn reachable_cpus(irq: IrqId) -> Result<CpuMask, IrqError>;

    /// Reads a recoverable global state under controller serialization.
    fn global_state(irq: IrqId) -> Result<IrqLineState, IrqError>;

    /// Fences a masked global IRQ on one receiver, including requests
    /// still held in its local APIC when the synchronization IPI arrives.
    #[cfg(target_arch = "x86_64")]
    fn synchronize_entry(irq: IrqId, cpu: CpuId) -> Result<(), IrqError>;

    /// Routes a global IRQ to a fixed CPU when supported.
    fn set_affinity(irq: IrqId, affinity: IrqAffinity) -> Result<(), IrqError>;

    /// Handles the IRQ.
    ///
    /// It is called by the common interrupt handler. Platform implementations
    /// should claim/ack the controller interrupt, dispatch the real IRQ through
    /// `ax_irq::dispatch_irq`, and perform the matching EOI/complete operation. IPI
    /// actions must instead be entered through `ax_irq::dispatch_ipi_irq_on` so the
    /// architecture-specific acknowledgement precedes logical IPI draining.
    ///
    /// Returns the "real" IRQ number. On some platforms, this may differ from
    /// the input `irq` number, for example on AArch64 the input `irq` is
    /// ignored and the real IRQ number is obtained from the GIC. Returns
    /// `None` if the IRQ is spurious.
    fn handle(vector: TrapVector, origin: IrqOrigin) -> Option<IrqId>;

    /// Sends an inter-processor interrupt (IPI) to one target CPU.
    ///
    /// The platform backend must order earlier Normal-memory publications on
    /// the calling CPU before the target can observe the interrupt.
    fn send_ipi(irq_num: IrqId, target: IpiTarget) -> Result<(), IrqError>;

    /// Returns the platform IRQ id used for runtime IPIs.
    fn ipi_irq() -> IrqId;

    /// Resolves a firmware/controller interrupt source to a framework IRQ id.
    fn resolve_source(source: IrqSource) -> Result<IrqId, IrqError>;

    /// Resolves a hardware interrupt to its dispatch identity. Platforms may
    /// also resolve routed sources here. Use [`validate_percpu`] for admission.
    ///
    /// Local identity lookups must be bounded and must not allocate or lock
    /// the global device registry or controller. On AArch64, an accepted
    /// INTID in 0..32 resolves directly in the physical GIC domain, even
    /// when a routed ITS leaf has the same number.
    fn resolve_percpu(hwirq: HwIrq) -> Result<IrqId, IrqError>;
}

/// Checks that an IRQ can be controlled and dispatched on its receiving CPU.
///
/// Returns [`IrqError::InvalidIrq`] for non-local sources and propagates
/// [`IrqError::Unsupported`] when the platform cannot establish the identity.
pub fn validate_percpu(irq: IrqId) -> Result<(), IrqError> {
    let local = cfg_select! {
        target_arch = "aarch64" => {
            // Only direct GIC SGIs and PPIs are local. An ITS leaf can have
            // the same number, but its controller is not the physical GIC.
            irq.hwirq.0 < 32 && resolve_percpu(irq.hwirq)? == irq
        }
        target_arch = "x86_64" => {
            irq.domain == CPU_LOCAL_IRQ_DOMAIN || irq.domain == X86_LAPIC_DOMAIN
        }
        target_arch = "riscv64" => resolve_percpu(irq.hwirq)? == irq,
        _ => irq.domain == CPU_LOCAL_IRQ_DOMAIN,
    };
    if local {
        Ok(())
    } else {
        Err(IrqError::InvalidIrq)
    }
}
