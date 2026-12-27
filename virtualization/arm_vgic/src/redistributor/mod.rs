//! Per-vCPU GICv3 Redistributor state.

mod delivery;
pub(crate) mod lpi;
mod mmio;

use alloc::{sync::Arc, vec::Vec};

use ax_sync::RawSpinLock;

use self::{
    delivery::{DeliveryIndex, DeliveryStorage},
    lpi::{LpiRecord, LpiSlot},
};
use crate::{
    CpuInterfaceState, GicAffinity, GicV3VcpuWake, GicVcpuId, IntId, InterruptRecord,
    InterruptState, ListRegisterBacking, ListRegisterFailure, ListRegisterState, LpiId,
    PhysicalIrqId, PpiId, Priority, SgiId, SpiId, TriggerMode, VgicError, VgicResult,
    controller::{CpuInterfacePhase, state::RetirementBatch},
    cpu_interface::MAX_LIST_REGISTERS,
};

/// Highest number of entries one [`RefillOutcome`] can report.
///
/// A refill reports at most one entry per list register, so the fixed
/// list-register count bounds both of its output lists.
const MAX_REFILL_OUTCOME: usize = MAX_LIST_REGISTERS;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct QueuedDelivery {
    intid: IntId,
    backing: ListRegisterBacking,
    state: InterruptState,
    maintenance_on_eoi: bool,
}

impl QueuedDelivery {
    const fn software(intid: IntId, trigger: TriggerMode) -> Self {
        Self {
            intid,
            backing: ListRegisterBacking::Software,
            state: InterruptState::Pending,
            maintenance_on_eoi: matches!(trigger, TriggerMode::Level),
        }
    }

    const fn software_with_maintenance(intid: IntId, maintenance_on_eoi: bool) -> Self {
        Self {
            intid,
            backing: ListRegisterBacking::Software,
            state: InterruptState::Pending,
            maintenance_on_eoi,
        }
    }

    const fn physical(intid: IntId, physical: PhysicalIrqId) -> Self {
        Self {
            intid,
            backing: ListRegisterBacking::Physical(physical),
            state: InterruptState::Pending,
            maintenance_on_eoi: false,
        }
    }

    pub(crate) const fn from_list_register(entry: ListRegisterState) -> Self {
        Self {
            intid: entry.intid(),
            backing: entry.backing(),
            state: entry.state(),
            maintenance_on_eoi: entry.maintenance_on_eoi(),
        }
    }

    const fn list_register(self, priority: Priority) -> ListRegisterState {
        match self.backing {
            ListRegisterBacking::Software => ListRegisterState::new_software_with_maintenance(
                self.intid,
                priority,
                self.state,
                self.maintenance_on_eoi,
            ),
            ListRegisterBacking::Physical(physical) => {
                ListRegisterState::new_physical(self.intid, priority, self.state, physical)
            }
        }
    }

    pub(crate) const fn intid(self) -> IntId {
        self.intid
    }

    pub(crate) const fn backing(self) -> ListRegisterBacking {
        self.backing
    }

    pub(crate) const fn state(self) -> InterruptState {
        self.state
    }

    pub(crate) const fn maintenance_on_eoi(self) -> bool {
        self.maintenance_on_eoi
    }

    const fn is_pending_non_active(self) -> bool {
        matches!(self.state, InterruptState::Pending)
    }

    const fn is_active(self) -> bool {
        matches!(
            self.state,
            InterruptState::Active | InterruptState::ActivePending
        )
    }

    fn pend(&mut self) {
        self.state = match self.state {
            InterruptState::Inactive => InterruptState::Pending,
            InterruptState::Active => InterruptState::ActivePending,
            state => state,
        };
    }

    pub(crate) fn set_state(&mut self, state: InterruptState) {
        self.state = state;
    }

    fn clear_pending(&mut self) {
        self.state = match self.state {
            InterruptState::Pending => InterruptState::Inactive,
            InterruptState::ActivePending => InterruptState::Active,
            state => state,
        };
    }
}

/// Result of one list-register refill.
///
/// Both lists hold at most one entry per list register, so they are fixed
/// arrays: a CPU-pinned refill neither allocates nor frees its output.
pub(crate) struct RefillOutcome {
    #[cfg(feature = "rt-trace")]
    pub(crate) examined: usize,
    loaded: [Option<IntId>; MAX_REFILL_OUTCOME],
    spilled_pending: [Option<IntId>; MAX_REFILL_OUTCOME],
}

