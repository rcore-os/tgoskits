//! VM-local interrupt delivery and CPU-interface state transitions.

use alloc::sync::Arc;

use super::{
    ControllerConfig, ControllerInner, ControllerState, CpuInterfacePhase, GicV3Native,
    GicV3VcpuWake, SpiBacking, VcpuInterruptGuard, VcpuInterrupts,
};
use crate::{
    CpuInterfaceSnapshot, GicVcpuId, IntId, InterruptState, ListRegisterBacking,
    ListRegisterFailure, ListRegisterState, LpiId, PhysicalInterruptBinding, PhysicalIrqId, PpiId,
    QueuedDelivery, RefillFailure, SpiId, TriggerMode, VgicError, VgicResult,
    cpu_interface::MAX_LIST_REGISTERS, distributor::DistributorState,
    redistributor::lpi::LpiRecord,
};

type DeliveryWake = (GicVcpuId, Arc<dyn GicV3VcpuWake>);

pub(super) enum DeliveryRetirement {
    Emulated {
        intid: IntId,
        repend: Option<Repend>,
    },
    Reroute(Repend),
    Physical {
        binding: PhysicalInterruptBinding,
        needs_dir: bool,
    },
}

pub(super) enum Repend {
    Spi(SpiId),
    Lpi { id: LpiId, target: GicVcpuId },
}

/// Upper bound on the retirements one CPU-interface merge can decode beyond the
/// list-register sweep.
///
/// The virtual EOI count is the five-bit `ICH_HCR_EL2.EOIcount` field, and each
/// of those EOIs retires at most one active delivery.
const MAX_VIRTUAL_EOI_RETIREMENTS: usize = 31;

/// One decoded retirement per list register, one per virtual EOI, and one for a
/// trapped deactivation applied in the same batch.
const MAX_RETIREMENTS: usize = 2 * MAX_LIST_REGISTERS + MAX_VIRTUAL_EOI_RETIREMENTS + 1;

/// Fixed-capacity batch of decoded CPU-interface retirements.
///
/// The owner creates it on the stack inside the CPU-pinned load/save path, so a
/// merge neither allocates nor frees heap storage while the canonical raw lock
/// is held. The binding still runs every callback after it releases that lock.
pub(crate) struct RetirementBatch {
    slots: [Option<DeliveryRetirement>; MAX_RETIREMENTS],
    len: usize,
}

impl RetirementBatch {
    pub(super) fn new() -> Self {
        Self {
            slots: core::array::from_fn(|_| None),
            len: 0,
        }
    }

    /// Appends one decoded retirement.
    ///
    /// The array length is a structural upper bound on what one merge can
    /// decode, so a push never has to drop a retirement.
    pub(super) fn push(&mut self, retirement: DeliveryRetirement) {
        self.slots[self.len] = Some(retirement);
        self.len += 1;
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Consumes completed effects while preserving any failed obligations.
    pub(super) fn complete(
        &mut self,
        mut complete: impl FnMut(&mut DeliveryRetirement) -> VgicResult,
    ) -> VgicResult {
        for slot in &mut self.slots[..self.len] {
            if let Some(retirement) = slot {
                complete(retirement)?;
                *slot = None;
            }
        }
        Ok(())
    }
}

/// Allocation-free failure of one assigned-physical-SPI record.
///
/// The physical acknowledgement path is reachable from a hard IRQ while the
/// caller still holds its own delivery gate, so it must not build a
/// [`VgicError`] diagnostic there. Every field is `Copy`, and callers release
/// the gate before they format this value.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PhysicalRecordFailure {
    /// The guest SPI has no canonical physical binding.
    #[error("assigned physical SPI {spi:?} has no physical binding")]
    NoBinding {
        /// Guest SPI without a physical binding.
        spi: SpiId,
    },
    /// The physical binding is being released.
    #[error("assigned physical SPI {spi:?} is being released")]
    Releasing {
        /// Guest SPI whose binding is retiring.
        spi: SpiId,
    },
    /// The binding targets a different guest interrupt.
    #[error("physical binding for guest interrupt {guest:?} cannot deliver SPI {spi:?}")]
    BindingMismatch {
        /// Guest SPI being acknowledged.
        spi: SpiId,
        /// Guest interrupt the binding actually targets.
        guest: IntId,
    },
    /// The preallocated acknowledgement slot is missing.
    #[error("assigned physical SPI {spi:?} has no preallocated acknowledgement state")]
    Unacknowledged {
        /// Guest SPI without acknowledgement state.
        spi: SpiId,
    },
    /// The target vCPU has no attached Redistributor.
    #[error("assigned physical SPI {spi:?} targets detached vCPU {vcpu:?}")]
    DetachedTarget {
        /// Guest SPI being acknowledged.
        spi: SpiId,
        /// vCPU whose Redistributor is missing.
        vcpu: GicVcpuId,
    },
    /// The SPI is outside the configured Distributor range.
    #[error("assigned physical SPI {spi:?} is outside the Distributor range")]
    InvalidSpi {
        /// Guest SPI rejected by the Distributor.
        spi: SpiId,
    },
    /// The preallocated delivery queue has no slot.
    #[error("vCPU {vcpu:?} has no preallocated delivery slot for assigned physical SPI {spi:?}")]
    QueueFull {
        /// Guest SPI that could not be staged.
        spi: SpiId,
        /// vCPU whose delivery queue is full.
        vcpu: GicVcpuId,
    },
}

