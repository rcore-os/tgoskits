//! Interrupt-domain, controller, routing, and IPI management.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU16, AtomicUsize, Ordering};

use ax_sync::{RawSpinLock, RawSpinLockIrqSaveGuard, RawSpinLockUnpinnedGuard};
pub use rdif_intc;
use rdif_intc::Intc;
/// Alias for the framework IRQ identifier passed to interrupt controllers.
pub type ControllerIrqId = irq_framework::IrqId;
pub use irq_framework::{
    AcpiGsiController, AcpiGsiRoute, AcpiIrqPolarity, AcpiIrqTrigger, CpuId, HwIrq, IrqDomainId,
    IrqError, IrqId, IrqSource, IrqTrigger,
};
use rdrive::{Device, DeviceId};

use crate::{arch::Plat, common::PlatOp};

/// CPU-local interrupt domain for architecture trap causes such as timers/IPIs.
pub const CPU_LOCAL_IRQ_DOMAIN: IrqDomainId = IrqDomainId(u16::MAX);

/// x86 local APIC interrupt domain.
pub const X86_LAPIC_DOMAIN: IrqDomainId = IrqDomainId(1);

/// x86 I/O APIC interrupt domain.
pub const X86_IOAPIC_DOMAIN: IrqDomainId = IrqDomainId(2);

/// AArch64 GIC interrupt domain.
pub const AARCH64_GIC_DOMAIN: IrqDomainId = IrqDomainId(3);

/// RISC-V PLIC interrupt domain.
pub const RISCV_PLIC_DOMAIN: IrqDomainId = IrqDomainId(4);

/// LoongArch EIOINTC interrupt domain.
pub const LOONGARCH_EIOINTC_DOMAIN: IrqDomainId = IrqDomainId(5);

/// LoongArch PCH-PIC interrupt domain.
pub const LOONGARCH_PCH_PIC_DOMAIN: IrqDomainId = IrqDomainId(6);

const DYNAMIC_IRQ_DOMAIN_BASE: u16 = 7;
const INVALID_IRQ_DOMAIN: u16 = u16::MAX;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
/// Classification of an IRQ controller domain and its position in the routing
/// hierarchy.
pub enum IrqDomainKind {
    /// x86 I/O APIC external interrupt controller.
    X86IoApic,
    /// x86 root MSI controller domain.
    X86Msi,
    /// Arm Generic Interrupt Controller domain.
    AArch64Gic,
    /// RISC-V Platform-Level Interrupt Controller domain.
    RiscvPlic,
    /// RISC-V Advanced Platform-Level Interrupt Controller domain.
    RiscvAplic,
    /// LoongArch extended I/O interrupt controller domain.
    LoongArchEioIntc,
    /// LoongArch PCH programmable interrupt controller domain.
    LoongArchPchPic,
    /// LoongArch LIO interrupt controller domain.
    LoongArchLioIntc,
    /// Generic MSI parent domain that routes child MSI-X domains.
    MsiParent,
    /// Per-device PCI MSI-X child domain.
    PciMsix,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
/// Registered IRQ controller domain and its controller ownership.
pub struct IrqDomain {
    /// Framework-unique identifier assigned to this domain.
    pub id: IrqDomainId,
    /// Registry device identifier of the controller that owns this domain.
    pub owner: DeviceId,
    /// Parent domain in the routing hierarchy, or `None` for a root domain.
    pub parent: Option<IrqDomainId>,
    /// Controller classification used for lookup and routing validation.
    pub kind: IrqDomainKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct IrqRoute {
    parent: IrqId,
    leaf: IrqId,
}

static IRQ_DOMAINS: RawSpinLock<Vec<IrqDomain>> = RawSpinLock::new(Vec::new());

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

fn irq_domains() -> RawSpinLockUnpinnedGuard<'static, Vec<IrqDomain>> {
    // SAFETY: callers preserve the legacy raw-lock contract and exclude local
    // re-entry while mutating the global domain registry.
    unsafe { IRQ_DOMAINS.lock_raw() }
}

fn irq_routes() -> RawSpinLockIrqSaveGuard<'static, Vec<IrqRoute>> {
    IRQ_ROUTES.lock()
}

