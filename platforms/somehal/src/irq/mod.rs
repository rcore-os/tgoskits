use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use ax_sync::{RawSpinLock, RawSpinLockIrqSaveGuard};
pub use rdif_intc;
pub type ControllerIrqId = irq_framework::IrqId;
pub use irq_framework::{
    AcpiGsiController, AcpiGsiRoute, AcpiIrqPolarity, AcpiIrqTrigger, CpuId, HwIrq, IrqAffinity,
    IrqDomainId, IrqError, IrqId, IrqSource, IrqTrigger,
};
use rdrive::DeviceId;

use crate::{arch::Plat, common::PlatOp};

mod domain;
#[cfg(any(test, target_arch = "riscv64", target_arch = "aarch64"))]
pub(crate) mod endpoint;

pub(crate) use domain::with_intc_by_domain;
#[cfg(axtest)]
pub use domain::with_irq_domains_locked_for_test;
pub use domain::{
    CPU_LOCAL_IRQ_DOMAIN, IrqDomain, IrqDomainInstanceKey, IrqDomainKind, IrqDomainLookupError,
    X86_LAPIC_DOMAIN, domain_by_id, domain_is_kind, domains_by_kind, domains_by_owner,
    intc_by_domain, register_child, register_root, unique_domain,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct IrqRoute {
    parent: IrqId,
    leaf: IrqId,
}

/// Global IRQ routes are resolved from hard-IRQ context.
///
/// Keep the IRQ-save policy at the field boundary so a future read-side call
/// cannot accidentally reintroduce local interrupt re-entry while the route
/// registry is locked.
struct IrqRouteLock(RawSpinLock<Vec<IrqRoute>>);

impl IrqRouteLock {
    const fn new() -> Self {
        Self(RawSpinLock::new(Vec::new()))
    }

    fn lock(&self) -> RawSpinLockIrqSaveGuard<'_, Vec<IrqRoute>> {
        self.0.lock_irqsave()
    }
}

static IRQ_ROUTES: IrqRouteLock = IrqRouteLock::new();
const ROUTED_PARENT_DOMAIN_WORDS: usize = (u16::MAX as usize + 1) / usize::BITS as usize;
static ROUTED_PARENT_DOMAINS: [AtomicUsize; ROUTED_PARENT_DOMAIN_WORDS] =
    [const { AtomicUsize::new(0) }; ROUTED_PARENT_DOMAIN_WORDS];

fn routed_parent_domain_slot(domain: IrqDomainId) -> (&'static AtomicUsize, usize) {
    let domain = usize::from(domain.0);
    (
        &ROUTED_PARENT_DOMAINS[domain / usize::BITS as usize],
        1usize << (domain % usize::BITS as usize),
    )
}

fn domain_has_irq_routes(domain: IrqDomainId) -> bool {
    let (word, mask) = routed_parent_domain_slot(domain);
    word.load(Ordering::Acquire) & mask != 0
}

fn publish_routed_parent_domain(domain: IrqDomainId) {
    let (word, mask) = routed_parent_domain_slot(domain);
    word.fetch_or(mask, Ordering::Release);
}

fn withdraw_routed_parent_domain(domain: IrqDomainId) {
    let (word, mask) = routed_parent_domain_slot(domain);
    word.fetch_and(!mask, Ordering::Release);
}

fn irq_routes() -> RawSpinLockIrqSaveGuard<'static, Vec<IrqRoute>> {
    IRQ_ROUTES.lock()
}

pub fn set_controller_irq_enabled(irq: IrqId, enabled: bool) -> Result<(), IrqError> {
    with_intc_by_domain(irq.domain, |intc| intc.set_enabled(irq, enabled))
}

/// Routes one controller-owned IRQ through its registered controller capability.
///
/// Controllers whose target encoding depends on platform CPU identity tables
/// report `Unsupported` here; the platform adapter performs that routing in its
/// architecture backend instead of downcasting inside a shared helper.
pub fn set_controller_irq_affinity(irq: IrqId, affinity: IrqAffinity) -> Result<(), IrqError> {
    with_intc_by_domain(irq.domain, |intc| intc.set_affinity(irq, affinity))
}

/// Validates one controller-owned IRQ without accessing registers.
pub fn validate_controller_irq(irq: IrqId) -> Result<(), IrqError> {
    with_intc_by_domain(irq.domain, |intc| intc.validate_irq(irq))
}

