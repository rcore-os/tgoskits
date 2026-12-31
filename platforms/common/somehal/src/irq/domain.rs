//! IRQ domain identity registry.
//!
//! A domain is one logical interrupt controller or controller function. Its
//! identity is `(owner, parent, kind, instance key)`, never a controller type:
//! one owner may provide several functions and several instances of the same
//! kind. Root registration is a boot-probe operation and is sealed once the
//! PreKernel probes finish; runtime providers may still attach child domains
//! (for example MSI) below an existing root.
//!
//! All queries here are control-plane operations and take the registry lock
//! with local IRQs masked. Hard-IRQ entry paths must use the identity carried
//! by their published endpoint instead.

use alloc::vec::Vec;

use ax_sync::{RawSpinLock, RawSpinLockIrqSaveGuard};
use irq_framework::{IrqDomainId, IrqError};
use rdrive::DeviceId;

/// CPU-local interrupt domain for architecture trap causes such as timers/IPIs.
pub const CPU_LOCAL_IRQ_DOMAIN: IrqDomainId = IrqDomainId(u16::MAX);

/// x86 local APIC interrupt domain.
pub const X86_LAPIC_DOMAIN: IrqDomainId = IrqDomainId(1);

/// First domain id allocated to dynamically registered controllers.
///
/// Ids `0` (legacy compatibility), `1` (x86 LAPIC) and `u16::MAX` (CPU-local
/// trap causes) are fixed identities and are never allocated here.
const FIRST_DYNAMIC_IRQ_DOMAIN: u16 = 2;

/// Classification of an IRQ controller domain and its position in the routing
/// hierarchy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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

/// Registered IRQ controller domain and its controller ownership.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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

/// Stable identity that distinguishes controller instances sharing one owner
/// and domain kind.
///
/// Variants describe a real firmware identity; they are not a second IRQ naming
/// scheme.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IrqDomainInstanceKey {
    /// Firmware controller id within a multi-controller device.
    FirmwareId(u32),
}

/// Failure of a query that requires exactly one matching domain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IrqDomainLookupError {
    /// More than one registered domain matches the query.
    Ambiguous,
}

struct IrqDomainRecord {
    domain: IrqDomain,
    instance: Option<IrqDomainInstanceKey>,
    #[cfg(any(test, target_arch = "aarch64", target_arch = "x86_64"))]
    routes: Option<super::route::DynamicRoutes>,
}

struct IrqDomainTable {
    domains: Vec<IrqDomainRecord>,
    next_id: u16,
    static_registration_sealed: bool,
}

impl IrqDomainTable {
    const fn new() -> Self {
        Self {
            domains: Vec::new(),
            next_id: FIRST_DYNAMIC_IRQ_DOMAIN,
            static_registration_sealed: false,
        }
    }

    /// Reserves the next dynamic id. Ids are never reused, so a stale
    /// [`irq_framework::IrqId`] can never bind a later controller instance.
    fn allocate_id(&mut self) -> Result<IrqDomainId, IrqError> {
        let id = self.next_id;
        if id == u16::MAX {
            return Err(IrqError::NoMemory);
        }
        self.next_id = id + 1;
        Ok(IrqDomainId(id))
    }

    fn register_root(
        &mut self,
        owner: DeviceId,
        kind: IrqDomainKind,
        instance: Option<IrqDomainInstanceKey>,
    ) -> Result<IrqDomainId, IrqError> {
        if self.static_registration_sealed {
            return Err(IrqError::Busy);
        }
        self.register(owner, None, kind, instance)
    }

    fn register_child(
        &mut self,
        owner: DeviceId,
        parent: IrqDomainId,
        kind: IrqDomainKind,
        instance: Option<IrqDomainInstanceKey>,
    ) -> Result<IrqDomainId, IrqError> {
        self.get(parent)?;
        self.register(owner, Some(parent), kind, instance)
    }

    fn register(
        &mut self,
        owner: DeviceId,
        parent: Option<IrqDomainId>,
        kind: IrqDomainKind,
        instance: Option<IrqDomainInstanceKey>,
    ) -> Result<IrqDomainId, IrqError> {
        if let Some(record) = self.domains.iter().find(|record| {
            record.domain.owner == owner
                && record.domain.parent == parent
                && record.domain.kind == kind
                && record.instance == instance
        }) {
            return Ok(record.domain.id);
        }

        let id = self.allocate_id()?;
        self.domains.push(IrqDomainRecord {
            domain: IrqDomain {
                id,
                owner,
                parent,
                kind,
            },
            instance,
            #[cfg(any(test, target_arch = "aarch64", target_arch = "x86_64"))]
            routes: None,
        });
        Ok(id)
    }

    fn index(&self, id: IrqDomainId) -> Result<usize, IrqError> {
        self.domains
            .binary_search_by_key(&id, |entry| entry.domain.id)
            .map_err(|_| IrqError::InvalidIrq)
    }