/// Runs an IRQ-side operation while task-side domain lookup is excluded.
#[cfg(axtest)]
pub fn with_irq_domains_locked_for_test<T>(f: impl FnOnce() -> T) -> T {
    let _guard = IRQ_DOMAINS.lock_irqsave();
    f()
}

static X86_IOAPIC_DOMAIN_SLOT: AtomicU16 = AtomicU16::new(INVALID_IRQ_DOMAIN);
static X86_MSI_DOMAIN_SLOT: AtomicU16 = AtomicU16::new(INVALID_IRQ_DOMAIN);
static AARCH64_GIC_DOMAIN_SLOT: AtomicU16 = AtomicU16::new(INVALID_IRQ_DOMAIN);
static RISCV_PLIC_DOMAIN_SLOT: AtomicU16 = AtomicU16::new(INVALID_IRQ_DOMAIN);
static RISCV_APLIC_DOMAIN_SLOT: AtomicU16 = AtomicU16::new(INVALID_IRQ_DOMAIN);
static LOONGARCH_EIOINTC_DOMAIN_SLOT: AtomicU16 = AtomicU16::new(INVALID_IRQ_DOMAIN);
static LOONGARCH_PCH_PIC_DOMAIN_SLOT: AtomicU16 = AtomicU16::new(INVALID_IRQ_DOMAIN);
static LOONGARCH_LIOINTC_DOMAIN_SLOT: AtomicU16 = AtomicU16::new(INVALID_IRQ_DOMAIN);

/// Allocates or returns the root IRQ domain for `owner` and `kind`.
///
/// A singleton controller kind may have only one root domain. Calling again
/// with the same owner and kind returns the existing identifier. Returns
/// [`IrqError::Unsupported`] for a non-singleton kind or a conflicting owner,
/// and [`IrqError::NoMemory`] when no dynamic domain identifier is available.
pub fn alloc_irq_domain(owner: DeviceId, kind: IrqDomainKind) -> Result<IrqDomainId, IrqError> {
    register_irq_domain(owner, None, kind)
}

/// Registers a root IRQ domain, optionally using a preferred dynamic ID.
///
/// Returns the existing domain when `owner` and `kind` already match and the
/// preferred identifier is compatible. Returns [`IrqError::Busy`] for a
/// conflicting preferred ID or [`IrqError::InvalidIrq`] for a reserved ID.
pub fn register_irq_domain(
    owner: DeviceId,
    preferred: Option<IrqDomainId>,
    kind: IrqDomainKind,
) -> Result<IrqDomainId, IrqError> {
    register_domain(owner, preferred, None, kind)
}

/// Allocates or returns a child IRQ domain under `parent`.
///
/// Child domains are supported for non-singleton kinds such as MSI-X
/// controllers. Returns [`IrqError::InvalidIrq`] when `parent` is not
/// registered and [`IrqError::Unsupported`] for singleton controller kinds.
pub fn alloc_child_irq_domain(
    owner: DeviceId,
    parent: IrqDomainId,
    kind: IrqDomainKind,
) -> Result<IrqDomainId, IrqError> {
    register_child_irq_domain(owner, None, parent, kind)
}

/// Registers a child IRQ domain under `parent` with an optional preferred ID.
///
/// Reuses an existing matching owner, parent, and kind when compatible.
/// Returns [`IrqError::InvalidIrq`] for a missing parent or reserved ID and
/// [`IrqError::Busy`] for a conflicting identifier.
pub fn register_child_irq_domain(
    owner: DeviceId,
    preferred: Option<IrqDomainId>,
    parent: IrqDomainId,
    kind: IrqDomainKind,
) -> Result<IrqDomainId, IrqError> {
    register_domain(owner, preferred, Some(parent), kind)
}

