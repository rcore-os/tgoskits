//! RISC-V hypervisor external-interrupt lifecycle.
//!
//! Only the platform owns the actual claim. A route holds a copyable identity,
//! the VM control path owns the line lease, and each delivered interrupt moves
//! exactly one completion capability.

use alloc::vec::Vec;

use irq_framework::GlobalIrqReservation;
pub use rdif_intc::{GuestIrqUse, IrqTranslation};

use super::{CpuId, IrqError, IrqId, IrqOps, PlatIrqOps, registry};

mod slot;
pub use slot::{
    ClaimCompletionError, ClaimRejection, ExternalClaimToken, HostClaimSlot, HostIrqBinding,
    HostSlotLease,
};

/// Short-lived authority to operate on one or more exclusively reserved
/// sources. Only the registry-backed lease can lend this view to a platform.
/// It grants no right to a pending claim or to another registration.
pub struct GuestIrqControl<'a> {
    routes: &'a [IrqTranslation],
    receiver: CpuId,
    usage: GuestIrqUse,
}

impl<'a> GuestIrqControl<'a> {
    fn single(route: &'a IrqTranslation, receiver: CpuId, usage: GuestIrqUse) -> Self {
        Self {
            routes: core::slice::from_ref(route),
            receiver,
            usage,
        }
    }

    /// Returns the nonempty group, in declared order, within one domain.
    pub fn routes(&self) -> &[IrqTranslation] {
        self.routes
    }

    /// Returns the reserved logical CPU for the entire group.
    pub const fn receiver(&self) -> CpuId {
        self.receiver
    }

    /// Returns whether device access requires isolation until reset.
    pub const fn usage(&self) -> GuestIrqUse {
        self.usage
    }
}

mod platform {
    use super::*;

    /// Operations on the dynamic platform's one static set of claim slots.
    #[ax_plat::def_extern_trait(gen_caller, mod_path = "riscv64_hv")]
    pub trait RiscvHvIrqIf {
        /// Resolves a physical controller phandle without programming the line.
        fn resolve_guest_external_irq(controller: u32, source: u32) -> Result<IrqId, IrqError>;

        /// Checks that a route names the single active supervisor domain.
        fn validate_guest_irq(route: IrqTranslation, usage: GuestIrqUse) -> Result<(), IrqError>;