impl RefillOutcome {
    /// Builds an empty outcome for a refill with nothing to rank.
    fn empty() -> Self {
        Self {
            #[cfg(feature = "rt-trace")]
            examined: 0,
            loaded: [None; MAX_REFILL_OUTCOME],
            spilled_pending: [None; MAX_REFILL_OUTCOME],
        }
    }

    /// Iterates the interrupts this refill moved into list registers.
    pub(crate) fn loaded(&self) -> impl Iterator<Item = IntId> + '_ {
        self.loaded.iter().flatten().copied()
    }

    /// Iterates the in-flight interrupts this refill spilled back to software.
    pub(crate) fn spilled_pending(&self) -> impl Iterator<Item = IntId> + '_ {
        self.spilled_pending.iter().flatten().copied()
    }
}

/// Task-side capacity for LPI records and their stable delivery slots.
pub(crate) struct LpiCapacity {
    records: Vec<LpiSlot>,
    deliveries: DeliveryStorage,
}

/// Storage displaced under the raw guard and freed after unlocking.
pub(crate) type DisplacedLpiStorage = (Vec<LpiSlot>, DeliveryStorage);

/// Allocation-free failure of one list-register refill.
///
/// The CPU-pinned refill runs while the canonical raw lock is held, so it
/// reports the interrupt whose priority source failed rather than formatting a
/// diagnostic there.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RefillFailure {
    /// No preallocated delivery slot was available.
    QueueFull {
        /// Target vCPU.
        vcpu: GicVcpuId,
        /// Interrupt that could not be queued.
        intid: IntId,
    },
}

impl RefillFailure {
    /// Formats this failure for a task-side caller.
    pub(crate) fn into_vgic_error(self) -> VgicError {
        match self {
            Self::QueueFull { vcpu, intid } => VgicError::DeliveryQueueFull {
                vcpu: vcpu.raw(),
                intid,
            },
        }
    }
}

impl From<RefillFailure> for VgicError {
    fn from(failure: RefillFailure) -> Self {
        failure.into_vgic_error()
    }
}

pub(crate) struct VcpuInterruptState {
    vcpu: GicVcpuId,
    affinity: GicAffinity,
    private_interrupts: Vec<InterruptRecord>,
    sgi_sources: [u8; 16],
    /// LPI records, kept sorted by raw INTID.
    ///
    /// LPIs are materialized in task context through [`Self::try_install_lpis`]
    /// before they can be delivered, so the native raw paths only look up
    /// existing records and never grow this vector. Growing it in place would
    /// allocate under the raw lock, so the task side reserves capacity outside
    /// the guard and the in-guard install only moves owned values.
    lpis: Vec<LpiSlot>,
    deliveries: DeliveryIndex,
    /// Reserved independently of software delivery slots. An acknowledged
    /// physical source can wait here while its preceding LR is harvested.
    deferred_physical: Vec<bool>,
    pub(crate) phase: CpuInterfacePhase,
    pub(crate) fault_retirements: Option<RetirementBatch>,
    pub(crate) fault_bank_live: bool,
    cpu_interface: CpuInterfaceState,
    wake: Arc<dyn GicV3VcpuWake>,
    lpis_enabled: bool,
    propbaser: u64,
    pendbaser: u64,
}

impl VcpuInterruptState {
    pub(crate) fn new(
        vcpu: GicVcpuId,
        affinity: GicAffinity,
        list_register_count: usize,
        spi_count: usize,
        priority_bits: u8,
        wake: Arc<dyn GicV3VcpuWake>,
    ) -> VgicResult<Self> {
        let mut private_interrupts = Vec::with_capacity(32);
        for raw in 0..32u32 {
            let intid = IntId::new(raw)?;
            let trigger = if raw < 16 {
                TriggerMode::Edge
            } else {
                TriggerMode::Level
            };
            private_interrupts.push(InterruptRecord::new(intid, trigger));
        }
        Ok(Self {
            vcpu,
            affinity,
            private_interrupts,
            sgi_sources: [0; 16],
            lpis: Vec::new(),
            deliveries: DeliveryIndex::new(spi_count, priority_bits),
            deferred_physical: alloc::vec![false; spi_count],
            phase: CpuInterfacePhase::Idle,
            fault_retirements: None,
            fault_bank_live: false,
            cpu_interface: CpuInterfaceState::new(list_register_count),
            wake,
            lpis_enabled: false,
            propbaser: 0,
            pendbaser: 0,
        })
    }