impl PhysicalRecordFailure {
    /// Converts this failure into the public typed error without allocating.
    ///
    /// The conversion is reachable while the caller still holds its delivery
    /// gate, so both the failure and the resulting [`VgicError`] carry only
    /// `Copy` facts.
    pub(crate) fn into_vgic_error(self) -> VgicError {
        match self {
            Self::NoBinding { spi } => VgicError::NativeState {
                operation: "forward physical SPI",
                vcpu: None,
                intid: Some(IntId::Spi(spi)),
                reason: "the guest SPI has no physical binding",
                kind: crate::StateErrorKind::NotFound,
                detail: crate::NativeStateDetail::None,
            },
            Self::Releasing { spi } => VgicError::NativeState {
                operation: "forward physical SPI",
                vcpu: None,
                intid: Some(IntId::Spi(spi)),
                reason: "the physical binding is being released",
                kind: crate::StateErrorKind::InvalidState,
                detail: crate::NativeStateDetail::None,
            },
            Self::BindingMismatch { spi, guest } => VgicError::NativeState {
                operation: "forward physical SPI",
                vcpu: None,
                intid: Some(guest),
                reason: "the physical binding cannot deliver this guest interrupt",
                kind: crate::StateErrorKind::InvalidState,
                detail: crate::NativeStateDetail::InterruptMismatch {
                    requested: IntId::Spi(spi),
                    owned: guest,
                },
            },
            Self::Unacknowledged { spi } => VgicError::NativeState {
                operation: "forward physical SPI",
                vcpu: None,
                intid: Some(IntId::Spi(spi)),
                reason: "the physical binding has no preallocated acknowledgement state",
                kind: crate::StateErrorKind::InvalidState,
                detail: crate::NativeStateDetail::None,
            },
            Self::DetachedTarget { spi, vcpu } => VgicError::NativeState {
                operation: "forward physical SPI",
                vcpu: Some(vcpu.raw()),
                intid: Some(IntId::Spi(spi)),
                reason: "the target vCPU has no attached Redistributor",
                kind: crate::StateErrorKind::NotFound,
                detail: crate::NativeStateDetail::None,
            },
            Self::InvalidSpi { spi } => VgicError::InvalidIntId { raw: spi.raw() },
            Self::QueueFull { spi, vcpu } => VgicError::DeliveryQueueFull {
                vcpu: vcpu.raw(),
                intid: IntId::Spi(spi),
            },
        }
    }
}

/// Allocation-free failure of one decoded LPI delivery.
///
/// The task-side LPI apply runs while the canonical raw lock is held, so it
/// reports field values rather than formatting a diagnostic there. Callers
/// format this value after they release the guard.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LpiDeliveryFailure {
    /// The target vCPU has no attached Redistributor.
    Detached {
        /// Detached target.
        vcpu: GicVcpuId,
    },
    /// The LPI record was never materialized in task context.
    Unprepared {
        /// Target vCPU.
        vcpu: GicVcpuId,
        /// Unmaterialized LPI.
        lpi: LpiId,
    },
    /// No preallocated delivery slot was available.
    QueueFull {
        /// Target vCPU.
        vcpu: GicVcpuId,
        /// LPI that could not be queued.
        lpi: LpiId,
    },
}

impl LpiDeliveryFailure {
    /// Converts this failure into the public typed error without allocating.
    pub(super) fn into_vgic_error(self) -> VgicError {
        match self {
            Self::Detached { vcpu } => VgicError::NativeState {
                operation: "deliver LPI",
                vcpu: Some(vcpu.raw()),
                intid: None,
                reason: "the target vCPU has no attached Redistributor",
                kind: crate::StateErrorKind::NotFound,
                detail: crate::NativeStateDetail::None,
            },
            Self::Unprepared { vcpu, lpi } => VgicError::NativeState {
                operation: "deliver LPI",
                vcpu: Some(vcpu.raw()),
                intid: Some(IntId::Lpi(lpi)),
                reason: "the LPI record is not materialized",
                kind: crate::StateErrorKind::InvalidState,
                detail: crate::NativeStateDetail::None,
            },
            Self::QueueFull { vcpu, lpi } => VgicError::DeliveryQueueFull {
                vcpu: vcpu.raw(),
                intid: IntId::Lpi(lpi),
            },
        }
    }
}

/// Allocation-free failure of one CPU-interface load/save/refill.
///
/// The CPU-pinned merge and refill path runs while the canonical raw lock is
/// held, including with IRQs disabled, so it must not build a diagnostic string
/// there. Every field is `Copy`; the binding formats this value after it
/// releases the guard.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LoadPathFailure {
    /// The vCPU has no attached Redistributor.
    RedistributorMissing {
        /// Detached vCPU.
        vcpu: GicVcpuId,
        /// Operation requiring the Redistributor.
        operation: &'static str,
    },
    /// The vCPU has no loaded CPU interface for the operation.
    #[cfg(any(test, feature = "host-test"))]
    CpuInterfaceNotLoaded {
        /// vCPU whose CPU interface is idle.
        vcpu: GicVcpuId,
        /// Interrupt being deactivated.
        intid: IntId,
        /// Operation requiring a loaded CPU interface.
        operation: &'static str,
    },
    /// The vCPU still has a loaded or retiring CPU interface.
    CpuInterfaceStillLoaded {
        /// vCPU whose CPU interface is still active.
        vcpu: GicVcpuId,
        /// Interrupt being deactivated.
        intid: IntId,
        /// Operation requiring an idle CPU interface.
        operation: &'static str,
    },
    /// The LPI record was never materialized in task context.
    UnpreparedLpi {
        /// Target vCPU.
        vcpu: GicVcpuId,
        /// Unmaterialized LPI.
        lpi: LpiId,
    },
    /// A typed INTID had the wrong class for the operation.
    WrongIntIdClass {
        /// Rejected typed INTID.
        intid: IntId,
        /// Operation requiring another class.
        operation: &'static str,
    },
    /// A raw INTID was outside the configured Distributor range.
    InvalidSpi {
        /// Rejected SPI.
        spi: SpiId,
    },
    /// A delivered list register changed its backing while loaded.
    BackingChanged {
        /// Interrupt whose backing changed.
        intid: IntId,
        /// Backing observed in canonical state.
        from: ListRegisterBacking,
        /// Backing observed from the hardware save.
        to: ListRegisterBacking,
    },
    /// A physical deactivation names an interrupt without an owned binding.
    DeactivateWithoutBinding {
        /// Interrupt being deactivated.
        intid: IntId,
    },
    /// A physical LR named a host interrupt the binding does not own.
    PhysicalHostMismatch {
        /// Interrupt being deactivated.
        intid: IntId,
        /// Host interrupt named by the list register.
        host: PhysicalIrqId,
        /// Host interrupt owned by the binding.
        owned: PhysicalIrqId,
    },
    /// A list-register synchronize step rejected the observed slot.
    ListRegister(ListRegisterFailure),
    /// A list-register refill rejected a queued delivery.
    Refill(RefillFailure),
    /// A native trap-path lookup rejected the observed state.
    NativeState {
        /// Operation that failed.
        operation: &'static str,
        /// vCPU whose state was involved.
        vcpu: usize,
        /// Interrupt involved, when the failure names one.
        intid: Option<IntId>,
        /// Static rejection reason.
        reason: &'static str,
    },
    /// A physical-spi record step failed.
    Physical(PhysicalRecordFailure),
}