    fn get(&self, id: IrqDomainId) -> Result<IrqDomain, IrqError> {
        Ok(self.domains[self.index(id)?].domain)
    }

    fn owner(&self, id: IrqDomainId) -> Result<DeviceId, IrqError> {
        Ok(self.get(id)?.owner)
    }

    fn is_strict_ancestor(&self, ancestor: IrqDomainId, child: IrqDomainId) -> bool {
        let mut next = child;
        while let Ok(IrqDomain {
            parent: Some(parent),
            ..
        }) = self.get(next)
        {
            // Each edge must point to an older registration, ruling out cycles.
            if parent >= next {
                return false;
            }
            if parent == ancestor {
                return self.get(parent).is_ok();
            }
            next = parent;
        }
        false
    }

    fn validate_hierarchy(&self) -> Result<(), IrqError> {
        for entry in &self.domains {
            if let Some(parent) = entry.domain.parent
                && !self.is_strict_ancestor(parent, entry.domain.id)
            {
                return Err(IrqError::InvalidIrq);
            }
        }
        Ok(())
    }

    fn finalize_boot_domains(&mut self) {
        self.static_registration_sealed = true;
    }
}

static IRQ_DOMAINS: RawSpinLock<IrqDomainTable> = RawSpinLock::new(IrqDomainTable::new());

fn irq_domains() -> RawSpinLockIrqSaveGuard<'static, IrqDomainTable> {
    // Domain registration and queries are control-plane operations. The
    // irq-save policy lives at this boundary so no caller can reintroduce local
    // IRQ re-entry while the table is being read or mutated.
    IRQ_DOMAINS.lock_irqsave()
}

/// Runs an IRQ-side operation while task-side domain lookup is excluded.
#[cfg(axtest)]
pub fn with_irq_domains_locked_for_test<T>(f: impl FnOnce() -> T) -> T {
    let _guard = irq_domains();
    f()
}

/// Registers one controller root domain.
///
/// Retrying the same `(owner, kind, instance)` registration returns the
/// original id; a different instance key creates a distinct domain for the same
/// owner and kind. Root registration is rejected once the boot probe stage has
/// been sealed.
pub fn register_root(
    owner: DeviceId,
    kind: IrqDomainKind,
    instance: Option<IrqDomainInstanceKey>,
) -> Result<IrqDomainId, IrqError> {
    irq_domains().register_root(owner, kind, instance)
}

/// Registers one child domain below an existing parent domain.
///
/// Child domains remain available after boot so runtime providers can publish
/// MSI/MSI-X domains.
pub fn register_child(
    owner: DeviceId,
    parent: IrqDomainId,
    kind: IrqDomainKind,
    instance: Option<IrqDomainInstanceKey>,
) -> Result<IrqDomainId, IrqError> {
    irq_domains().register_child(owner, parent, kind, instance)
}

pub(super) fn owner(id: IrqDomainId) -> Result<DeviceId, IrqError> {
    irq_domains().owner(id)
}

pub(super) fn validate_hierarchy() -> Result<(), IrqError> {
    irq_domains().validate_hierarchy()
}

#[cfg(any(test, target_arch = "loongarch64"))]
pub(super) fn check_ancestor(ancestor: IrqDomainId, child: IrqDomainId) -> Result<(), IrqError> {
    irq_domains()
        .is_strict_ancestor(ancestor, child)
        .then_some(())
        .ok_or(IrqError::InvalidIrq)
}

#[cfg(any(test, target_arch = "aarch64", target_arch = "x86_64"))]
pub(super) fn enable_routes(id: IrqDomainId) -> Result<super::route::DynamicRoutes, IrqError> {
    let routes = super::route::DynamicRoutes::new(id);
    let mut table = irq_domains();
    let index = table.index(id)?;
    // Keep the spare alive until after the domain guard drops. Another
    // provider may have already installed this shared parent, and dropping
    // the last Arc destroys the lock backend and releases its allocation.
    let installed = table.domains[index]
        .routes
        .get_or_insert_with(|| routes.clone())
        .clone();
    drop(table);
    Ok(installed)
}

#[cfg(any(test, target_arch = "aarch64", target_arch = "x86_64"))]
pub(super) fn routes(id: IrqDomainId) -> Option<super::route::DynamicRoutes> {
    let table = irq_domains();
    table.domains[table.index(id).ok()?].routes.clone()
}

#[cfg(any(test, target_arch = "aarch64", target_arch = "x86_64"))]
pub(super) fn route_pair(
    physical: IrqDomainId,
    logical: IrqDomainId,
) -> Result<(super::route::DynamicRoutes, super::route::DynamicRoutes), IrqError> {
    let table = irq_domains();
    if !table.is_strict_ancestor(physical, logical) {
        return Err(IrqError::InvalidIrq);
    }
    let endpoint = |id| {
        table.domains[table.index(id)?]
            .routes
            .clone()
            .ok_or(IrqError::InvalidIrq)
    };
    Ok((endpoint(physical)?, endpoint(logical)?))
}