fn register_domain(
    owner: DeviceId,
    preferred: Option<IrqDomainId>,
    parent: Option<IrqDomainId>,
    kind: IrqDomainKind,
) -> Result<IrqDomainId, IrqError> {
    let mut domains = irq_domains();

    match parent {
        Some(parent) => {
            if domain_slot(kind).is_some() {
                return Err(IrqError::Unsupported);
            }
            if !domains.iter().any(|domain| domain.id == parent) {
                return Err(IrqError::InvalidIrq);
            }
            if let Some(domain) = domains.iter().find(|domain| {
                domain.owner == owner && domain.parent == Some(parent) && domain.kind == kind
            }) {
                return match preferred {
                    Some(preferred) if preferred != domain.id => Err(IrqError::Busy),
                    _ => Ok(domain.id),
                };
            }
        }
        None => {
            if domain_slot(kind).is_none() {
                return Err(IrqError::Unsupported);
            }
            if let Some(domain) = domains.iter().find(|domain| {
                domain.owner == owner && domain.parent.is_none() && domain.kind == kind
            }) {
                return match preferred {
                    Some(preferred) if preferred != domain.id => Err(IrqError::Busy),
                    _ => Ok(domain.id),
                };
            }

            if domains
                .iter()
                .any(|domain| domain.parent.is_none() && domain.kind == kind)
            {
                return Err(IrqError::Unsupported);
            }
        }
    }

    let id = match preferred {
        Some(id) => {
            if is_reserved_domain(id) {
                return Err(IrqError::InvalidIrq);
            }
            if domains.iter().any(|domain| domain.id == id) {
                return Err(IrqError::Busy);
            }
            id
        }
        None => next_dynamic_domain(&domains)?,
    };

    domains.push(IrqDomain {
        id,
        owner,
        parent,
        kind,
    });
    if let Some(slot) = domain_slot(kind) {
        slot.store(id.0, Ordering::Release);
    }
    Ok(id)
}

fn domain_slot(kind: IrqDomainKind) -> Option<&'static AtomicU16> {
    match kind {
        IrqDomainKind::X86IoApic => Some(&X86_IOAPIC_DOMAIN_SLOT),
        IrqDomainKind::X86Msi => Some(&X86_MSI_DOMAIN_SLOT),
        IrqDomainKind::AArch64Gic => Some(&AARCH64_GIC_DOMAIN_SLOT),
        IrqDomainKind::RiscvPlic => Some(&RISCV_PLIC_DOMAIN_SLOT),
        IrqDomainKind::RiscvAplic => Some(&RISCV_APLIC_DOMAIN_SLOT),
        IrqDomainKind::LoongArchEioIntc => Some(&LOONGARCH_EIOINTC_DOMAIN_SLOT),
        IrqDomainKind::LoongArchPchPic => Some(&LOONGARCH_PCH_PIC_DOMAIN_SLOT),
        IrqDomainKind::LoongArchLioIntc => Some(&LOONGARCH_LIOINTC_DOMAIN_SLOT),
        IrqDomainKind::MsiParent | IrqDomainKind::PciMsix => None,
    }
}

fn is_reserved_domain(id: IrqDomainId) -> bool {
    id.0 < DYNAMIC_IRQ_DOMAIN_BASE || id.0 == u16::MAX
}

fn next_dynamic_domain(domains: &[IrqDomain]) -> Result<IrqDomainId, IrqError> {
    for id in DYNAMIC_IRQ_DOMAIN_BASE..u16::MAX {
        let id = IrqDomainId(id);
        if domains.iter().all(|domain| domain.id != id) {
            return Ok(id);
        }
    }
    Err(IrqError::NoMemory)
}

/// Looks up a registered IRQ domain by its framework identifier.
pub fn domain_by_id(id: IrqDomainId) -> Option<IrqDomain> {
    IRQ_DOMAINS
        .lock()
        .iter()
        .find(|domain| domain.id == id)
        .copied()
}

/// Finds an IRQ domain owned by `owner`.
///
/// A root domain is preferred when the device publishes multiple domains;
/// otherwise the first matching child domain is returned.
pub fn domain_by_owner(owner: DeviceId) -> Option<IrqDomain> {
    let domains = irq_domains();
    domains
        .iter()
        .find(|domain| domain.owner == owner && domain.parent.is_none())
        .or_else(|| domains.iter().find(|domain| domain.owner == owner))
        .copied()
}

/// Looks up a registered singleton IRQ domain by controller kind.
pub fn domain_by_kind(kind: IrqDomainKind) -> Option<IrqDomain> {
    domain_by_kind_fast(kind).and_then(domain_by_id)
}