impl LoadPathFailure {
    /// Converts this failure into the public typed error without allocating.
    ///
    /// This runs on the CPU-pinned load/save/refill path, so both the failure
    /// and the resulting [`VgicError`] carry only `Copy` facts.
    pub(super) fn into_vgic_error(self) -> VgicError {
        match self {
            Self::RedistributorMissing { vcpu, operation } => VgicError::NativeState {
                operation,
                vcpu: Some(vcpu.raw()),
                intid: None,
                reason: "the vCPU has no attached Redistributor",
                kind: crate::StateErrorKind::NotFound,
                detail: crate::NativeStateDetail::None,
            },
            #[cfg(any(test, feature = "host-test"))]
            Self::CpuInterfaceNotLoaded {
                vcpu,
                intid,
                operation,
            } => VgicError::NativeState {
                operation,
                vcpu: Some(vcpu.raw()),
                intid: Some(intid),
                reason: "the vCPU has no loaded CPU interface",
                kind: crate::StateErrorKind::InvalidState,
                detail: crate::NativeStateDetail::None,
            },
            Self::CpuInterfaceStillLoaded {
                vcpu,
                intid,
                operation,
            } => VgicError::NativeState {
                operation,
                vcpu: Some(vcpu.raw()),
                intid: Some(intid),
                reason: "the vCPU still has a loaded or retiring CPU interface",
                kind: crate::StateErrorKind::InvalidState,
                detail: crate::NativeStateDetail::None,
            },
            Self::UnpreparedLpi { vcpu, lpi } => VgicError::NativeState {
                operation: "access LPI state",
                vcpu: Some(vcpu.raw()),
                intid: Some(IntId::Lpi(lpi)),
                reason: "the LPI record is not materialized",
                kind: crate::StateErrorKind::InvalidState,
                detail: crate::NativeStateDetail::None,
            },
            Self::WrongIntIdClass { intid, operation } => {
                VgicError::WrongIntIdClass { intid, operation }
            }
            Self::InvalidSpi { spi } => VgicError::InvalidIntId { raw: spi.raw() },
            Self::BackingChanged { intid, from, to } => VgicError::NativeState {
                operation: "synchronize CPU interface",
                vcpu: None,
                intid: Some(intid),
                reason: "the list-register backing changed while it was loaded",
                kind: crate::StateErrorKind::InvalidState,
                detail: crate::NativeStateDetail::BackingMismatch {
                    owned: from,
                    observed: to,
                },
            },
            Self::DeactivateWithoutBinding { intid } => VgicError::NativeState {
                operation: "deactivate physical interrupt",
                vcpu: None,
                intid: Some(intid),
                reason: "the hardware-backed list register has no owned physical binding",
                kind: crate::StateErrorKind::InvalidState,
                detail: crate::NativeStateDetail::None,
            },
            Self::PhysicalHostMismatch { intid, host, owned } => VgicError::NativeState {
                operation: "deactivate physical interrupt",
                vcpu: None,
                intid: Some(intid),
                reason: "the list register names a host interrupt the binding does not own",
                kind: crate::StateErrorKind::InvalidState,
                detail: crate::NativeStateDetail::HostMismatch {
                    owned,
                    observed: host,
                },
            },
            Self::ListRegister(failure) => failure.into_vgic_error(),
            Self::Refill(failure) => failure.into_vgic_error(),
            Self::NativeState {
                operation,
                vcpu,
                intid,
                reason,
            } => VgicError::NativeState {
                operation,
                vcpu: Some(vcpu),
                intid,
                reason,
                kind: crate::StateErrorKind::InvalidState,
                detail: crate::NativeStateDetail::None,
            },
            Self::Physical(failure) => failure.into_vgic_error(),
        }
    }
}

impl From<ListRegisterFailure> for LoadPathFailure {
    fn from(failure: ListRegisterFailure) -> Self {
        Self::ListRegister(failure)
    }
}

impl From<RefillFailure> for LoadPathFailure {
    fn from(failure: RefillFailure) -> Self {
        Self::Refill(failure)
    }
}

impl From<PhysicalRecordFailure> for LoadPathFailure {
    fn from(failure: PhysicalRecordFailure) -> Self {
        Self::Physical(failure)
    }
}

impl From<LoadPathFailure> for VgicError {
    /// Collapses a load-path failure into the public typed error.
    ///
    /// The conversion allocates nothing: both the failure and every resulting
    /// [`VgicError`] variant carry only `Copy` facts. The GICv3 CPU-pinned and
    /// GICv2 trap load/save/refill paths release the canonical raw guard before
    /// they reach this conversion.
    fn from(failure: LoadPathFailure) -> Self {
        failure.into_vgic_error()
    }
}