/// Looks up one domain by its runtime identity.
pub fn domain_by_id(id: IrqDomainId) -> Option<IrqDomain> {
    irq_domains().get(id).ok()
}

/// Returns every domain owned by `owner`, including child domains.
pub fn domains_by_owner(owner: DeviceId) -> Vec<IrqDomain> {
    snapshot_domains(|record| record.domain.owner == owner)
}

/// Returns every domain of `kind` in registration order.
///
/// The caller decides whether multiple matches are legal for its hardware.
pub fn domains_by_kind(kind: IrqDomainKind) -> Vec<IrqDomain> {
    snapshot_domains(|record| record.domain.kind == kind)
}

/// Returns the only domain of `kind`.
///
/// Returns `Ok(None)` when none is registered and
/// [`IrqDomainLookupError::Ambiguous`] when more than one is registered, so
/// callers cannot silently select an arbitrary instance.
pub fn unique_domain(kind: IrqDomainKind) -> Result<Option<IrqDomain>, IrqDomainLookupError> {
    let table = irq_domains();
    let mut matches = table
        .domains
        .iter()
        .filter(|record| record.domain.kind == kind);
    let Some(record) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() {
        return Err(IrqDomainLookupError::Ambiguous);
    }
    Ok(Some(record.domain))
}

fn snapshot_domains(predicate: impl Fn(&IrqDomainRecord) -> bool) -> Vec<IrqDomain> {
    irq_domains()
        .domains
        .iter()
        .filter(|record| predicate(record))
        .map(|record| record.domain)
        .collect()
}

/// Tests whether `id` names a domain of `kind`.
///
/// This is a control-plane helper. Hard-IRQ entry paths must use the identity
/// carried by the claimed endpoint instead of querying the registry.
pub fn domain_is_kind(id: IrqDomainId, kind: IrqDomainKind) -> bool {
    domain_by_id(id).is_some_and(|domain| domain.kind == kind)
}

/// Seals static root registration after the PreKernel probe stage.
///
/// Runtime child registration stays available; repeated calls are idempotent.
pub(super) fn finalize_boot_domains() {
    irq_domains().finalize_boot_domains();
}