    pub(crate) const fn affinity(&self) -> GicAffinity {
        self.affinity
    }

    pub(crate) fn wake(&self) -> Arc<dyn GicV3VcpuWake> {
        self.wake.clone()
    }

    pub(crate) fn private(&self, intid: IntId) -> VgicResult<&InterruptRecord> {
        let raw = intid.raw();
        if raw >= 32 {
            return Err(VgicError::WrongIntIdClass {
                intid,
                operation: "access Redistributor private interrupt",
            });
        }
        Ok(&self.private_interrupts[raw as usize])
    }

    pub(crate) fn private_mut(&mut self, intid: IntId) -> VgicResult<&mut InterruptRecord> {
        let raw = intid.raw();
        if raw >= 32 {
            return Err(VgicError::WrongIntIdClass {
                intid,
                operation: "access Redistributor private interrupt",
            });
        }
        Ok(&mut self.private_interrupts[raw as usize])
    }

    /// Materialized LPI-record count.
    pub(crate) fn lpi_record_count(&self) -> usize {
        self.lpis.len()
    }

    /// Current delivery-queue capacity.
    pub(crate) fn delivery_queue_capacity(&self) -> usize {
        self.deliveries.slots()
    }

    /// Whether the LPI record is already materialized.
    pub(crate) fn lpi_prepared(&self, lpi: LpiId) -> bool {
        self.lpi_position(lpi).is_ok()
    }

    /// Sorted lookup is used only for a participating LPI. Every delivery
    /// slot references the same record, including after an ITS target change.
    pub(crate) fn lpi(&self, lpi: LpiId) -> Option<&Arc<RawSpinLock<LpiRecord>>> {
        let index = self.lpi_position(lpi).ok()?;
        Some(&self.lpis[index].1)
    }

    fn lpi_position(&self, lpi: LpiId) -> Result<usize, usize> {
        self.lpis.binary_search_by_key(&lpi, |slot| slot.0)
    }

    pub(crate) const fn lpis_enabled(&self) -> bool {
        self.lpis_enabled
    }

    /// Reserves capacity for `additional` more materialized LPI records and
    /// their delivery slots.
    ///
    /// Allocates, so this is task context only: the caller must not hold the
    /// raw guard. `record_count` and `queue_capacity` are the owning
    /// Redistributor's current values, read under a short raw guard.
    pub(crate) fn reserve_lpi_capacity(
        record_count: usize,
        queue_capacity: usize,
        additional: usize,
    ) -> LpiCapacity {
        LpiCapacity {
            records: Vec::with_capacity(record_count.saturating_add(additional)),
            deliveries: DeliveryStorage::reserve(
                queue_capacity.saturating_add(additional),
                record_count.saturating_add(additional),
            ),
        }
    }

    /// Installs missing LPI records using capacity reserved outside the guard.
    ///
    /// Runs under the raw guard without allocating: it moves the current
    /// growable buffers into the reserved storage and swaps them in, inserting
    /// the missing records in sorted order. The displaced buffers are returned
    /// so the caller drops them after releasing the guard. `None` reports that
    /// a concurrent expansion outgrew the reservation, so the caller
    /// re-reserves and retries.
    pub(crate) fn try_install_lpis(
        &mut self,
        capacity: &mut LpiCapacity,
        new_lpis: &[LpiSlot],
    ) -> Option<DisplacedLpiStorage> {
        let missing = new_lpis
            .iter()
            .filter(|(lpi, _)| self.lpi_position(*lpi).is_err())
            .count();
        if capacity.records.capacity() < self.lpis.len().saturating_add(missing)
            || !self.deliveries.can_install(&capacity.deliveries, missing)
        {
            return None;
        }
        let mut old_records = core::mem::take(&mut self.lpis);
        self.lpis = core::mem::take(&mut capacity.records);
        self.lpis.append(&mut old_records);
        let old_deliveries = self.deliveries.replace_storage(&mut capacity.deliveries);
        for (lpi, record) in new_lpis {
            let Err(position) = self.lpi_position(*lpi) else {
                continue;
            };
            self.lpis.insert(position, (*lpi, record.clone()));
            self.deliveries.install_lpi(*lpi);
        }
        Some((old_records, old_deliveries))
    }