#[must_use = "dropping ActiveIrq completes the interrupt in the interrupt controller"]
pub struct ActiveIrq {
    inner: <Plat as PlatOp>::ActiveIrq,
}

impl ActiveIrq {
    pub fn id(&self) -> IrqId {
        resolve_irq_route(Plat::active_irq_id(&self.inner))
    }

    /// Returns whether the claimed interrupt originates from a host controller
    /// whose lines the active hypervisor backend may forward to a guest.
    ///
    /// The answer comes from the claim transaction itself; it never queries the
    /// domain registry from the hard-IRQ path.
    pub fn is_guest_forwardable(&self) -> bool {
        Plat::active_irq_is_guest_forwardable(&self.inner)
    }

    /// Acknowledges the controller state that must be cleared before an IPI
    /// handler may make its logical delivery edge reusable.
    ///
    /// The remaining controller completion, if any, is still owned by this
    /// token and is performed when it is dropped.
    pub fn acknowledge_ipi(&mut self) {
        debug_assert_eq!(self.id(), ipi_irq());
        Plat::acknowledge_ipi(&mut self.inner);
    }

    /// Detaches the real RISC-V PLIC transaction from this trap acknowledgement.
    ///
    /// The returned value owns the hardware completion: it keeps the claimed
    /// domain, source and original PLIC context, may move to another CPU, and
    /// completes through the frozen register port when it is dropped. It is
    /// deliberately not `Copy`, `Clone` or splittable into a bare
    /// `(context, source)` pair, so a claim always has exactly one owner.
    #[cfg(target_arch = "riscv64")]
    pub fn defer_riscv_plic_completion(&mut self) -> Option<RiscvPlicClaim> {
        crate::arch::take_plic_claim(&mut self.inner).map(RiscvPlicClaim::new)
    }
}

/// A detached RISC-V PLIC claim whose completion may run on another CPU.
///
/// The type is opaque on purpose. Consumers can read the host IRQ identity,
/// move the value into a pre-registered slot, or drop it to complete the
/// original claim; they cannot rewrite the context/source identity.
#[cfg(target_arch = "riscv64")]
pub struct RiscvPlicClaim {
    inner: crate::arch::PlicClaimGuard,
}

#[cfg(target_arch = "riscv64")]
impl RiscvPlicClaim {
    pub(crate) const fn new(inner: crate::arch::PlicClaimGuard) -> Self {
        Self { inner }
    }

    /// Returns the complete host IRQ identity of the claimed transaction.
    pub fn id(&self) -> IrqId {
        self.inner.id()
    }

    /// Attempts the hardware completion while keeping the claim recoverable.
    ///
    /// On failure the original claim is returned so a fixed platform slot can
    /// retain it for a retry. Dropping the returned claim performs one
    /// best-effort completion through the claim's own drop path.
    pub fn complete(self) -> Result<(), Self> {
        match self.inner.try_complete() {
            Ok(()) => Ok(()),
            Err(inner) => Err(Self { inner }),
        }
    }
}

pub fn map_irq_route(parent: IrqId, leaf: IrqId) -> Result<(), IrqError> {
    if parent == leaf {
        return Err(IrqError::InvalidIrq);
    }

    let domains = domain::irq_domains();
    if !domains
        .domains
        .iter()
        .any(|record| record.domain.id == parent.domain)
        || !domain_has_strict_ancestor(&domains.domains, leaf.domain, parent.domain)
    {
        return Err(IrqError::InvalidIrq);
    }
    drop(domains);

    let mut routes = irq_routes();
    if let Some(route) = routes.iter().find(|route| route.parent == parent) {
        return if route.leaf == leaf {
            Ok(())
        } else {
            Err(IrqError::Busy)
        };
    }
    if routes.iter().any(|route| route.leaf == leaf) {
        return Err(IrqError::Busy);
    }
    routes.push(IrqRoute { parent, leaf });
    publish_routed_parent_domain(parent.domain);
    Ok(())
}