impl ControllerState {
    pub(super) fn queue_pending_spis_for_vcpu(
        &mut self,
        vcpu: GicVcpuId,
        config: &ControllerConfig,
    ) -> VgicResult {
        if !self.distributor.enabled() {
            return Ok(());
        }
        for raw in 32..config.spi_limit() {
            let spi = SpiId::new(raw)?;
            let deliverable = self.distributor.interrupt(spi)?.deliverable();
            if self.has_software_backing(spi, config)
                && deliverable
                && self.spi_target(spi)? == Some(vcpu)
            {
                // The new binding is not published yet; its first load will
                // consume this queue without a separate wake.
                let _ = self.queue_spi_if_deliverable(spi)?;
            }
        }
        Ok(())
    }

    pub(super) fn queue_spi_if_deliverable(
        &self,
        spi: SpiId,
    ) -> VgicResult<Option<Arc<dyn GicV3VcpuWake>>> {
        Ok(reconcile_spi(&self.distributor, &self.redistributors, spi)?.map(|(_, wake)| wake))
    }

    fn spi_target(&self, spi: SpiId) -> VgicResult<Option<GicVcpuId>> {
        let irq = self.distributor.interrupt(spi)?;
        Ok(spi_target(
            &self.redistributors,
            irq.route(),
            irq.cpu_target_mask(),
        ))
    }
}

impl ControllerInner {
    fn vcpu_state(
        &self,
        vcpu: GicVcpuId,
        operation: &'static str,
    ) -> VgicResult<VcpuInterruptGuard<'_>> {
        self.vcpus
            .get(vcpu)
            .ok_or_else(|| missing_redistributor(vcpu, operation))
    }

    /// Applies one decoded LPI delivery effect.
    ///
    /// Reports a `Copy` [`LpiDeliveryFailure`] when the target has no
    /// Redistributor or the record was never materialized, so a raw-guard
    /// caller never formats an error message while canonical state is held.
    pub(super) fn set_lpi_pending(
        &self,
        target: GicVcpuId,
        lpi: LpiId,
        pending: bool,
    ) -> Result<Option<Arc<dyn GicV3VcpuWake>>, LpiDeliveryFailure> {
        let record = self.lpi_record(target, lpi)?;
        {
            let mut record = record.lock_irqsave();
            if pending {
                record.target = target;
                record.interrupt.pulse();
            } else {
                record.interrupt.set_pending(false);
            }
        }
        Ok(self.reconcile_lpi(lpi, &record)?.map(|(_, wake)| wake))
    }

    pub(super) fn move_lpi(
        &self,
        target: GicVcpuId,
        lpi: LpiId,
    ) -> Result<Option<Arc<dyn GicV3VcpuWake>>, LpiDeliveryFailure> {
        let record = self.lpi_record(target, lpi)?;
        record.lock_irqsave().target = target;
        Ok(self.reconcile_lpi(lpi, &record)?.map(|(_, wake)| wake))
    }

    fn lpi_record(
        &self,
        target: GicVcpuId,
        lpi: LpiId,
    ) -> Result<Arc<ax_sync::RawSpinLock<LpiRecord>>, LpiDeliveryFailure> {
        let state = self
            .vcpus
            .get(target)
            .ok_or(LpiDeliveryFailure::Detached { vcpu: target })?;
        state
            .lpi(lpi)
            .cloned()
            .ok_or(LpiDeliveryFailure::Unprepared { vcpu: target, lpi })
    }

    fn reconcile_lpi(
        &self,
        lpi: LpiId,
        record: &ax_sync::RawSpinLock<LpiRecord>,
    ) -> Result<Option<DeliveryWake>, LpiDeliveryFailure> {
        let intid = IntId::Lpi(lpi);
        let owner = record.lock_irqsave().owner;
        if let Some(owner) = owner
            && let Some(mut state) = self.vcpus.get(owner)
        {
            let mut record = record.lock_irqsave();
            if record.owner == Some(owner) {
                if record.target == owner && state.lpis_enabled() && record.interrupt.pending() {
                    state
                        .queue(intid, TriggerMode::Edge, record.interrupt.priority())
                        .map_err(|_| LpiDeliveryFailure::QueueFull { vcpu: owner, lpi })?;
                    return Ok(Some((owner, state.wake())));
                }
                if state.phase == CpuInterfacePhase::Loaded && state.has_delivery(intid) {
                    if !record.interrupt.pending() {
                        state.withdraw_pending_delivery(intid, true);
                    }
                    return Ok(Some((owner, state.wake())));
                }
                if state.take_pending_delivery(intid).is_some() {
                    record.interrupt.cancel_inflight();
                }
                if state.has_delivery(intid) {
                    return Ok(Some((owner, state.wake())));
                }
                record.owner = None;
            }
        }
        let target = record.lock_irqsave().target;
        let Some(mut state) = self.vcpus.get(target) else {
            return Err(LpiDeliveryFailure::Detached { vcpu: target });
        };
        let mut record = record.lock_irqsave();
        if record.target != target
            || record.owner.is_some_and(|owner| owner != target)
            || !state.lpis_enabled()
            || !record.interrupt.pending()
        {
            return Ok(None);
        }
        state
            .queue(intid, TriggerMode::Edge, record.interrupt.priority())
            .map_err(|_| LpiDeliveryFailure::QueueFull { vcpu: target, lpi })?;
        record.owner = Some(target);
        Ok(Some((target, state.wake())))
    }

    pub(super) fn interrupt_state(
        &self,
        vcpu: Option<GicVcpuId>,
        intid: IntId,
    ) -> VgicResult<InterruptState> {
        match intid {
            IntId::Spi(spi) => self.distributor.state(spi),
            IntId::Sgi(_) | IntId::Ppi(_) => Ok(self
                .vcpu_state(
                    require_vcpu(vcpu, intid, "query private interrupt")?,
                    "query private interrupt",
                )?
                .private(intid)?
                .state()),
            IntId::Lpi(lpi) => {
                let vcpu = require_vcpu(vcpu, intid, "query LPI")?;
                self.vcpu_state(vcpu, "query LPI")?
                    .lpi(lpi)
                    .map(|record| record.lock_irqsave().interrupt.state())
                    .ok_or(VgicError::NativeState {
                        operation: "query LPI",
                        vcpu: Some(vcpu.raw()),
                        intid: Some(IntId::Lpi(lpi)),
                        reason: "the LPI record is not materialized",
                        kind: crate::StateErrorKind::InvalidState,
                        detail: crate::NativeStateDetail::None,
                    })
            }
        }
    }
}

