//! Lease slots, reservation ownership, and intrusive record lists.

use alloc::vec::Vec;
use core::{
    mem::{self, ManuallyDrop},
    num::NonZeroUsize,
};

use super::{
    DmaAccessError, DmaAccessId, DmaAccessPool, DmaAccessRecord, DmaAccessState, DmaDirection,
    DmaError, DmaMapping, ReleaseKind, open_table_len,
};

impl DmaAccessPool {
    pub(super) fn reserve_lease_slots(&mut self, needed: usize) -> Result<(), DmaAccessError> {
        if self.lease_limit.is_some() {
            if needed <= self.stats.free_leases {
                return Ok(());
            }
            return Err(self.lease_capacity_error(needed));
        }
        let projected = self
            .stats
            .active_leases
            .checked_add(needed)
            .ok_or(DmaError::NoMemory)?;
        let required_index_len = open_table_len(projected)?;
        if self.active_index.len() < required_index_len {
            self.rebuild_active_index(required_index_len)?;
        }
        if needed > self.stats.free_leases {
            let extra = needed - self.stats.free_leases;
            self.slots
                .try_reserve(extra)
                .map_err(|_| DmaError::NoMemory)?;
        }
        Ok(())
    }

    pub(super) fn lease_capacity_error(&mut self, needed: usize) -> DmaAccessError {
        if self.stats.exhausted_slots > 0
            && needed <= self.slots.len().saturating_sub(self.stats.active_leases)
        {
            self.stats.rejected_exhausted += 1;
            DmaAccessError::IdExhausted
        } else {
            self.stats.rejected_full += 1;
            DmaAccessError::Full
        }
    }

    pub(super) fn begin_validated(
        &mut self,
        mapping: &DmaMapping,
        direction: DmaDirection,
        batch_slot: Option<usize>,
    ) -> Result<DmaAccessId, DmaAccessError> {
        mapping.check_not_quarantined()?;
        let (sibling_slot, reservation) = if let Some(existing_slot) =
            self.find_same_mapping_slot(mapping)
        {
            let existing = self.record_at(existing_slot);
            if existing.direction != DmaDirection::ToDevice || direction != DmaDirection::ToDevice {
                return Err(DmaAccessError::Busy);
            }
            // Join the epoch reservation without increasing reader count;
            // write-back shared reads still clean writes from ungated aliases.
            if mapping.shared_read_requires_clean() {
                // SAFETY: the epoch reservation is still held by the sibling
                // record, direction is a device read, no address of this
                // request has been published, and the provider preserves safety
                // alongside ungated CPU aliases.
                unsafe { mapping.sync_for_device(DmaDirection::ToDevice) };
            }
            (Some(existing_slot), None)
        } else {
            let reservation = mapping.reserve_access(direction)?;
            // SAFETY: the new reservation excludes coordinated device writers
            // and CPU sessions and admits only compatible device reads. No
            // device work using this lease has been published.
            unsafe { mapping.sync_for_device(direction) };
            (None, Some(reservation))
        };
        // Recheck after maintenance so a concurrent quarantine cannot admit a
        // new lease in the reader-epoch reuse branch.
        mapping.check_not_quarantined()?;
        let (slot, generation) = self.next_slot_identity();
        let id = DmaAccessId {
            pool_id: self.pool_id,
            slot,
            generation,
        };
        let record = DmaAccessRecord {
            id: id.clone(),
            mapping: mapping.clone(),
            direction,
            state: DmaAccessState::Active,
            reservation,
            active_prev: None,
            active_next: None,
            mapping_prev: None,
            mapping_next: None,
            batch: None,
        };
        let allocated_slot = self.allocate_slot(record);
        debug_assert_eq!(allocated_slot, slot);
        self.link_active_tail(allocated_slot);
        if let Some(existing_slot) = sibling_slot {
            self.link_mapping_sibling(existing_slot, allocated_slot);
        } else {
            self.active_index_insert(allocated_slot);
        }
        if let Some(batch_slot) = batch_slot {
            self.attach_to_batch(batch_slot, allocated_slot);
        }
        self.stats.active_leases += 1;
        self.stats.issued_leases += 1;
        Ok(id)
    }

    pub(super) fn next_slot_identity(&self) -> (usize, u64) {
        match self.free_head {
            Some(slot) => (slot, self.slots[slot].next_generation),
            None => (self.slots.len(), 1),
        }
    }

