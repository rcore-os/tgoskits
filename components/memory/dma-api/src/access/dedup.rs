//! Bounded batch planning and epoch-based deduplication.

use alloc::vec::Vec;

use super::{
    DmaAccessError, DmaAccessId, DmaAccessPool, DmaDirection, DmaError, DmaMapping, mix_key,
    open_table_len, validate_mapping_against,
};

impl DmaAccessPool {
    pub(super) fn plan_batch_iter<'m>(
        &mut self,
        requests: impl ExactSizeIterator<Item = (&'m DmaMapping, DmaDirection)>,
    ) -> Result<usize, DmaAccessError> {
        self.scratch.clear();
        self.scratch.reset_dedup();
        let closed = self.closed;
        let scope = &self.scope;
        let batch_input_limit = self.batch_input_limit;
        let lease_limit = self.lease_limit;
        let mut guard = UniqueMappingsGuard {
            mappings: &mut self.scratch.unique_mappings,
            clear_on_drop: true,
        };
        for (input_count, (mapping, direction)) in requests.enumerate() {
            if let Some(limit) = batch_input_limit
                && input_count >= limit.get()
            {
                self.stats.rejected_input_limit += 1;
                return Err(DmaAccessError::InvalidArgument(
                    "batch request count exceeds pool input limit",
                ));
            }
            validate_mapping_against(closed, scope, mapping, direction)?;
            if batch_input_limit.is_none()
                && self.scratch.input_slots.len() == self.scratch.input_slots.capacity()
            {
                self.scratch
                    .input_slots
                    .try_reserve(1)
                    .map_err(|_| DmaError::NoMemory)?;
            }
            let key = mapping.access_gate_key();
            if let Some(unique_index) = find_dedup_entry(
                &self.scratch.dedup_table,
                self.scratch.dedup_epoch,
                guard.mappings,
                key,
                mapping,
            )? {
                let merged = &mut self.scratch.unique_directions[unique_index];
                if *merged != direction {
                    *merged = DmaDirection::Bidirectional;
                }
                self.scratch.input_slots.push(unique_index);
            } else {
                let unique_index = guard.mappings.len();
                if let Some(limit) = lease_limit
                    && unique_index >= limit.get()
                {
                    drop(guard);
                    return Err(self.lease_capacity_error(unique_index + 1));
                }
                if lease_limit.is_none() {
                    reserve_growing_unique(
                        guard.mappings,
                        &mut self.scratch.unique_directions,
                        &mut self.scratch.unique_ids,
                        &mut self.scratch.dedup_table,
                        &mut self.scratch.dedup_epoch,
                    )?;
                }
                guard.mappings.push(mapping.clone());
                self.scratch.unique_directions.push(direction);
                self.scratch.input_slots.push(unique_index);
                insert_dedup_entry(
                    &mut self.scratch.dedup_table,
                    self.scratch.dedup_epoch,
                    key,
                    unique_index,
                );
            }
        }
        guard.clear_on_drop = false;
        Ok(guard.mappings.len())
    }
}

#[derive(Clone, Copy)]
pub(super) struct DedupBucket {
    pub(super) epoch: u64,
    pub(super) key: usize,
    pub(super) unique_index: usize,
}

impl DedupBucket {
    const EMPTY: Self = Self {
        epoch: 0,
        key: 0,
        unique_index: 0,
    };
}

pub(super) struct BatchScratch {
    pub(super) input_slots: Vec<usize>,
    pub(super) unique_mappings: Vec<DmaMapping>,
    pub(super) unique_directions: Vec<DmaDirection>,
    pub(super) unique_ids: Vec<DmaAccessId>,
    pub(super) dedup_table: Vec<DedupBucket>,
    pub(super) dedup_epoch: u64,
}

impl BatchScratch {
    pub(super) fn with_capacity(max_inputs: usize, max_unique: usize) -> Result<Self, DmaError> {
        let mut scratch = Self::empty();
        scratch
            .input_slots
            .try_reserve_exact(max_inputs)
            .map_err(|_| DmaError::NoMemory)?;
        scratch
            .unique_mappings
            .try_reserve_exact(max_unique)
            .map_err(|_| DmaError::NoMemory)?;
        scratch
            .unique_directions
            .try_reserve_exact(max_unique)
            .map_err(|_| DmaError::NoMemory)?;
        scratch
            .unique_ids
            .try_reserve_exact(max_unique)
            .map_err(|_| DmaError::NoMemory)?;
        let table_len = open_table_len(max_unique)?;
        scratch
            .dedup_table
            .try_reserve_exact(table_len)
            .map_err(|_| DmaError::NoMemory)?;
        scratch.dedup_table.resize(table_len, DedupBucket::EMPTY);
        Ok(scratch)
    }