fn domain_has_strict_ancestor(
    domains: &[domain::IrqDomainRecord],
    child: IrqDomainId,
    ancestor: IrqDomainId,
) -> bool {
    let mut next = domains
        .iter()
        .find(|record| record.domain.id == child)
        .and_then(|record| record.domain.parent);
    for _ in 0..domains.len() {
        let Some(id) = next else {
            return false;
        };
        if id == ancestor {
            return true;
        }
        next = domains
            .iter()
            .find(|record| record.domain.id == id)
            .and_then(|record| record.domain.parent);
    }
    false
}

pub fn unmap_irq_route(parent: IrqId, leaf: IrqId) -> Result<(), IrqError> {
    let mut routes = irq_routes();
    let Some(index) = routes
        .iter()
        .position(|route| route.parent == parent && route.leaf == leaf)
    else {
        return Err(IrqError::InvalidIrq);
    };
    routes.swap_remove(index);
    if routes
        .iter()
        .all(|route| route.parent.domain != parent.domain)
    {
        withdraw_routed_parent_domain(parent.domain);
    }
    Ok(())
}

/// Resolves a controller IRQ claimed in hard-IRQ context to its leaf IRQ.
///
/// Route mutation is a control-plane operation performed while the source is
/// masked or before it is enabled. The interrupt path only reads the stable
/// mapping and never performs rdrive lookup, allocation, or free.
pub fn resolve_irq_route(parent: IrqId) -> IrqId {
    if !domain_has_irq_routes(parent.domain) {
        return parent;
    }
    irq_routes()
        .iter()
        .find(|route| route.parent == parent)
        .map_or(parent, |route| route.leaf)
}

pub fn parent_irq_for_leaf(leaf: IrqId) -> Option<IrqId> {
    irq_routes()
        .iter()
        .find(|route| route.leaf == leaf)
        .map(|route| route.parent)
}

/// Target specification for one inter-processor interrupt delivery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IpiTarget {
    /// Send to the current CPU.
    Current,
    /// Send to a specific CPU.
    Cpu(CpuId),
}

fn setup_irq_by_fdt(irq_parent: DeviceId, irq_cell: &[u32]) -> Result<IrqId, IrqError> {
    let mut intc = rdrive::get::<rdif_intc::Intc>(irq_parent)
        .map_err(|_| IrqError::Unsupported)?
        .lock()
        .map_err(|_| IrqError::Controller)?;
    debug!("Setting up IRQ {:?}", irq_cell);
    let translation = intc.translate_fdt(irq_cell)?;
    intc.configure(&translation)?;
    Ok(translation.id)
}

#[cfg(target_arch = "aarch64")]
pub fn irq_setup_by_fdt(irq_parent: DeviceId, irq_cell: &[u32]) -> Result<IrqId, IrqError> {
    setup_irq_by_fdt(irq_parent, irq_cell)
}

#[cfg(target_arch = "riscv64")]
pub fn irq_setup_by_fdt(irq_parent: DeviceId, irq_cell: &[u32]) -> Result<IrqId, IrqError> {
    setup_irq_by_fdt(irq_parent, irq_cell)
}

#[cfg(target_arch = "loongarch64")]
pub fn irq_setup_by_fdt(irq_parent: DeviceId, irq_cell: &[u32]) -> Result<IrqId, IrqError> {
    setup_irq_by_fdt(irq_parent, irq_cell)
}

#[cfg(not(any(
    target_arch = "aarch64",
    target_arch = "riscv64",
    target_arch = "loongarch64"
)))]
pub fn irq_setup_by_fdt(irq_parent: DeviceId, irq_cell: &[u32]) -> Result<IrqId, IrqError> {
    setup_irq_by_fdt(irq_parent, irq_cell)
}

pub fn irq_set_enable(irq: IrqId, enable: bool) -> Result<(), IrqError> {
    debug!("Setting IRQ {:?} enable to {}", irq, enable);
    Plat::irq_set_enable(parent_irq_for_leaf(irq).unwrap_or(irq), enable)
}

pub fn irq_set_affinity(irq: IrqId, affinity: IrqAffinity) -> Result<(), IrqError> {
    Plat::irq_set_affinity(parent_irq_for_leaf(irq).unwrap_or(irq), affinity)
}

pub fn send_ipi(irq: IrqId, target: IpiTarget) -> Result<(), IrqError> {
    Plat::send_ipi(irq, target)
}

pub fn ipi_irq() -> IrqId {
    Plat::ipi_irq()
}