    pub(super) fn allocate_slot(&mut self, record: DmaAccessRecord) -> usize {
        match self.free_head {
            Some(slot) => {
                let entry = &mut self.slots[slot];
                debug_assert_eq!(record.id.slot, slot);
                debug_assert_eq!(record.id.generation, entry.next_generation);
                let SlotState::Free { next_free } = mem::replace(
                    &mut entry.state,
                    SlotState::Occupied(ManuallyDrop::new(record)),
                ) else {
                    unreachable!("free list must reference only free slots");
                };
                self.free_head = next_free;
                self.stats.free_leases -= 1;
                slot
            }
            None => {
                debug_assert!(
                    self.lease_limit.is_none(),
                    "fixed pool must reserve a free slot before allocating"
                );
                let slot = self.slots.len();
                debug_assert_eq!(record.id.slot, slot);
                debug_assert_eq!(record.id.generation, 1);
                self.slots.push(Slot {
                    next_generation: 1,
                    state: SlotState::Occupied(ManuallyDrop::new(record)),
                });
                slot
            }
        }
    }

    pub(super) fn link_active_tail(&mut self, slot: usize) {
        let old_tail = self.active_tail;
        let record = self.record_at_mut(slot);
        record.active_prev = old_tail;
        record.active_next = None;
        match old_tail {
            Some(tail) => self.record_at_mut(tail).active_next = Some(slot),
            None => self.active_head = Some(slot),
        }
        self.active_tail = Some(slot);
    }

    pub(super) fn link_mapping_sibling(&mut self, existing_slot: usize, new_slot: usize) {
        let old_next = self.record_at(existing_slot).mapping_next;
        {
            let record = self.record_at_mut(new_slot);
            record.mapping_prev = Some(existing_slot);
            record.mapping_next = old_next;
        }
        self.record_at_mut(existing_slot).mapping_next = Some(new_slot);
        if let Some(next_slot) = old_next {
            self.record_at_mut(next_slot).mapping_prev = Some(new_slot);
        }
    }

    /// The indexed lease must have stopped, or never have been published.
    pub(super) unsafe fn release_record(
        &mut self,
        slot: usize,
        kind: ReleaseKind,
        release_empty_batch: bool,
    ) {
        let (prev, next) = {
            let record = self.record_at(slot);
            (record.mapping_prev, record.mapping_next)
        };
        if let Some(sibling_slot) = prev.or(next) {
            // Only reader leases may coexist. Keep their reservation in the
            // pool until the last retires, regardless of retirement order.
            if let Some(reservation) = self.record_at_mut(slot).reservation.take() {
                debug_assert!(self.record_at(sibling_slot).reservation.is_none());
                self.record_at_mut(sibling_slot).reservation = Some(reservation);
            }
            if let Some(prev_slot) = prev {
                self.record_at_mut(prev_slot).mapping_next = next;
            }
            if let Some(next_slot) = next {
                self.record_at_mut(next_slot).mapping_prev = prev;
            }
            let record = self.record_at_mut(slot);
            record.mapping_prev = None;
            record.mapping_next = None;
            if prev.is_none() {
                self.active_index_replace(slot, sibling_slot);
            }
        } else {
            if kind == ReleaseKind::Stopped {
                // Keep the record pinned until cache ownership has transferred,
                // including if the provider panics during sync.
                let record = self.record_at(slot);
                // SAFETY: this is the last record holding the reservation, and
                // the caller proved this lease can no longer execute.
                unsafe { record.mapping.sync_for_cpu(record.direction) };
            }
            self.active_index_remove(slot);
        }
        self.unlink_active(slot);
        self.detach_from_batch(slot, release_empty_batch, kind);
        let record = self.release_slot(slot, kind);
        drop(ManuallyDrop::into_inner(record));
    }

    pub(super) fn unlink_active(&mut self, slot: usize) {
        let (prev, next) = {
            let record = self.record_at(slot);
            (record.active_prev, record.active_next)
        };
        match prev {
            Some(prev_slot) => self.record_at_mut(prev_slot).active_next = next,
            None => self.active_head = next,
        }
        match next {
            Some(next_slot) => self.record_at_mut(next_slot).active_prev = prev,
            None => self.active_tail = prev,
        }
        let record = self.record_at_mut(slot);
        record.active_prev = None;
        record.active_next = None;
    }

