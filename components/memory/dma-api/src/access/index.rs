//! Active mapping-group hash index.

use alloc::vec::Vec;

use super::{DmaAccessPool, DmaError, DmaMapping, encode_slot, mix_key};

impl DmaAccessPool {
    pub(super) fn rebuild_active_index(&mut self, new_len: usize) -> Result<(), DmaError> {
        let mut table = Vec::new();
        table
            .try_reserve_exact(new_len)
            .map_err(|_| DmaError::NoMemory)?;
        table.resize(new_len, None);
        if new_len != 0 {
            let mask = new_len - 1;
            let mut cursor = self.active_head;
            while let Some(slot) = cursor {
                let record = self.record_at(slot);
                if record.mapping_prev.is_none() {
                    let key = record.mapping.access_gate_key();
                    let mut bucket = mix_key(key) & mask;
                    while table[bucket].is_some() {
                        bucket = (bucket + 1) & mask;
                    }
                    table[bucket] = Some(encode_slot(slot));
                }
                cursor = record.active_next;
            }
        }
        self.active_index = table;
        Ok(())
    }

    pub(super) fn find_same_mapping_slot(&self, mapping: &DmaMapping) -> Option<usize> {
        let len = self.active_index.len();
        if len == 0 {
            return None;
        }
        let key = mapping.access_gate_key();
        let mask = len - 1;
        let mut bucket = mix_key(key) & mask;
        while let Some(encoded) = self.active_index[bucket] {
            let slot = encoded.get() - 1;
            let record = self.record_at(slot);
            if record.mapping.access_gate_key() == key && record.mapping.same_mapping(mapping) {
                return Some(slot);
            }
            bucket = (bucket + 1) & mask;
        }
        None
    }

    pub(super) fn active_index_insert(&mut self, slot: usize) {
        let len = self.active_index.len();
        debug_assert!(len.is_power_of_two());
        let mask = len - 1;
        let key = self.record_at(slot).mapping.access_gate_key();
        let mut bucket = mix_key(key) & mask;
        while self.active_index[bucket].is_some() {
            bucket = (bucket + 1) & mask;
        }
        self.active_index[bucket] = Some(encode_slot(slot));
    }

    pub(super) fn active_index_replace(&mut self, old_slot: usize, new_slot: usize) {
        let key = self.record_at(old_slot).mapping.access_gate_key();
        let mask = self.active_index.len() - 1;
        let target = encode_slot(old_slot);
        let replacement = encode_slot(new_slot);
        let mut bucket = mix_key(key) & mask;
        while let Some(encoded) = self.active_index[bucket] {
            if encoded == target {
                self.active_index[bucket] = Some(replacement);
                return;
            }
            bucket = (bucket + 1) & mask;
        }
        unreachable!("active mapping group head missing from index");
    }

    pub(super) fn active_index_remove(&mut self, slot: usize) {
        let key = self.record_at(slot).mapping.access_gate_key();
        let mask = self.active_index.len() - 1;
        let target = encode_slot(slot);
        let mut bucket = mix_key(key) & mask;
        while let Some(encoded) = self.active_index[bucket] {
            if encoded == target {
                // Backward-shift deletion preserves probe chains without
                // accumulating tombstones across long-lived pools.
                let mut hole = bucket;
                let mut probe = (hole + 1) & mask;
                while let Some(candidate) = self.active_index[probe] {
                    let candidate_slot = candidate.get() - 1;
                    let candidate_key = self.record_at(candidate_slot).mapping.access_gate_key();
                    let ideal = mix_key(candidate_key) & mask;
                    let dist_probe = probe.wrapping_sub(ideal) & mask;
                    let dist_hole = hole.wrapping_sub(ideal) & mask;
                    if dist_hole < dist_probe {
                        self.active_index[hole] = Some(candidate);
                        self.active_index[probe] = None;
                        hole = probe;
                    }
                    probe = (probe + 1) & mask;
                }
                self.active_index[hole] = None;
                return;
            }
            bucket = (bucket + 1) & mask;
        }
        unreachable!("active mapping group head missing from index");
    }
}