/// Reconciles at most the existing owner and the selected target. The
/// architectural record remains the source of truth during either handoff.
pub(super) fn reconcile_spi(
    distributor: &DistributorState,
    vcpus: &VcpuInterrupts,
    spi: SpiId,
) -> VgicResult<Option<DeliveryWake>> {
    let intid = IntId::Spi(spi);
    let owner = distributor.interrupt(spi)?.delivery_owner;
    if let Some(owner) = owner
        && let Some(mut state) = vcpus.get(owner)
    {
        let mut irq = distributor.interrupt(spi)?;
        if irq.delivery_owner == Some(owner) {
            let target = spi_target(vcpus, irq.route(), irq.cpu_target_mask());
            let enabled = irq.enabled() && distributor.enabled();
            let keep = enabled && irq.pending() && target == Some(owner);
            if keep {
                if irq.deliverable() {
                    state.queue(intid, irq.trigger(), irq.priority())?;
                }
                return Ok(Some((owner, state.wake())));
            }
            if state.phase == CpuInterfacePhase::Loaded && state.has_delivery(intid) {
                if !irq.pending() {
                    state.withdraw_pending_delivery(intid, true);
                }
                return Ok(Some((owner, state.wake())));
            }
            if state.take_pending_delivery(intid).is_some() {
                irq.cancel_inflight();
            }
            if state.has_delivery(intid) {
                // Active and ActivePending are still owned by this vCPU.
                return Ok(Some((owner, state.wake())));
            }
            irq.delivery_owner = None;
        }
    }
    let target = {
        let irq = distributor.interrupt(spi)?;
        if !irq.enabled() || !distributor.enabled() || !irq.deliverable() {
            return Ok(None);
        }
        spi_target(vcpus, irq.route(), irq.cpu_target_mask())
    };
    let Some(target) = target else {
        return Ok(None);
    };
    let Some(mut state) = vcpus.get(target) else {
        return Ok(None);
    };
    let mut irq = distributor.interrupt(spi)?;
    if spi_target(vcpus, irq.route(), irq.cpu_target_mask()) != Some(target)
        || irq.delivery_owner.is_some_and(|owner| owner != target)
        || !irq.enabled()
        || !distributor.enabled()
        || !irq.deliverable()
        || matches!(irq.backing, Some(SpiBacking::Physical(_)))
    {
        // A concurrent configuration or owner transaction is responsible for
        // publishing against the new state. Never spin with IRQs disabled.
        return Ok(None);
    }
    state.queue(intid, irq.trigger(), irq.priority())?;
    irq.delivery_owner = Some(target);
    Ok(Some((target, state.wake())))
}

impl GicV3Native {
    fn repend(&self, vcpu: GicVcpuId, repend: &Repend) -> VgicResult {
        let destination = match *repend {
            Repend::Spi(spi) => reconcile_spi(&self.inner.distributor, &self.inner.vcpus, spi)?,
            Repend::Lpi { id, target } => {
                let record = self
                    .inner
                    .lpi_record(target, id)
                    .map_err(LpiDeliveryFailure::into_vgic_error)?;
                self.inner
                    .reconcile_lpi(id, &record)
                    .map_err(LpiDeliveryFailure::into_vgic_error)?
            }
        };
        if let Some((target, wake)) = destination
            && target != vcpu
        {
            wake.wake()?;
        }
        Ok(())
    }

    pub(super) fn retire_saved_interrupt(
        &self,
        vcpu: GicVcpuId,
        intid: IntId,
        operation: &'static str,
        retire: impl FnOnce(
            &mut VcpuDelivery<'_>,
        ) -> Result<Option<DeliveryRetirement>, LoadPathFailure>,
    ) -> VgicResult {
        let retired = self
            .delivery(vcpu, operation)
            .and_then(|mut delivery| {
                if delivery.state.phase != CpuInterfacePhase::Idle {
                    return Err(LoadPathFailure::CpuInterfaceStillLoaded {
                        vcpu,
                        intid,
                        operation,
                    });
                }
                let retired = retire(&mut delivery)?;
                if retired.is_some() {
                    delivery.state.phase = CpuInterfacePhase::Retiring;
                }
                Ok(retired)
            })
            .map_err(LoadPathFailure::into_vgic_error)?;
        let Some(retired) = retired else {
            return Ok(());
        };
        let mut retirements = RetirementBatch::new();
        retirements.push(retired);
        let completion = retirements.complete(|retirement| self.apply_retirement(vcpu, retirement));
        let mut state = self.local_state(vcpu, "finish saved interrupt retirement")?;
        match completion {
            Ok(()) => state.phase = CpuInterfacePhase::Idle,
            Err(_) => {
                state.fault_retirements = Some(retirements);
                state.phase = CpuInterfacePhase::Faulted;
            }
        }
        completion
    }

    pub(super) fn apply_retirement(
        &self,
        vcpu: GicVcpuId,
        retirement: &mut DeliveryRetirement,
    ) -> VgicResult {
        match retirement {
            DeliveryRetirement::Emulated { intid, repend } => {
                let result = crate::backend_result(
                    self.inner.backend.retire_emulated_interrupt(vcpu, *intid),
                );
                let queued = repend
                    .as_ref()
                    .map_or(Ok(()), |queued| self.repend(vcpu, queued));
                result.and(queued)
            }
            DeliveryRetirement::Reroute(repend) => self.repend(vcpu, repend),
            DeliveryRetirement::Physical { binding, needs_dir } => {
                if *needs_dir {
                    self.complete_physical_spi(vcpu, *binding)?;
                    *needs_dir = false;
                }
                let IntId::Spi(spi) = binding.guest() else {
                    unreachable!("physical binding belongs to an SPI");
                };
                self.stage_physical_spi(spi, false)
                    .map_err(PhysicalRecordFailure::into_vgic_error)?;
                Ok(())
            }
        }
    }