#[cfg(test)]
pub(super) static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(super) fn reset_for_test() {
    *irq_domains() = IrqDomainTable::new();
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    #[test]
    fn register_root_allocates_stable_dynamic_ids_and_is_idempotent() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();

        let owner = DeviceId::new();
        let domain = register_root(owner, IrqDomainKind::RiscvPlic, None).unwrap();

        assert_eq!(domain, IrqDomainId(2));
        assert_ne!(domain, X86_LAPIC_DOMAIN);
        assert_ne!(domain, CPU_LOCAL_IRQ_DOMAIN);
        assert_eq!(
            register_root(owner, IrqDomainKind::RiscvPlic, None),
            Ok(domain)
        );

        let other = register_root(DeviceId::new(), IrqDomainKind::RiscvPlic, None).unwrap();
        assert_eq!(other, IrqDomainId(3));
        assert_ne!(domain, other);
        assert_eq!(
            domains_by_owner(owner),
            vec![IrqDomain {
                id: domain,
                owner,
                parent: None,
                kind: IrqDomainKind::RiscvPlic,
            }]
        );
    }

    #[test]
    fn instance_key_distinguishes_same_owner_and_kind() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();

        let owner = DeviceId::new();
        let unnamed = register_root(owner, IrqDomainKind::LoongArchPchPic, None).unwrap();
        let instance_a = register_root(
            owner,
            IrqDomainKind::LoongArchPchPic,
            Some(IrqDomainInstanceKey::FirmwareId(1)),
        )
        .unwrap();
        let instance_b = register_root(
            owner,
            IrqDomainKind::LoongArchPchPic,
            Some(IrqDomainInstanceKey::FirmwareId(2)),
        )
        .unwrap();

        assert_ne!(unnamed, instance_a);
        assert_ne!(instance_a, instance_b);
        assert_eq!(
            register_root(
                owner,
                IrqDomainKind::LoongArchPchPic,
                Some(IrqDomainInstanceKey::FirmwareId(1)),
            ),
            Ok(instance_a)
        );
        assert_eq!(domains_by_kind(IrqDomainKind::LoongArchPchPic).len(), 3);
    }

    #[test]
    fn loongarch_eio_and_pch_instances_use_public_queries() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();

        let eio_owner = DeviceId::new();
        let pch_owner = DeviceId::new();
        let eio = register_root(eio_owner, IrqDomainKind::LoongArchEioIntc, None).unwrap();
        let pch = register_root(
            pch_owner,
            IrqDomainKind::LoongArchPchPic,
            Some(IrqDomainInstanceKey::FirmwareId(3)),
        )
        .unwrap();

        assert_eq!(
            domain_by_id(eio)
                .expect("EIO domain must be queryable")
                .kind,
            IrqDomainKind::LoongArchEioIntc
        );
        assert_eq!(
            domain_by_id(pch)
                .expect("PCH domain must be queryable")
                .kind,
            IrqDomainKind::LoongArchPchPic
        );
        assert_eq!(
            domains_by_owner(eio_owner),
            vec![domain_by_id(eio).unwrap()]
        );
        assert_eq!(
            unique_domain(IrqDomainKind::LoongArchEioIntc)
                .expect("one EIO root must be unambiguous")
                .map(|domain| domain.id),
            Some(eio)
        );
        assert_eq!(
            unique_domain(IrqDomainKind::LoongArchPchPic)
                .expect("one PCH root must be unambiguous")
                .map(|domain| domain.id),
            Some(pch)
        );
    }

    #[test]
    fn one_device_can_publish_distinct_function_domains() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();

        let owner = DeviceId::new();
        let ioapic = register_root(owner, IrqDomainKind::X86IoApic, None).unwrap();
        let msi = register_root(owner, IrqDomainKind::X86Msi, None).unwrap();

        assert_ne!(ioapic, msi);
        assert_eq!(
            register_root(owner, IrqDomainKind::X86IoApic, None),
            Ok(ioapic)
        );
        assert_eq!(register_root(owner, IrqDomainKind::X86Msi, None), Ok(msi));
    }

    #[test]
    fn unique_domain_reports_ambiguous_instances() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();

        assert_eq!(unique_domain(IrqDomainKind::AArch64Gic), Ok(None));

        let only = register_root(DeviceId::new(), IrqDomainKind::AArch64Gic, None).unwrap();
        assert_eq!(
            unique_domain(IrqDomainKind::AArch64Gic)
                .unwrap()
                .unwrap()
                .id,
            only
        );

        register_root(DeviceId::new(), IrqDomainKind::AArch64Gic, None).unwrap();
        assert_eq!(
            unique_domain(IrqDomainKind::AArch64Gic),
            Err(IrqDomainLookupError::Ambiguous)
        );
        assert_eq!(domains_by_kind(IrqDomainKind::AArch64Gic).len(), 2);
    }

    #[test]
    fn child_domains_require_a_registered_parent_and_include_it_in_identity() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();

        let owner = DeviceId::new();
        assert_eq!(
            register_child(owner, IrqDomainId(42), IrqDomainKind::PciMsix, None),
            Err(IrqError::InvalidIrq)
        );

        let parent_a = register_root(DeviceId::new(), IrqDomainKind::AArch64Gic, None).unwrap();
        let parent_b = register_root(DeviceId::new(), IrqDomainKind::AArch64Gic, None).unwrap();
        let child_a = register_child(owner, parent_a, IrqDomainKind::PciMsix, None).unwrap();
        let child_b = register_child(owner, parent_b, IrqDomainKind::PciMsix, None).unwrap();

        assert_ne!(child_a, child_b);
        assert_eq!(
            register_child(owner, parent_a, IrqDomainKind::PciMsix, None),
            Ok(child_a)
        );
        assert_eq!(domain_by_id(child_a).unwrap().parent, Some(parent_a));
    }

    #[test]
    fn dynamic_ids_are_never_reused_or_taken_from_fixed_ranges() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();

        let first = register_root(DeviceId::new(), IrqDomainKind::RiscvPlic, None).unwrap();
        assert!(first.0 >= FIRST_DYNAMIC_IRQ_DOMAIN);
        assert!(first.0 < u16::MAX);

        {
            let mut table = irq_domains();
            table.next_id = u16::MAX - 1;
        }
        let last = register_root(DeviceId::new(), IrqDomainKind::RiscvPlic, None).unwrap();
        assert_eq!(last, IrqDomainId(u16::MAX - 1));
        assert_eq!(
            register_root(DeviceId::new(), IrqDomainKind::RiscvPlic, None),
            Err(IrqError::NoMemory)
        );
    }

    #[test]
    fn boot_seal_rejects_late_static_roots_but_keeps_runtime_children() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();

        let root = register_root(DeviceId::new(), IrqDomainKind::AArch64Gic, None).unwrap();
        finalize_boot_domains();

        assert_eq!(
            register_root(DeviceId::new(), IrqDomainKind::X86IoApic, None),
            Err(IrqError::Busy)
        );

        let child = register_child(DeviceId::new(), root, IrqDomainKind::PciMsix, None).unwrap();
        assert_eq!(domain_by_id(child).unwrap().parent, Some(root));
    }
}