        /// Reserves the idle hardware source and its host claim slot together.
        /// An error leaves neither resource owned by this attempt.
        fn bind_guest_irq_slot(control: &GuestIrqControl<'_>) -> Result<HostSlotLease, IrqError>;

        /// Activates only reserved sources after all routes are installed.
        fn activate_guest_irqs(control: &GuestIrqControl<'_>) -> Result<(), IrqError>;

        /// Masks the source, retaining any outstanding completion and
        /// isolating assigned devices until reset. Idempotent on retries.
        fn mask_guest_irq(control: &GuestIrqControl<'_>) -> Result<(), IrqError>;

        /// Releases an empty slot and the drained hardware reservation together.
        /// Failure retains the slot identity and all outstanding claims for retry.
        fn unbind_guest_irq_slot(
            control: &GuestIrqControl<'_>,
            lease: &mut HostSlotLease,
        ) -> Result<(), IrqError>;

        /// Verifies identity, generation and claim ownership at IRQ ingress.
        fn valid_guest_external_claim(token: &ExternalClaimToken) -> bool;

        /// Completes at the original port and publishes software readiness
        /// on the sole receiver before it can service a queued request.
        /// The callback runs once on success, with IRQs disabled, outside
        /// controller and slot locks. It must not block or enter the guest.
        /// Errors return the live token without invoking the callback.
        fn complete_guest_external_claim(
            token: ExternalClaimToken,
            publish_idle: &mut (dyn FnMut() + Send),
        ) -> Result<(), ClaimCompletionError>;
    }
}

// The generated implementation macro resolves its helper types here.
#[doc(hidden)]
pub use platform::riscv_hv_irq_if;
pub use platform::{
    RiscvHvIrqIf, complete_guest_external_claim, resolve_guest_external_irq,
    valid_guest_external_claim,
};

/// Exclusive reservation of one physical input. The registry protects
/// admission and target lifetime. The platform owns hardware configuration,
/// including the controller's permanent isolation of assigned devices.
#[must_use = "mask, synchronize and release after draining all claims"]
pub struct GuestIrqLease {
    route: IrqTranslation,
    cpu: CpuId,
    usage: GuestIrqUse,
    owned: Option<GuestIrqOwnership>,
}

struct GuestIrqOwnership {
    line: GlobalIrqReservation<'static, PlatIrqOps>,
    slot: HostSlotLease,
    phase: Phase,
}

#[derive(PartialEq, Eq)]
enum Phase {
    Reserved,
    NeedsMask,
    NeedsSync,
    Quiet,
}

fn check_control_context() -> Result<(), IrqError> {
    if PlatIrqOps.in_irq_context() {
        return Err(IrqError::InIrqContext);
    }
    Ok(())
}

impl GuestIrqLease {
    /// Acquires a masked, exclusive route to an admitted host CPU. This
    /// may synchronize other CPUs and must run in task context.
    pub fn acquire(
        route: IrqTranslation,
        cpu: CpuId,
        usage: GuestIrqUse,
    ) -> Result<Self, IrqError> {
        check_control_context()?;
        platform::validate_guest_irq(route, usage)?;
        let line = registry().reserve_global(route.id, cpu)?;
        let control = GuestIrqControl::single(&route, cpu, usage);
        let slot = match platform::bind_guest_irq_slot(&control) {
            Ok(slot) => slot,
            Err(error) => {
                line.release();
                return Err(error);
            }
        };
        Ok(Self {
            route,
            cpu,
            usage,
            owned: Some(GuestIrqOwnership {
                line,
                slot,
                phase: Phase::Reserved,
            }),
        })
    }

    /// Returns the current route key while the claim slot is installed.
    pub fn binding(&self) -> Option<HostIrqBinding> {
        self.owned.as_ref().map(|owner| owner.slot.binding())
    }

    /// Activates one fully published group. A failed hardware operation may
    /// already have admitted an IRQ. Mask and drain the group even on error.
    pub fn activate(leases: &mut [Self]) -> Result<(), IrqError> {
        let Some(first) = leases.first() else {
            return Ok(());
        };
        check_control_context()?;
        let (cpu, usage, domain) = (first.cpu, first.usage, first.route.id.domain);
        let mut routes = Vec::new();
        routes
            .try_reserve_exact(leases.len())
            .map_err(|_| IrqError::NoMemory)?;
        for lease in leases.iter() {
            if lease
                .owned
                .as_ref()
                .is_none_or(|owner| owner.phase != Phase::Reserved)
                || lease.cpu != cpu
                || lease.usage != usage
                || lease.route.id.domain != domain
            {
                return Err(IrqError::Busy);
            }
            routes.push(lease.route);
        }
        for lease in leases {
            lease.owned.as_mut().expect("validated group").phase = Phase::NeedsMask;
        }
        platform::activate_guest_irqs(&GuestIrqControl {
            routes: &routes,
            receiver: cpu,
            usage,
        })
    }

    /// Stops delivery without consuming a possibly outstanding claim.
    pub fn mask(&mut self) -> Result<(), IrqError> {
        let Some(owner) = &mut self.owned else {
            return Ok(());
        };
        if owner.phase == Phase::NeedsMask {
            check_control_context()?;
            let control = GuestIrqControl::single(&self.route, self.cpu, self.usage);
            platform::mask_guest_irq(&control)?;
            owner.phase = Phase::NeedsSync;
        }
        Ok(())
    }

    /// Fences the receiver after masking. This does not finish a live claim.
    pub fn synchronize(&mut self) -> Result<(), IrqError> {
        let Some(owner) = &mut self.owned else {
            return Ok(());
        };
        match owner.phase {
            Phase::NeedsMask => return Err(IrqError::Busy),
            Phase::NeedsSync => {
                owner.line.synchronize_entry()?;
                owner.phase = Phase::Quiet;
            }
            Phase::Reserved | Phase::Quiet => {}
        }
        Ok(())
    }

    /// Returns an unused or drained line. Errors retain both the claim slot
    /// and the reservation for retry. After success the lease is inert.
    pub fn release(&mut self) -> Result<(), IrqError> {
        let Some(owner) = &mut self.owned else {
            return Ok(());
        };
        check_control_context()?;
        if !matches!(owner.phase, Phase::Reserved | Phase::Quiet) {
            return Err(IrqError::Busy);
        }
        let control = GuestIrqControl::single(&self.route, self.cpu, self.usage);
        platform::unbind_guest_irq_slot(&control, &mut owner.slot)?;
        self.owned.take().expect("bound owner").line.release();
        Ok(())
    }
}

/// Fixed IRQ-safe ingress implemented by the hypervisor runtime.
///
/// No allocation, VM lookup, sleeping lock, or subscriber callback is allowed.
/// A rejected token must return unchanged to the platform.
#[ax_plat::def_extern_trait(gen_caller, mod_path = "riscv64_hv")]
pub trait RiscvHvIrqSink {
    /// Publishes the token to the matching preinstalled VM route.
    fn publish_physical_external_claim(token: ExternalClaimToken)
    -> Result<(), ExternalClaimToken>;
}