/// Returns the registered identifier for a singleton controller kind without
/// taking the domain registry lock.
///
/// Returns `None` for unregistered kinds and for non-singleton kinds.
pub fn domain_by_kind_fast(kind: IrqDomainKind) -> Option<IrqDomainId> {
    let slot = domain_slot(kind)?;
    match slot.load(Ordering::Acquire) {
        INVALID_IRQ_DOMAIN => None,
        id => Some(IrqDomainId(id)),
    }
}

/// Reports whether `id` is registered with controller kind `kind`.
pub fn domain_is_kind(id: IrqDomainId, kind: IrqDomainKind) -> bool {
    if domain_slot(kind).is_some() {
        return domain_by_kind_fast(kind) == Some(id);
    }
    domain_by_id(id).is_some_and(|domain| domain.kind == kind)
}

/// Returns the interrupt controller device that owns `domain`.
///
/// Returns [`IrqError::Unsupported`] if the domain is unknown or its device is
/// not available.
pub fn intc_by_domain(domain: IrqDomainId) -> Result<Device<Intc>, IrqError> {
    let domain = domain_by_id(domain).ok_or(IrqError::Unsupported)?;
    rdrive::get::<Intc>(domain.owner).map_err(|_| IrqError::Unsupported)
}

/// Enables or disables `irq` directly through its owning interrupt controller.
///
/// Returns [`IrqError::Busy`] if the controller lock is already held.
pub fn set_controller_irq_enabled(irq: IrqId, enabled: bool) -> Result<(), IrqError> {
    let intc = intc_by_domain(irq.domain)?;
    let mut intc = intc.try_lock().map_err(|_| IrqError::Busy)?;
    intc.set_enabled(irq.hwirq, enabled)
}

#[must_use = "dropping ActiveIrq completes the interrupt in the interrupt controller"]
/// An acknowledged interrupt whose controller completion runs when dropped.
pub struct ActiveIrq {
    inner: <Plat as PlatOp>::ActiveIrq,
}

impl ActiveIrq {
    /// Returns the framework IRQ identifier after resolving any route from the
    /// controller-visible parent IRQ to its leaf IRQ.
    pub fn id(&self) -> IrqId {
        resolve_irq_route(Plat::active_irq_id(&self.inner))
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

    /// Detaches one RISC-V PLIC completion from this trap transaction.
    ///
    /// The returned claim captures the PLIC context that performed the claim;
    /// callers must eventually pass its parts to
    /// [`complete_deferred_riscv_plic_claim`].
    #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
    pub fn defer_riscv_plic_completion(&mut self) -> Option<RiscvPlicClaim> {
        crate::arch::take_plic_claim(&mut self.inner)
            .map(|(context, source)| RiscvPlicClaim { context, source })
    }
}

/// A detached RISC-V PLIC claim whose completion may run on another CPU.
#[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
#[derive(Debug, Eq, PartialEq)]
pub struct RiscvPlicClaim {
    context: usize,
    source: core::num::NonZeroU32,
}

#[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
impl RiscvPlicClaim {
    /// Returns the claimed physical PLIC source.
    pub const fn source(&self) -> u32 {
        self.source.get()
    }