    pub(crate) fn queue_local_if_deliverable(
        &mut self,
        intid: IntId,
    ) -> VgicResult<Option<Arc<dyn GicV3VcpuWake>>> {
        let (deliverable, trigger, priority) = match intid {
            IntId::Sgi(_) | IntId::Ppi(_) => {
                let interrupt = self.private(intid)?;
                (
                    interrupt.deliverable(),
                    interrupt.trigger(),
                    interrupt.priority(),
                )
            }
            IntId::Lpi(_) | IntId::Spi(_) => {
                return Err(VgicError::WrongIntIdClass {
                    intid,
                    operation: "queue private interrupt",
                });
            }
        };
        if !deliverable {
            return Ok(None);
        }
        self.queue(intid, trigger, priority)?;
        Ok(Some(self.wake()))
    }

    pub(crate) fn queue(
        &mut self,
        intid: IntId,
        trigger: TriggerMode,
        priority: Priority,
    ) -> Result<(), RefillFailure> {
        self.queue_delivery(QueuedDelivery::software(intid, trigger), priority)
    }

    pub(crate) fn requeue_software(
        &mut self,
        intid: IntId,
        maintenance_on_eoi: bool,
        priority: Priority,
    ) -> Result<(), RefillFailure> {
        self.queue_delivery(
            QueuedDelivery::software_with_maintenance(intid, maintenance_on_eoi),
            priority,
        )
    }

    /// Reserves the interrupt's delivery slot for this physical activation.
    /// An already resident activation keeps its ownership until harvest.
    pub(crate) fn queue_physical(
        &mut self,
        intid: IntId,
        physical: PhysicalIrqId,
        priority: Priority,
    ) -> VgicResult<bool> {
        stage_delivery(
            &mut self.deliveries,
            &mut self.cpu_interface,
            self.vcpu,
            QueuedDelivery::physical(intid, physical),
            priority,
        )
        .map_err(Into::into)
    }

    pub(crate) fn physical_deferred(&self, spi: SpiId) -> bool {
        self.deferred_physical[(spi.raw() - 32) as usize]
    }

    pub(crate) fn set_physical_deferred(&mut self, spi: SpiId, pending: bool) {
        self.deferred_physical[(spi.raw() - 32) as usize] = pending;
    }

    pub(crate) fn has_physical_delivery(&self, intid: IntId, physical: PhysicalIrqId) -> bool {
        let matches = |candidate_intid, backing| {
            candidate_intid == intid && backing == ListRegisterBacking::Physical(physical)
        };
        self.deliveries
            .get(intid)
            .is_some_and(|delivery| matches(delivery.intid(), delivery.backing()))
            || self
                .cpu_interface
                .list_registers()
                .iter()
                .flatten()
                .any(|entry| matches(entry.intid(), entry.backing()))
    }

    pub(crate) fn remove_physical_delivery(&mut self, intid: IntId, physical: PhysicalIrqId) {
        let matches = |candidate_intid, backing| {
            candidate_intid == intid && backing == ListRegisterBacking::Physical(physical)
        };
        if self
            .deliveries
            .get(intid)
            .is_some_and(|delivery| matches(delivery.intid(), delivery.backing()))
        {
            self.deliveries.remove(intid);
        }
        for slot in self.cpu_interface.list_registers_mut() {
            if slot
                .as_ref()
                .is_some_and(|entry| matches(entry.intid(), entry.backing()))
            {
                *slot = None;
            }
        }
        self.configure_delivery_traps();
    }

    fn queue_delivery(
        &mut self,
        delivery: QueuedDelivery,
        priority: Priority,
    ) -> Result<(), RefillFailure> {
        stage_delivery(
            &mut self.deliveries,
            &mut self.cpu_interface,
            self.vcpu,
            delivery,
            priority,
        )
        .map(drop)
    }

    pub(crate) fn update_pending_priority(&mut self, intid: IntId, new: Priority) -> bool {
        let mut changed = false;
        self.deliveries.update(intid, |delivery, priority| {
            if delivery.is_pending_non_active() && *priority != new {
                *priority = new;
                changed = true;
            }
        });
        for slot in self.cpu_interface.list_registers_mut().iter_mut().flatten() {
            if slot.intid() == intid
                && slot.state() == InterruptState::Pending
                && slot.priority() != new
            {
                *slot = QueuedDelivery::from_list_register(*slot).list_register(new);
                changed = true;
            }
        }
        changed
    }