    pub(super) fn release_slot(
        &mut self,
        slot: usize,
        kind: ReleaseKind,
    ) -> ManuallyDrop<DmaAccessRecord> {
        let entry = &mut self.slots[slot];
        let next_state = match entry.next_generation.checked_add(1) {
            Some(next_gen) => {
                entry.next_generation = next_gen;
                let next_free = self.free_head;
                self.free_head = Some(slot);
                self.stats.free_leases += 1;
                SlotState::Free { next_free }
            }
            None => {
                self.stats.exhausted_slots += 1;
                SlotState::Exhausted
            }
        };
        let old = mem::replace(&mut entry.state, next_state);
        self.stats.active_leases -= 1;
        match kind {
            ReleaseKind::Stopped => self.stats.retired_leases += 1,
            ReleaseKind::Unpublished => self.stats.cancelled_leases += 1,
        }
        match old {
            SlotState::Occupied(record) => {
                if record.state == DmaAccessState::Quarantined {
                    self.stats.quarantined_leases -= 1;
                }
                record
            }
            SlotState::Free { .. } | SlotState::Exhausted => {
                unreachable!("releasing an unoccupied DMA access slot")
            }
        }
    }

    pub(super) fn entry_slot_mut(&mut self, id: &DmaAccessId) -> Result<usize, DmaAccessError> {
        match self.entry_slot(id) {
            Ok(slot) => Ok(slot),
            Err(error @ DmaAccessError::WrongOwner) => {
                self.stats.rejected_wrong_owner += 1;
                Err(error)
            }
            Err(error) => {
                self.stats.rejected_stale_or_unknown += 1;
                Err(error)
            }
        }
    }

    pub(super) fn entry_slot(&self, id: &DmaAccessId) -> Result<usize, DmaAccessError> {
        if id.pool_id != self.pool_id {
            return Err(DmaAccessError::WrongOwner);
        }
        let Some(slot) = self.slots.get(id.slot) else {
            return Err(DmaAccessError::UnknownLease);
        };
        match &slot.state {
            SlotState::Occupied(record) if record.id.generation == id.generation => Ok(id.slot),
            SlotState::Occupied(_) | SlotState::Free { .. } | SlotState::Exhausted => {
                Err(DmaAccessError::UnknownLease)
            }
        }
    }

    pub(super) fn record_at(&self, slot: usize) -> &DmaAccessRecord {
        match &self.slots[slot].state {
            SlotState::Occupied(record) => record,
            SlotState::Free { .. } | SlotState::Exhausted => {
                unreachable!("expected occupied DMA access slot")
            }
        }
    }

    pub(super) fn record_at_mut(&mut self, slot: usize) -> &mut DmaAccessRecord {
        match &mut self.slots[slot].state {
            SlotState::Occupied(record) => record,
            SlotState::Free { .. } | SlotState::Exhausted => {
                unreachable!("expected occupied DMA access slot")
            }
        }
    }
}

pub(super) struct Slot {
    pub(super) next_generation: u64,
    pub(super) state: SlotState,
}

pub(super) enum SlotState {
    Free { next_free: Option<usize> },
    Occupied(ManuallyDrop<DmaAccessRecord>),
    Exhausted,
}

pub(super) struct Records<'a> {
    pub(super) slots: &'a [Slot],
    pub(super) next: Option<usize>,
    pub(super) remaining: usize,
}

impl<'a> Iterator for Records<'a> {
    type Item = &'a DmaAccessRecord;

    fn next(&mut self) -> Option<Self::Item> {
        let slot = self.next?;
        let SlotState::Occupied(record) = &self.slots[slot].state else {
            unreachable!("active list must reference only occupied slots");
        };
        self.next = record.active_next;
        self.remaining -= 1;
        Some(record)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for Records<'_> {}

pub(super) fn preallocate_lease_slots(count: usize) -> Result<Vec<Slot>, DmaError> {
    let mut slots = Vec::new();
    slots
        .try_reserve_exact(count)
        .map_err(|_| DmaError::NoMemory)?;
    for index in 0..count {
        slots.push(Slot {
            next_generation: 1,
            state: SlotState::Free {
                next_free: (index + 1 < count).then_some(index + 1),
            },
        });
    }
    Ok(slots)
}

pub(super) fn preallocate_active_index(
    count: usize,
) -> Result<Vec<Option<NonZeroUsize>>, DmaError> {
    let table_len = open_table_len(count)?;
    let mut table = Vec::new();
    table
        .try_reserve_exact(table_len)
        .map_err(|_| DmaError::NoMemory)?;
    table.resize(table_len, None);
    Ok(table)
}