    /// Consumes the claim into the captured PLIC context and source.
    pub const fn into_parts(self) -> (usize, u32) {
        (self.context, self.source.get())
    }
}

/// Completes a detached RISC-V PLIC claim in its original context.
#[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
pub fn complete_deferred_riscv_plic_claim(context: usize, source: u32) -> Result<(), IrqError> {
    let source = core::num::NonZeroU32::new(source).ok_or(IrqError::InvalidIrq)?;
    if crate::arch::complete_deferred_plic_claim(context, source) {
        Ok(())
    } else {
        Err(IrqError::Controller)
    }
}

/// Associates a controller-visible parent IRQ with its leaf IRQ.
///
/// `parent` must belong to a domain that is a strict ancestor of `leaf`'s
/// domain. The mapping is idempotent for the same pair. Returns
/// [`IrqError::InvalidIrq`] for an invalid hierarchy and [`IrqError::Busy`]
/// when either side is already mapped to a different IRQ.
pub fn map_irq_route(parent: IrqId, leaf: IrqId) -> Result<(), IrqError> {
    if parent == leaf {
        return Err(IrqError::InvalidIrq);
    }

    let domains = irq_domains();
    if !domains.iter().any(|domain| domain.id == parent.domain)
        || !domain_has_strict_ancestor(&domains, leaf.domain, parent.domain)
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
    domains: &[IrqDomain],
    child: IrqDomainId,
    ancestor: IrqDomainId,
) -> bool {
    let mut next = domains
        .iter()
        .find(|domain| domain.id == child)
        .and_then(|domain| domain.parent);
    for _ in 0..domains.len() {
        let Some(id) = next else {
            return false;
        };
        if id == ancestor {
            return true;
        }
        next = domains
            .iter()
            .find(|domain| domain.id == id)
            .and_then(|domain| domain.parent);
    }
    false
}

/// Removes the mapping between `parent` and `leaf`.
///
/// Returns [`IrqError::InvalidIrq`] if no matching route is registered.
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

/// Returns the parent IRQ that routes to `leaf`, if one is registered.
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
    Cpu(
        /// Logical identifier of the target CPU.
        CpuId,
    ),
}

/// Hardware routing preference for a global IRQ line.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IrqAffinity {
    /// Leave routing unchanged or platform-selected.
    Any,
    /// Route to one logical CPU.
    Fixed {
        /// Logical CPU index to which the IRQ is routed.
        cpu_id: usize,
    },
}

fn setup_irq_by_fdt(irq_parent: DeviceId, irq_cell: &[u32]) -> Result<IrqId, IrqError> {
    let mut intc = rdrive::get::<Intc>(irq_parent)
        .map_err(|_| IrqError::Unsupported)?
        .lock()
        .map_err(|_| IrqError::Controller)?;
    debug!("Setting up IRQ {:?}", irq_cell);
    let translation = intc.translate_fdt(irq_cell)?;
    intc.configure(&translation)?;
    Ok(translation.id)
}

#[cfg(target_arch = "aarch64")]
/// Translates and configures an FDT IRQ descriptor through `irq_parent`.
pub fn irq_setup_by_fdt(irq_parent: DeviceId, irq_cell: &[u32]) -> Result<IrqId, IrqError> {
    setup_irq_by_fdt(irq_parent, irq_cell)
}

#[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
/// Translates and configures an FDT IRQ descriptor through `irq_parent`.
pub fn irq_setup_by_fdt(irq_parent: DeviceId, irq_cell: &[u32]) -> Result<IrqId, IrqError> {
    setup_irq_by_fdt(irq_parent, irq_cell)
}

#[cfg(target_arch = "loongarch64")]
/// Translates and configures an FDT IRQ descriptor through `irq_parent`.
pub fn irq_setup_by_fdt(irq_parent: DeviceId, irq_cell: &[u32]) -> Result<IrqId, IrqError> {
    setup_irq_by_fdt(irq_parent, irq_cell)
}

#[cfg(not(any(
    target_arch = "aarch64",
    any(target_arch = "riscv32", target_arch = "riscv64"),
    target_arch = "loongarch64"
)))]
/// Translates and configures an FDT IRQ descriptor through `irq_parent`.
pub fn irq_setup_by_fdt(irq_parent: DeviceId, irq_cell: &[u32]) -> Result<IrqId, IrqError> {
    setup_irq_by_fdt(irq_parent, irq_cell)
}

/// Enables or disables `irq`, applying the operation to its parent hardware
/// line when `irq` is a routed leaf.
pub fn irq_set_enable(irq: IrqId, enable: bool) -> Result<(), IrqError> {
    debug!("Setting IRQ {:?} enable to {}", irq, enable);
    Plat::irq_set_enable(parent_irq_for_leaf(irq).unwrap_or(irq), enable)
}