    pub(crate) fn withdraw_pending_delivery(&mut self, intid: IntId, loaded: bool) -> bool {
        self.deliveries
            .update(intid, |delivery, _| delivery.clear_pending());
        self.cpu_interface.withdraw_pending_delivery(intid, loaded)
    }

    pub(crate) fn pending_count(&self) -> usize {
        self.deliveries.pending()
    }

    pub(crate) fn has_pending_delivery(&self) -> bool {
        self.deliveries.has_pending()
            || self
                .cpu_interface
                .list_registers()
                .iter()
                .flatten()
                .any(|entry| {
                    matches!(
                        entry.state(),
                        InterruptState::Pending | InterruptState::ActivePending
                    )
                })
    }

    pub(crate) fn cpu_interface(&self) -> &CpuInterfaceState {
        &self.cpu_interface
    }

    pub(crate) fn cpu_interface_mut(&mut self) -> &mut CpuInterfaceState {
        &mut self.cpu_interface
    }

    pub(crate) fn replace_cpu_interface(&mut self, state: CpuInterfaceState) {
        self.cpu_interface = state;
    }

    pub(crate) fn update_list_register_state(
        &mut self,
        index: usize,
        intid: IntId,
        state: InterruptState,
        priority: Priority,
    ) -> Result<(), ListRegisterFailure> {
        let Some(slot) = self.cpu_interface.list_registers_mut().get_mut(index) else {
            return Err(ListRegisterFailure::IndexOutOfRange {
                index,
                intid,
                operation: "synchronize CPU interface",
            });
        };
        let entry = slot.as_mut().filter(|entry| entry.intid() == intid).ok_or(
            ListRegisterFailure::IntIdMismatch {
                index,
                intid,
                operation: "synchronize CPU interface",
            },
        )?;
        entry.set_state(state);
        if state == InterruptState::Pending {
            *entry = QueuedDelivery::from_list_register(*entry).list_register(priority);
        }
        Ok(())
    }

    pub(crate) fn refill_list_registers(&mut self) -> RefillOutcome {
        let mut outcome = RefillOutcome::empty();
        if !self.deliveries.is_empty() {
            let lrs = self.cpu_interface.list_registers_mut();
            let mut previous = [None; MAX_LIST_REGISTERS];
            previous[..lrs.len()].copy_from_slice(lrs);
            // Keep resident deliveries ahead of equally-ranked queued ones.
            // Reverse insertion at the front preserves the original LR order.
            for entry in previous.iter().rev().flatten() {
                #[cfg(feature = "rt-trace")]
                {
                    outcome.examined += 1;
                }
                self.deliveries.push(
                    QueuedDelivery::from_list_register(*entry),
                    entry.priority(),
                    true,
                );
            }
            for (slot, loaded) in lrs.iter_mut().zip(&mut outcome.loaded) {
                #[cfg(feature = "rt-trace")]
                {
                    outcome.examined += 1;
                }
                *slot = self.deliveries.pop().map(|(delivery, priority)| {
                    *loaded = Some(delivery.intid());
                    delivery.list_register(priority)
                });
            }
            let spilled = previous.iter().flatten().filter(|entry| {
                entry.state() == InterruptState::Pending
                    && self.deliveries.get(entry.intid()).is_some()
            });
            for (slot, entry) in outcome.spilled_pending.iter_mut().zip(spilled) {
                *slot = Some(entry.intid());
            }
        }
        self.configure_delivery_traps();
        outcome
    }

    /// Restores each resident LR to its own reserved bucket slot.
    pub(crate) fn spill_cpu_interface(&mut self) -> [Option<IntId>; MAX_LIST_REGISTERS] {
        let mut intids = [None; MAX_LIST_REGISTERS];
        for (identity, slot) in intids
            .iter_mut()
            .zip(self.cpu_interface.list_registers_mut())
            .rev()
        {
            if let Some(entry) = slot.take() {
                *identity = Some(entry.intid());
                self.deliveries.push(
                    QueuedDelivery::from_list_register(entry),
                    entry.priority(),
                    true,
                );
            }
        }
        self.configure_delivery_traps();
        intids
    }

    pub(crate) fn take_eoi_count(&mut self) -> usize {
        self.cpu_interface.take_eoi_count()
    }