    pub(super) fn delivery(
        &self,
        vcpu: GicVcpuId,
        operation: &'static str,
    ) -> Result<VcpuDelivery<'_>, LoadPathFailure> {
        #[cfg(feature = "rt-trace")]
        let started = self.inner.backend.trace_counter();
        let state = self
            .inner
            .vcpus
            .get(vcpu)
            .ok_or(LoadPathFailure::RedistributorMissing { vcpu, operation })?;
        #[cfg(feature = "rt-trace")]
        let acquired = self.inner.backend.trace_counter();
        Ok(VcpuDelivery {
            #[cfg(feature = "rt-trace")]
            trace: DeliveryTrace {
                backend: &*self.inner.backend,
                vcpu,
                acquired,
                wait: acquired.wrapping_sub(started),
            },
            vcpu,
            state,
            distributor: &self.inner.distributor,
            vcpus: &self.inner.vcpus,
        })
    }
}

/// One vCPU guard forms the transaction boundary. Shared state is touched
/// only by a delivery whose INTID resolves to an individual shared record.
pub(super) struct VcpuDelivery<'a> {
    pub(super) vcpu: GicVcpuId,
    pub(super) state: VcpuInterruptGuard<'a>,
    #[cfg(feature = "rt-trace")]
    trace: DeliveryTrace<'a>,
    pub(super) distributor: &'a DistributorState,
    vcpus: &'a VcpuInterrupts,
}

#[cfg(feature = "rt-trace")]
struct DeliveryTrace<'a> {
    backend: &'a dyn crate::GicV3Backend,
    vcpu: GicVcpuId,
    acquired: u64,
    wait: u64,
}

#[cfg(feature = "rt-trace")]
impl Drop for DeliveryTrace<'_> {
    fn drop(&mut self) {
        let hold = self.backend.trace_counter().wrapping_sub(self.acquired);
        self.backend.trace_vcpu_lock(self.vcpu, self.wait, hold);
    }
}

#[cfg(feature = "rt-trace")]
struct SharedIrqTrace<'a> {
    backend: &'a dyn crate::GicV3Backend,
    intid: IntId,
    acquired: u64,
    wait: u64,
}

#[cfg(feature = "rt-trace")]
impl SharedIrqTrace<'_> {
    fn acquired(backend: &dyn crate::GicV3Backend, intid: IntId, start: u64) -> SharedIrqTrace<'_> {
        let acquired = backend.trace_counter();
        SharedIrqTrace {
            backend,
            intid,
            acquired,
            wait: acquired.wrapping_sub(start),
        }
    }
}

#[cfg(feature = "rt-trace")]
impl Drop for SharedIrqTrace<'_> {
    fn drop(&mut self) {
        let hold = self.backend.trace_counter().wrapping_sub(self.acquired);
        self.backend
            .trace_shared_irq_lock(self.intid, self.wait, hold);
    }
}