/// Sets the hardware affinity of `irq`, applying it to the parent hardware line
/// when `irq` is a routed leaf.
pub fn irq_set_affinity(irq: IrqId, affinity: IrqAffinity) -> Result<(), IrqError> {
    Plat::irq_set_affinity(parent_irq_for_leaf(irq).unwrap_or(irq), affinity)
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
    if !rdrive::is_initialized() {
        warn!("rdrive is not initialized; skip boot IRQ probe");
        Plat::init_boot_irq_cpu(cpu_id, CpuBootRole::Primary);
        return Ok(());
    }

    finish_boot_irq_probe_stage(
        BootIrqProbeStage::Required("CLK/INTC/TIMER"),
        rdrive::probe_pre_kernel_until(rdrive::register::ProbePriority::TIMER, true),
    )?;
    finish_boot_irq_probe_stage(
        BootIrqProbeStage::Optional("MSI"),
        rdrive::probe_pre_kernel_until(rdrive::register::ProbePriority::MSI, false),
    )?;
    Plat::init_boot_irq_cpu(cpu_id, CpuBootRole::Primary);
    Ok(())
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

/// Initializes boot interrupt state for the secondary CPU at logical index
/// `cpu_id`.
pub fn init_secondary_boot_irqs(cpu_id: usize) {
    Plat::init_secondary_boot_irqs(cpu_id);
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

/// Claims the currently pending interrupt for the calling CPU.
///
/// `raw` is the architecture trap vector or interrupt cause supplied by the
/// trap entry. Returns `None` for a spurious or unrecognized interrupt.
pub fn begin_irq(raw: usize) -> Option<ActiveIrq> {
    Plat::begin_irq(raw).map(|inner| ActiveIrq { inner })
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

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn reset_domains() {
        irq_domains().clear();
        irq_routes().clear();
        for kind in [
            IrqDomainKind::X86IoApic,
            IrqDomainKind::X86Msi,
            IrqDomainKind::AArch64Gic,
            IrqDomainKind::RiscvPlic,
            IrqDomainKind::RiscvAplic,
            IrqDomainKind::LoongArchEioIntc,
            IrqDomainKind::LoongArchPchPic,
            IrqDomainKind::LoongArchLioIntc,
        ] {
            domain_slot(kind)
                .unwrap()
                .store(INVALID_IRQ_DOMAIN, Ordering::Release);
        }
    }

    #[test]
    fn alloc_irq_domain_starts_after_compat_domains_and_is_idempotent() {
        let _guard = TEST_LOCK.lock();
        reset_domains();

        let owner = DeviceId::new();
        let domain = alloc_irq_domain(owner, IrqDomainKind::RiscvPlic).unwrap();

        assert_eq!(domain, IrqDomainId(7));
        assert_eq!(
            alloc_irq_domain(owner, IrqDomainKind::RiscvPlic),
            Ok(domain)
        );
        assert_eq!(domain_by_owner(owner).unwrap().id, domain);
        assert_eq!(domain_by_kind(IrqDomainKind::RiscvPlic).unwrap().id, domain);
    }

    #[test]
    fn register_irq_domain_rejects_owner_and_id_conflicts() {
        let _guard = TEST_LOCK.lock();
        reset_domains();

        let owner_a = DeviceId::new();
        let owner_b = DeviceId::new();
        let preferred = IrqDomainId(42);

        assert_eq!(
            register_irq_domain(owner_a, Some(preferred), IrqDomainKind::AArch64Gic),
            Ok(preferred)
        );
        assert_eq!(
            register_irq_domain(owner_a, Some(preferred), IrqDomainKind::RiscvPlic),
            Err(IrqError::Busy)
        );
        assert_eq!(
            register_irq_domain(owner_b, Some(preferred), IrqDomainKind::RiscvPlic),
            Err(IrqError::Busy)
        );
    }

    #[test]
    fn register_irq_domain_rejects_second_controller_of_same_kind() {
        let _guard = TEST_LOCK.lock();
        reset_domains();

        let owner_a = DeviceId::new();
        let owner_b = DeviceId::new();

        alloc_irq_domain(owner_a, IrqDomainKind::AArch64Gic).unwrap();
        assert_eq!(
            alloc_irq_domain(owner_b, IrqDomainKind::AArch64Gic),
            Err(IrqError::Unsupported)
        );
    }

    #[test]
    fn one_device_can_publish_distinct_root_irq_capabilities() {
        let _guard = TEST_LOCK.lock();
        reset_domains();

        let owner = DeviceId::new();
        let ioapic = alloc_irq_domain(owner, IrqDomainKind::X86IoApic).unwrap();
        let msi = alloc_irq_domain(owner, IrqDomainKind::X86Msi).unwrap();

        assert_ne!(ioapic, msi);
        assert_eq!(
            alloc_irq_domain(owner, IrqDomainKind::X86IoApic),
            Ok(ioapic)
        );
        assert_eq!(alloc_irq_domain(owner, IrqDomainKind::X86Msi), Ok(msi));
    }

    #[test]
    fn register_irq_domain_rejects_reserved_preferred_ids() {
        let _guard = TEST_LOCK.lock();
        reset_domains();

        for id in [
            IrqDomainId(0),
            X86_LAPIC_DOMAIN,
            CPU_LOCAL_IRQ_DOMAIN,
            X86_IOAPIC_DOMAIN,
            AARCH64_GIC_DOMAIN,
            RISCV_PLIC_DOMAIN,
            LOONGARCH_EIOINTC_DOMAIN,
            LOONGARCH_PCH_PIC_DOMAIN,
            IrqDomainId(u16::MAX),
        ] {
            assert_eq!(
                register_irq_domain(DeviceId::new(), Some(id), IrqDomainKind::X86IoApic),
                Err(IrqError::InvalidIrq)
            );
        }
    }

    #[test]
    fn child_domains_allow_multiple_instances_of_same_kind() {
        let _guard = TEST_LOCK.lock();
        reset_domains();

        let root_owner = DeviceId::new();
        let parent = alloc_irq_domain(root_owner, IrqDomainKind::AArch64Gic).unwrap();
        let child_a =
            alloc_child_irq_domain(DeviceId::new(), parent, IrqDomainKind::PciMsix).unwrap();
        let child_b =
            alloc_child_irq_domain(DeviceId::new(), parent, IrqDomainKind::PciMsix).unwrap();

        assert_ne!(child_a, child_b);
        assert_eq!(domain_by_id(child_a).unwrap().parent, Some(parent));
        assert_eq!(domain_by_id(child_b).unwrap().parent, Some(parent));
        assert_eq!(domain_by_id(parent).unwrap().parent, None);
    }

    #[test]
    fn child_domain_allocation_is_idempotent_for_owner_parent_and_kind() {
        let _guard = TEST_LOCK.lock();
        reset_domains();

        let root_owner = DeviceId::new();
        let child_owner = DeviceId::new();
        let parent = alloc_irq_domain(root_owner, IrqDomainKind::AArch64Gic).unwrap();
        let child = alloc_child_irq_domain(child_owner, parent, IrqDomainKind::PciMsix).unwrap();

        assert_eq!(
            alloc_child_irq_domain(child_owner, parent, IrqDomainKind::PciMsix),
            Ok(child)
        );
        assert_eq!(
            register_child_irq_domain(
                child_owner,
                Some(IrqDomainId(42)),
                parent,
                IrqDomainKind::PciMsix
            ),
            Err(IrqError::Busy)
        );
        assert_eq!(domain_by_kind(IrqDomainKind::PciMsix), None);
    }

    #[test]
    fn irq_routes_resolve_parent_lpi_to_leaf_irq_and_can_be_removed() {
        let _guard = TEST_LOCK.lock();
        reset_domains();

        let parent_domain = alloc_irq_domain(DeviceId::new(), IrqDomainKind::AArch64Gic).unwrap();
        let leaf_domain =
            alloc_child_irq_domain(DeviceId::new(), parent_domain, IrqDomainKind::PciMsix).unwrap();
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

        let gic_domain = alloc_irq_domain(DeviceId::new(), IrqDomainKind::AArch64Gic).unwrap();
        let plic_domain = register_irq_domain(
            DeviceId::new(),
            Some(IrqDomainId(42)),
            IrqDomainKind::RiscvPlic,
        )
        .unwrap();
        let leaf_domain =
            alloc_child_irq_domain(DeviceId::new(), plic_domain, IrqDomainKind::PciMsix).unwrap();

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