    pub(crate) fn take_active_delivery(&mut self, intid: IntId) -> Option<QueuedDelivery> {
        for slot in self.cpu_interface.list_registers_mut() {
            if slot
                .as_ref()
                .is_some_and(|entry| entry.intid() == intid && is_active(entry.state()))
            {
                return slot.take().map(QueuedDelivery::from_list_register);
            }
        }
        if self.deliveries.get(intid)?.is_active() {
            self.deliveries.remove(intid)
        } else {
            None
        }
    }

    pub(crate) fn take_next_active_outside(&mut self) -> Option<QueuedDelivery> {
        self.deliveries.pop_active()
    }

    pub(crate) fn highest_pending(&self, priority_mask: Priority) -> Option<(IntId, Priority)> {
        let mut selected = None;
        if let Some((delivery, priority)) = self.deliveries.best_pending() {
            select_pending(&mut selected, delivery.intid(), priority, priority_mask);
        }
        for entry in self
            .cpu_interface
            .list_registers()
            .iter()
            .flatten()
            .filter(|entry| entry.state() == InterruptState::Pending)
        {
            select_pending(
                &mut selected,
                entry.intid(),
                entry.priority(),
                priority_mask,
            );
        }
        selected
    }

    pub(crate) fn has_delivery(&self, intid: IntId) -> bool {
        self.deliveries.get(intid).is_some()
            || self
                .cpu_interface
                .list_registers()
                .iter()
                .flatten()
                .any(|lr| lr.intid() == intid)
    }

    pub(crate) fn take_pending_delivery(&mut self, intid: IntId) -> Option<QueuedDelivery> {
        if self
            .deliveries
            .get(intid)
            .is_some_and(QueuedDelivery::is_pending_non_active)
        {
            let delivery = self.deliveries.remove(intid);
            self.configure_delivery_traps();
            return delivery;
        }
        let index = self
            .cpu_interface
            .list_registers()
            .iter()
            .position(|entry| {
                entry.is_some_and(|entry| {
                    entry.intid() == intid && entry.state() == InterruptState::Pending
                })
            })?;
        let delivery = self.cpu_interface.list_registers_mut()[index]
            .take()
            .map(QueuedDelivery::from_list_register);
        self.configure_delivery_traps();
        delivery
    }

    pub(crate) fn store_active_delivery(
        &mut self,
        mut delivery: QueuedDelivery,
        state: InterruptState,
        priority: Priority,
    ) -> Result<(), RefillFailure> {
        delivery.set_state(state);
        self.queue_delivery(delivery, priority)
    }

    fn configure_delivery_traps(&mut self) {
        let pending_outside_lrs = self.deliveries.pending() != 0;
        let active_outside_lrs = self.deliveries.has_active();
        let active_in_lrs = self
            .cpu_interface
            .list_registers()
            .iter()
            .flatten()
            .any(|entry| {
                matches!(
                    entry.state(),
                    InterruptState::Active | InterruptState::ActivePending
                )
            });
        self.cpu_interface.configure_delivery_traps(
            pending_outside_lrs,
            active_outside_lrs,
            active_outside_lrs || active_in_lrs,
        );
    }

    pub(crate) fn ppi_state(&self, ppi: PpiId) -> InterruptState {
        self.private_interrupts[ppi.raw() as usize].state()
    }

    /// Applies samples to the canonical input and schedules any deliveries.
    /// The owner can publish a wake after releasing the controller guard.
    pub(crate) fn set_ppi_levels(
        &mut self,
        levels: &[(PpiId, bool)],
        cpu_interface_loaded: bool,
    ) -> (Result<(), RefillFailure>, bool) {
        let mut should_wake = false;
        let result = levels.iter().try_for_each(|&(ppi, asserted)| {
            should_wake |= self.set_ppi_level(ppi, asserted, cpu_interface_loaded)?;
            Ok(())
        });
        (result, should_wake)
    }

    fn set_ppi_level(
        &mut self,
        ppi: PpiId,
        asserted: bool,
        cpu_interface_loaded: bool,
    ) -> Result<bool, RefillFailure> {
        let intid = IntId::Ppi(ppi);
        let index = ppi.raw() as usize;
        let interrupt = &mut self.private_interrupts[index];
        let trigger = interrupt.trigger();
        let withdraw = !asserted && trigger == TriggerMode::Level && interrupt.has_delivery_state();
        interrupt.set_level(asserted);

        // Keep a loaded LR's identity until the hardware observation is
        // folded back. A pending level is withdrawn, but an activation
        // already acknowledged by the guest must still be delivered its EOI.
        if withdraw && self.withdraw_pending_delivery(intid, cpu_interface_loaded) {
            self.private_interrupts[index].cancel_inflight();
        }
        if !self.private_interrupts[index].deliverable() {
            return Ok(false);
        }
        self.queue(intid, trigger, self.private_interrupts[index].priority())?;
        Ok(true)
    }