pub fn systick_irq() -> IrqId {
    Plat::systick_irq()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CpuBootRole {
    Primary,
    Secondary,
}

pub fn init_boot_irqs(cpu_id: usize) -> Result<(), IrqError> {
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

    // Seal static root registration and publish the frozen boot topology
    // before any CPU-local interrupt source is enabled.
    domain::finalize_boot_domains();
    Plat::finalize_boot_irq_topology(cpu_id)?;
    Plat::init_boot_irq_cpu(cpu_id, CpuBootRole::Primary)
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

pub fn init_secondary_boot_irqs(cpu_id: usize) -> Result<(), IrqError> {
    Plat::init_secondary_boot_irqs(cpu_id)
}

#[cfg(target_arch = "aarch64")]
pub fn aarch64_gic_irq_id(hwirq: HwIrq) -> IrqId {
    crate::arch::gic_irq_id(hwirq)
}

#[cfg(target_arch = "aarch64")]
pub fn aarch64_gic_irq_id_checked(hwirq: HwIrq) -> Result<IrqId, IrqError> {
    crate::arch::gic_irq_id_checked(hwirq)
}

pub fn begin_irq(raw: usize) -> Option<ActiveIrq> {
    Plat::begin_irq(raw).map(|inner| ActiveIrq { inner })
}

pub fn resolve_irq_source(source: IrqSource) -> Result<IrqId, IrqError> {
    Plat::resolve_irq_source(source)
}

pub fn send_ipi_to_cpu(cpu_id: usize) -> Result<(), IrqError> {
    Plat::send_ipi_to_cpu(cpu_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::irq::domain::TEST_LOCK;

    fn reset_domains() {
        domain::reset_for_test();
        irq_routes().clear();
    }

    #[test]
    fn irq_routes_resolve_parent_lpi_to_leaf_irq_and_can_be_removed() {
        let _guard = TEST_LOCK.lock();
        reset_domains();

        let parent_domain =
            register_root(DeviceId::new(), IrqDomainKind::AArch64Gic, None).unwrap();
        let leaf_domain =
            register_child(DeviceId::new(), parent_domain, IrqDomainKind::PciMsix, None).unwrap();
        let parent_irq = IrqId::new(parent_domain, HwIrq(8192));
        let leaf_irq = IrqId::new(leaf_domain, HwIrq(0));

        assert_eq!(resolve_irq_route(parent_irq), parent_irq);
        map_irq_route(parent_irq, leaf_irq).unwrap();
        assert_eq!(resolve_irq_route(parent_irq), leaf_irq);
        assert_eq!(parent_irq_for_leaf(leaf_irq), Some(parent_irq));
        assert_eq!(map_irq_route(parent_irq, leaf_irq), Ok(()));
        assert_eq!(
            map_irq_route(parent_irq, IrqId::new(leaf_domain, HwIrq(1))),
            Err(IrqError::Busy)
        );

        assert_eq!(unmap_irq_route(parent_irq, leaf_irq), Ok(()));
        assert_eq!(resolve_irq_route(parent_irq), parent_irq);
        assert_eq!(parent_irq_for_leaf(leaf_irq), None);
        assert_eq!(
            unmap_irq_route(parent_irq, leaf_irq),
            Err(IrqError::InvalidIrq)
        );
    }

    #[test]
    fn irq_route_access_requires_irq_save_guard() {
        let _guard = IRQ_ROUTES.lock();
        assert_eq!(
            crate::host_sync::last_acquire_context(),
            Some(ax_sync::interface::CONTEXT_PREEMPT_IRQSAVE),
        );
    }

    #[test]
    fn irq_route_rejects_leaf_outside_parent_domain_chain() {
        let _guard = TEST_LOCK.lock();
        reset_domains();

        let gic_domain = register_root(DeviceId::new(), IrqDomainKind::AArch64Gic, None).unwrap();
        let plic_domain = register_root(DeviceId::new(), IrqDomainKind::RiscvPlic, None).unwrap();
        let leaf_domain =
            register_child(DeviceId::new(), plic_domain, IrqDomainKind::PciMsix, None).unwrap();

        assert_eq!(
            map_irq_route(
                IrqId::new(gic_domain, HwIrq(8192)),
                IrqId::new(leaf_domain, HwIrq(0))
            ),
            Err(IrqError::InvalidIrq)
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