impl VcpuDelivery<'_> {
    fn local_irq(
        &mut self,
        intid: IntId,
        operation: &'static str,
    ) -> Result<&mut crate::InterruptRecord, LoadPathFailure> {
        match intid {
            IntId::Sgi(_) | IntId::Ppi(_) => self
                .state
                .private_mut(intid)
                .map_err(|_| LoadPathFailure::WrongIntIdClass { intid, operation }),
            IntId::Spi(_) | IntId::Lpi(_) => {
                Err(LoadPathFailure::WrongIntIdClass { intid, operation })
            }
        }
    }

    fn with_irq<T>(
        &mut self,
        intid: IntId,
        operation: &'static str,
        apply: impl FnOnce(&mut crate::InterruptRecord) -> T,
    ) -> Result<T, LoadPathFailure> {
        match intid {
            IntId::Spi(spi) => self
                .distributor
                .interrupt(spi)
                .map(|mut record| apply(&mut record))
                .map_err(|_| LoadPathFailure::InvalidSpi { spi }),
            IntId::Lpi(id) => {
                let record = self.state.lpi(id).ok_or(LoadPathFailure::UnpreparedLpi {
                    vcpu: self.vcpu,
                    lpi: id,
                })?;
                Ok(apply(&mut record.lock_irqsave().interrupt))
            }
            _ => self.local_irq(intid, operation).map(apply),
        }
    }

    pub(super) fn load(
        &mut self,
        levels: &[(PpiId, bool)],
    ) -> Result<CpuInterfaceSnapshot, LoadPathFailure> {
        if self.state.phase != CpuInterfacePhase::Idle {
            return Err(LoadPathFailure::NativeState {
                operation: "load CPU interface",
                vcpu: self.vcpu.raw(),
                intid: None,
                reason: "the CPU interface is unavailable",
            });
        }
        self.state.set_ppi_levels(levels, false).0?;
        let snapshot = self.refill_snapshot()?;
        self.state.phase = CpuInterfacePhase::Loaded;
        Ok(snapshot)
    }

    pub(super) fn fold_snapshot<const N: usize>(
        &mut self,
        observed: &mut CpuInterfaceSnapshot,
        levels: Option<[(PpiId, bool); N]>,
        retirements: &mut RetirementBatch,
    ) -> Result<(Result<(), LoadPathFailure>, [InterruptState; N]), LoadPathFailure> {
        let loaded = self.state.phase == CpuInterfacePhase::Loaded;
        let samples = levels.as_ref().map_or(Ok(()), |levels| {
            self.state
                .set_ppi_levels(levels, loaded)
                .0
                .map_err(LoadPathFailure::from)
        });
        self.merge_snapshot(observed, retirements)?;
        let observations = levels.map_or([InterruptState::Inactive; N], |levels| {
            levels.map(|(ppi, _)| self.state.ppi_state(ppi))
        });
        Ok((samples, observations))
    }

    /// Merges a compact hardware observation into the canonical CPU interface.
    pub(super) fn merge_snapshot(
        &mut self,
        observed: &mut CpuInterfaceSnapshot,
        retirements: &mut RetirementBatch,
    ) -> Result<(), LoadPathFailure> {
        let old = self.state.cpu_interface();
        let count = old.list_registers().len();
        if observed.list_registers().len() != count {
            return Err(LoadPathFailure::NativeState {
                operation: "synchronize CPU interface",
                vcpu: self.vcpu.raw(),
                intid: None,
                reason: "the backend changed the list register count",
            });
        }
        old.reconcile_withdrawn_pending_snapshot(observed)?;
        // Validate the whole bank before publishing it. A bad final slot must
        // not retire an earlier interrupt or overwrite the saved interface.
        for (prior, live) in old.list_registers().iter().zip(observed.list_registers()) {
            if let (Some(prior), Some(live)) = (prior, live)
                && prior.intid() == live.intid()
                && prior.backing() != live.backing()
            {
                return Err(LoadPathFailure::BackingChanged {
                    intid: live.intid(),
                    from: prior.backing(),
                    to: live.backing(),
                });
            }
        }
        let mut previous = [None; MAX_LIST_REGISTERS];
        previous[..count].copy_from_slice(old.list_registers());
        self.state.cpu_interface_mut().apply_snapshot(observed);
        for (index, old) in previous[..count].iter().enumerate() {
            let new = observed.list_registers()[index];
            if let Some(old) = old
                && new.is_none_or(|new| new.intid() != old.intid())
            {
                let delivery = QueuedDelivery::from_list_register(*old);
                retirements.push(self.retire(delivery, false)?);
            }
            // An unchanged LR can still have a new software route or priority.
            if let Some(new) = new {
                self.fold_resident(index, new, retirements)?;
            }
        }
        let eoi_count = self.state.take_eoi_count();
        for _ in 0..eoi_count {
            let Some(delivery) = self.state.take_next_active_outside() else {
                break;
            };
            retirements.push(self.retire(delivery, true)?);
        }
        Ok(())
    }

    fn fold_resident(
        &mut self,
        index: usize,
        entry: ListRegisterState,
        retirements: &mut RetirementBatch,
    ) -> Result<(), LoadPathFailure> {
        let intid = entry.intid();
        let (state, priority) = if let IntId::Spi(spi) = intid {
            #[cfg(feature = "rt-trace")]
            let started = self.trace.backend.trace_counter();
            let mut record = self
                .distributor
                .interrupt(spi)
                .map_err(|_| LoadPathFailure::InvalidSpi { spi })?;
            #[cfg(feature = "rt-trace")]
            let _timing = SharedIrqTrace::acquired(self.trace.backend, intid, started);
            let state = record.synchronize_inflight(entry.state());
            if state == InterruptState::Pending && entry.backing() == ListRegisterBacking::Software
            {
                let target = spi_target(self.vcpus, record.route(), record.cpu_target_mask());
                if !record.enabled() || !self.distributor.enabled() || target != Some(self.vcpu) {
                    record.cancel_inflight();
                    record.delivery_owner = None;
                    self.state.cpu_interface_mut().list_registers_mut()[index] = None;
                    if record.enabled() && self.distributor.enabled() && target.is_some() {
                        retirements.push(DeliveryRetirement::Reroute(Repend::Spi(spi)));
                    }
                    return Ok(());
                }
            }
            record.delivery_owner = Some(self.vcpu);
            (state, record.priority())
        } else if let IntId::Lpi(lpi) = intid {
            let (state, priority, target) = {
                #[cfg(feature = "rt-trace")]
                let started = self.trace.backend.trace_counter();
                let mut record = self
                    .state
                    .lpi(lpi)
                    .ok_or(LoadPathFailure::UnpreparedLpi {
                        vcpu: self.vcpu,
                        lpi,
                    })?
                    .lock_irqsave();
                #[cfg(feature = "rt-trace")]
                let _timing = SharedIrqTrace::acquired(self.trace.backend, intid, started);
                let state = record.interrupt.synchronize_inflight(entry.state());
                let target = record.target;
                let priority = record.interrupt.priority();
                if state == InterruptState::Pending
                    && (target != self.vcpu || !self.state.lpis_enabled())
                {
                    record.interrupt.cancel_inflight();
                    record.owner = None;
                } else {
                    record.owner = Some(self.vcpu);
                }
                (state, priority, target)
            };
            if state == InterruptState::Pending
                && (target != self.vcpu || !self.state.lpis_enabled())
            {
                self.state.cpu_interface_mut().list_registers_mut()[index] = None;
                if target != self.vcpu {
                    retirements.push(DeliveryRetirement::Reroute(Repend::Lpi { id: lpi, target }));
                }
                return Ok(());
            }
            (state, priority)
        } else {
            let record = self.local_irq(intid, "fold private LR")?;
            (
                record.synchronize_inflight(entry.state()),
                record.priority(),
            )
        };
        self.state
            .update_list_register_state(index, intid, state, priority)?;
        Ok(())
    }

    fn refill_core(&mut self) -> Result<(), LoadPathFailure> {
        #[cfg(feature = "rt-trace")]
        let started = self.trace.backend.trace_counter();
        let refill = self.state.refill_list_registers();
        #[cfg(feature = "rt-trace")]
        self.trace.backend.trace_refill(
            self.vcpu,
            refill.examined,
            refill.loaded().count(),
            refill.spilled_pending().count(),
            self.trace.backend.trace_counter().wrapping_sub(started),
        );
        for intid in refill.spilled_pending() {
            self.with_irq(
                intid,
                "spill interrupt",
                crate::InterruptRecord::cancel_inflight,
            )?;
        }
        for intid in refill.loaded() {
            self.mark_inflight(intid)?;
        }
        Ok(())
    }

    pub(super) fn refill_snapshot(&mut self) -> Result<CpuInterfaceSnapshot, LoadPathFailure> {
        self.refill_core()?;
        Ok(self.state.cpu_interface().snapshot())
    }

    pub(super) fn rollback_load(&mut self) -> Result<(), LoadPathFailure> {
        let spilled = self.state.spill_cpu_interface();
        for intid in spilled.iter().flatten().copied() {
            self.with_irq(
                intid,
                "roll back CPU interface",
                crate::InterruptRecord::cancel_inflight,
            )?;
        }
        Ok(())
    }

    pub(super) fn mark_inflight(&mut self, intid: IntId) -> Result<(), LoadPathFailure> {
        if let IntId::Spi(spi) = intid {
            let mut record = self
                .distributor
                .interrupt(spi)
                .map_err(|_| LoadPathFailure::InvalidSpi { spi })?;
            record.delivery_owner = Some(self.vcpu);
            record.mark_inflight();
            Ok(())
        } else {
            self.with_irq(
                intid,
                "mark interrupt in flight",
                crate::InterruptRecord::mark_inflight,
            )
        }
    }

    pub(super) fn synchronize_inflight(
        &mut self,
        intid: IntId,
        state: InterruptState,
    ) -> Result<InterruptState, LoadPathFailure> {
        self.with_irq(intid, "synchronize interrupt state", |irq| {
            irq.synchronize_inflight(state)
        })
    }

    pub(super) fn deactivate(
        &mut self,
        intid: IntId,
    ) -> Result<Option<DeliveryRetirement>, LoadPathFailure> {
        self.state
            .take_active_delivery(intid)
            .map(|delivery| self.retire(delivery, true))
            .transpose()
    }

    fn retire(
        &mut self,
        delivery: QueuedDelivery,
        explicit: bool,
    ) -> Result<DeliveryRetirement, LoadPathFailure> {
        let intid = delivery.intid();
        let finish = |record: &mut crate::InterruptRecord| {
            if explicit {
                let pending = delivery.state() == InterruptState::ActivePending
                    && delivery.backing() == ListRegisterBacking::Software;
                record.deactivate_inflight(pending);
            } else {
                record.finish_inflight();
            }
            record.deliverable()
        };
        if let IntId::Spi(spi) = intid {
            let mut record = self
                .distributor
                .interrupt(spi)
                .map_err(|_| LoadPathFailure::InvalidSpi { spi })?;
            let retirement = match delivery.backing() {
                ListRegisterBacking::Software => {
                    let repend = finish(&mut record).then_some(Repend::Spi(spi));
                    DeliveryRetirement::Emulated { intid, repend }
                }
                ListRegisterBacking::Physical(host) => {
                    let Some(SpiBacking::Physical(binding)) = record.backing else {
                        return Err(LoadPathFailure::DeactivateWithoutBinding { intid });
                    };
                    if binding.host() != host || binding.target() != self.vcpu {
                        return Err(LoadPathFailure::PhysicalHostMismatch {
                            intid,
                            host,
                            owned: binding.host(),
                        });
                    }
                    finish(&mut record);
                    DeliveryRetirement::Physical {
                        binding,
                        needs_dir: explicit,
                    }
                }
            };
            record.delivery_owner = None;
            Ok(retirement)
        } else if let IntId::Lpi(lpi) = intid {
            let mut record = self
                .state
                .lpi(lpi)
                .ok_or(LoadPathFailure::UnpreparedLpi {
                    vcpu: self.vcpu,
                    lpi,
                })?
                .lock_irqsave();
            let target = record.target;
            let repend = finish(&mut record.interrupt).then_some(Repend::Lpi { id: lpi, target });
            record.owner = None;
            Ok(DeliveryRetirement::Emulated { intid, repend })
        } else {
            if delivery.backing() != ListRegisterBacking::Software {
                return Err(LoadPathFailure::WrongIntIdClass {
                    intid,
                    operation: "retire physical delivery",
                });
            }
            let record = self.local_irq(intid, "retire local delivery")?;
            let repend = finish(record);
            let priority = record.priority();
            if repend {
                self.state
                    .requeue_software(intid, delivery.maintenance_on_eoi(), priority)?;
            }
            Ok(DeliveryRetirement::Emulated {
                intid,
                repend: None,
            })
        }
    }
}