    pub(super) const fn empty() -> Self {
        Self {
            input_slots: Vec::new(),
            unique_mappings: Vec::new(),
            unique_directions: Vec::new(),
            unique_ids: Vec::new(),
            dedup_table: Vec::new(),
            dedup_epoch: 0,
        }
    }

    pub(super) fn clear(&mut self) {
        self.input_slots.clear();
        self.unique_mappings.clear();
        self.unique_directions.clear();
        self.unique_ids.clear();
    }

    pub(super) fn reset_dedup(&mut self) {
        match self.dedup_epoch.checked_add(1) {
            Some(next) => self.dedup_epoch = next,
            None => {
                for bucket in &mut self.dedup_table {
                    bucket.epoch = 0;
                }
                self.dedup_epoch = 1;
            }
        }
    }
}

pub(super) struct UniqueMappingsGuard<'a> {
    pub(super) mappings: &'a mut Vec<DmaMapping>,
    pub(super) clear_on_drop: bool,
}

impl Drop for UniqueMappingsGuard<'_> {
    fn drop(&mut self) {
        if self.clear_on_drop {
            self.mappings.clear();
        }
    }
}

pub(super) fn find_dedup_entry(
    table: &[DedupBucket],
    epoch: u64,
    unique_mappings: &[DmaMapping],
    key: usize,
    mapping: &DmaMapping,
) -> Result<Option<usize>, DmaAccessError> {
    if table.is_empty() {
        return Ok(None);
    }
    let mask = table.len() - 1;
    let mut bucket_index = mix_key(key) & mask;
    loop {
        let bucket = table[bucket_index];
        if bucket.epoch != epoch {
            return Ok(None);
        }
        if bucket.key == key {
            let existing = &unique_mappings[bucket.unique_index];
            if existing.shares_access_gate(mapping) {
                if !existing.same_mapping(mapping) {
                    return Err(DmaAccessError::InvalidArgument(
                        "batch contains distinct views of one backing",
                    ));
                }
                return Ok(Some(bucket.unique_index));
            }
        }
        bucket_index = (bucket_index + 1) & mask;
    }
}

pub(super) fn reserve_growing_unique(
    unique_mappings: &mut Vec<DmaMapping>,
    unique_directions: &mut Vec<DmaDirection>,
    unique_ids: &mut Vec<DmaAccessId>,
    dedup_table: &mut Vec<DedupBucket>,
    dedup_epoch: &mut u64,
) -> Result<(), DmaError> {
    if unique_mappings.len() == unique_mappings.capacity() {
        unique_mappings
            .try_reserve(1)
            .map_err(|_| DmaError::NoMemory)?;
    }
    if unique_directions.len() == unique_directions.capacity() {
        unique_directions
            .try_reserve(1)
            .map_err(|_| DmaError::NoMemory)?;
    }
    let next_unique = unique_mappings
        .len()
        .checked_add(1)
        .ok_or(DmaError::NoMemory)?;
    // IDs are pushed only in the second pass, after reservations start.
    unique_ids
        .try_reserve(next_unique)
        .map_err(|_| DmaError::NoMemory)?;
    let required = next_unique.checked_mul(2).ok_or(DmaError::NoMemory)?;
    if dedup_table.len() < required {
        let new_len = if dedup_table.is_empty() {
            open_table_len(next_unique)?.max(4)
        } else {
            dedup_table.len().checked_mul(2).ok_or(DmaError::NoMemory)?
        };
        let mut rebuilt = Vec::new();
        rebuilt
            .try_reserve_exact(new_len)
            .map_err(|_| DmaError::NoMemory)?;
        rebuilt.resize(new_len, DedupBucket::EMPTY);
        for (index, mapping) in unique_mappings.iter().enumerate() {
            insert_dedup_entry(&mut rebuilt, 1, mapping.access_gate_key(), index);
        }
        *dedup_table = rebuilt;
        *dedup_epoch = 1;
    }
    Ok(())
}

pub(super) fn insert_dedup_entry(
    table: &mut [DedupBucket],
    epoch: u64,
    key: usize,
    unique_index: usize,
) {
    debug_assert!(table.len().is_power_of_two());
    let mask = table.len() - 1;
    let mut bucket_index = mix_key(key) & mask;
    while table[bucket_index].epoch == epoch {
        bucket_index = (bucket_index + 1) & mask;
    }
    table[bucket_index] = DedupBucket {
        epoch,
        key,
        unique_index,
    };
}