    pub(crate) fn set_ppi_trigger(&mut self, ppi: PpiId, trigger: TriggerMode) {
        self.private_interrupts[ppi.raw() as usize].set_trigger(trigger);
    }

    pub(crate) fn pulse_ppi(&mut self, ppi: PpiId) {
        self.private_interrupts[ppi.raw() as usize].pulse();
    }

    pub(crate) fn pend_sgi(&mut self, source: GicVcpuId, sgi: SgiId) {
        if source.raw() < 8 {
            self.sgi_sources[sgi.raw() as usize] |= 1 << source.raw();
        }
        self.private_interrupts[sgi.raw() as usize].pulse();
    }

    pub(crate) fn take_sgi_source(&mut self, sgi: SgiId) -> u8 {
        let sources = &mut self.sgi_sources[sgi.raw() as usize];
        let source = if *sources == 0 {
            0
        } else {
            sources.trailing_zeros() as u8
        };
        *sources &= !(1 << source);
        source
    }

    pub(crate) fn has_sgi_sources(&self, sgi: SgiId) -> bool {
        self.sgi_sources[sgi.raw() as usize] != 0
    }

    pub(crate) fn sgi_sources(&self, sgi: SgiId) -> u8 {
        self.sgi_sources[sgi.raw() as usize]
    }

    pub(crate) fn clear_sgi_sources(
        &mut self,
        sgi: SgiId,
        mask: u8,
        cpu_interface_loaded: bool,
    ) -> bool {
        self.sgi_sources[sgi.raw() as usize] &= !mask;
        let empty = !self.has_sgi_sources(sgi);
        if empty {
            let intid = IntId::Sgi(sgi);
            self.private_interrupts[sgi.raw() as usize].set_pending(false);
            if self.withdraw_pending_delivery(intid, cpu_interface_loaded) {
                self.private_interrupts[sgi.raw() as usize].cancel_inflight();
            }
        }
        empty
    }
}

const fn is_active(state: InterruptState) -> bool {
    matches!(
        state,
        InterruptState::Active | InterruptState::ActivePending
    )
}

/// Stages an interrupt using its unique reserved slot, or updates the
/// existing software delivery. A duplicate physical activation stays with its
/// caller until the occupied slot becomes available.
fn stage_delivery(
    deliveries: &mut DeliveryIndex,
    cpu_interface: &mut CpuInterfaceState,
    vcpu: GicVcpuId,
    delivery: QueuedDelivery,
    priority: Priority,
) -> Result<bool, RefillFailure> {
    let intid = delivery.intid();
    if deliveries.get(intid).is_some() {
        deliveries.update(intid, |queued, _| {
            if queued.backing() == ListRegisterBacking::Software
                && delivery.backing() == ListRegisterBacking::Software
            {
                queued.pend();
            }
        });
        return Ok(false);
    }
    if let Some((index, entry)) = cpu_interface
        .list_registers_mut()
        .iter_mut()
        .enumerate()
        .filter_map(|(index, slot)| slot.as_mut().map(|entry| (index, entry)))
        .find(|(_, entry)| entry.intid() == intid)
    {
        if entry.backing() == ListRegisterBacking::Software
            && delivery.backing() == ListRegisterBacking::Software
        {
            let mut queued = QueuedDelivery::from_list_register(*entry);
            queued.pend();
            entry.set_state(queued.state());
            cpu_interface.clear_pending_withdrawal(index);
        }
        return Ok(false);
    }
    if !deliveries.contains_slot(intid) {
        return Err(RefillFailure::QueueFull { vcpu, intid });
    }
    deliveries.push(delivery, priority, false);
    Ok(true)
}

fn select_pending(
    selected: &mut Option<(IntId, Priority)>,
    intid: IntId,
    priority: Priority,
    priority_mask: Priority,
) {
    if priority.raw() >= priority_mask.raw() {
        return;
    }
    if selected.is_none_or(|current| (priority, intid) < (current.1, current.0)) {
        *selected = Some((intid, priority));
    }
}

#[cfg(test)]
mod tests;