fn spi_target(
    vcpus: &VcpuInterrupts,
    route: Option<crate::GicAffinity>,
    cpu_target_mask: Option<u8>,
) -> Option<GicVcpuId> {
    if let Some(mask) = cpu_target_mask {
        vcpus
            .ids()
            .find(|vcpu| vcpu.raw() < 8 && mask & (1 << vcpu.raw()) != 0)
    } else if let Some(route) = route {
        vcpus
            .ids()
            .find(|&vcpu| vcpus.affinity(vcpu) == Some(route))
    } else {
        vcpus.ids().next()
    }
}

fn require_vcpu(
    vcpu: Option<GicVcpuId>,
    intid: IntId,
    operation: &'static str,
) -> VgicResult<GicVcpuId> {
    vcpu.ok_or(VgicError::NativeState {
        operation,
        vcpu: None,
        intid: Some(intid),
        reason: "a vCPU must be specified",
        kind: crate::StateErrorKind::InvalidInput,
        detail: crate::NativeStateDetail::None,
    })
}

pub(super) fn missing_redistributor(vcpu: GicVcpuId, operation: &'static str) -> VgicError {
    VgicError::NativeState {
        operation,
        vcpu: Some(vcpu.raw()),
        intid: None,
        reason: "the vCPU has no attached Redistributor",
        kind: crate::StateErrorKind::NotFound,
        detail: crate::NativeStateDetail::None,
    }
}
