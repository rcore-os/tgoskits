//! Folio-sized frames of the block cache, modeled on a Linux `folio` with
//! an attached `buffer_head` chain (`fs/buffer.c: folio_create_buffers`).
//!
//! A [`CacheFolio`] owns one frame of device data plus the per-block state
//! of every slot inside it. Frame-level dirty state is always the
//! aggregation of slot bits, mirroring the Linux rule that a dirty page
//! with buffers only means "at least one block is dirty".
//!
//! Writeback snapshots share the frame bytes read-only via `Arc<Vec<u8>>`.
//! The folio detaches into a fresh fallibly allocated buffer only on the
//! first mutation while a snapshot is still live, keeping per-snapshot dirty
//! bits and generation independent.

use alloc::{sync::Arc, vec::Vec};
use core::ops::Range;

use super::buffer_head::BufferHead;
use crate::{BlockError, BlockResult};

/// One frame of the block cache: shared-on-snapshot bytes plus per-slot states.
#[derive(Debug)]
pub(crate) struct CacheFolio {
    data: Arc<Vec<u8>>,
    heads: Vec<BufferHead>,
    generation: u64,
}

/// Immutable writeback view sharing frame bytes read-only with its source
/// folio while keeping independent slot flags and dirty generation.
#[derive(Debug)]
pub(super) struct WritebackSnapshot {
    data: Arc<Vec<u8>>,
    heads: Vec<BufferHead>,
    generation: u64,
}

/// Iterator over `(first_slot, block_count)` runs of consecutive dirty
/// slots.
pub(crate) struct DirtyRuns<'a> {
    heads: &'a [BufferHead],
    cursor: usize,
}

impl CacheFolio {
    /// Allocates one folio and all of its per-block state.
    ///
    /// # Errors
    ///
    /// Returns [`BlockError::NoMemory`] when any backing allocation cannot be
    /// reserved. Both allocations remain local until fully initialized, so a
    /// partial allocation never enters the cache tree.
    pub(crate) fn try_new(folio_size: usize, slots: usize) -> BlockResult<Self> {
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(folio_size)
            .map_err(|_| BlockError::NoMemory)?;
        bytes.resize(folio_size, 0);
        let data = Arc::try_new(bytes).map_err(|_| BlockError::NoMemory)?;

        let mut heads = Vec::new();
        heads
            .try_reserve_exact(slots)
            .map_err(|_| BlockError::NoMemory)?;
        heads.resize(slots, BufferHead::default());

        Ok(Self {
            data,
            heads,
            generation: 0,
        })
    }

    pub(crate) fn slot(&self, slot: usize) -> &BufferHead {
        &self.heads[slot]
    }

    /// Read-only bytes of a slot range. Never detaches a shared snapshot.
    pub(crate) fn slot_bytes(&self, slot: usize, count: usize) -> &[u8] {
        let range = slot_range(self.data.len(), self.heads.len(), slot, count);
        &self.data[range]
    }

    /// Mutable bytes of a slot range, used as the device I/O target for
    /// missing-slot fills. Detaches first if a writeback snapshot still
    /// shares this frame's bytes.
    ///
    /// # Errors
    ///
    /// Returns [`BlockError::NoMemory`] if detaching from a shared snapshot
    /// cannot allocate a private buffer, leaving the folio unchanged.
    pub(crate) fn slot_bytes_mut(&mut self, slot: usize, count: usize) -> BlockResult<&mut [u8]> {
        let range = slot_range(self.data.len(), self.heads.len(), slot, count);
        let data = detach_bytes_mut(&mut self.data)?;
        Ok(&mut data[range])
    }

    pub(crate) fn copy_from_slots(&self, slot: usize, count: usize, dst: &mut [u8]) {
        let range = slot_range(self.data.len(), self.heads.len(), slot, count);
        dst.copy_from_slice(&self.data[range]);
    }

    /// Copies new bytes into a slot range and advances the dirty generation.
    ///
    /// Detaches from any live writeback snapshot before writing. Validation
    /// and detachment errors leave bytes, generation, and slot flags intact.
    ///
    /// # Errors
    ///
    /// Returns [`BlockError::InvalidState`] when the generation counter would
    /// overflow, [`BlockError::InvalidRequest`] when `src` does not match the
    /// slot range length, or [`BlockError::NoMemory`] when COW detachment
    /// fails.
    pub(crate) fn copy_into_slots(
        &mut self,
        slot: usize,
        count: usize,
        src: &[u8],
    ) -> BlockResult<()> {
        let generation = self
            .generation
            .checked_add(1)
            .ok_or(BlockError::InvalidState)?;
        let range = slot_range(self.data.len(), self.heads.len(), slot, count);
        if src.len() != range.len() {
            return Err(BlockError::InvalidRequest);
        }
        detach_bytes_mut(&mut self.data)?[range].copy_from_slice(src);
        self.generation = generation;
        Ok(())
    }

    pub(crate) fn mark_slots_uptodate(&mut self, slot: usize, count: usize) {
        for head in &mut self.heads[slot..slot + count] {
            head.mark_uptodate();
        }
    }

    /// Marks a slot range dirty (`mark_buffer_dirty`); returns how many
    /// slots were clean before the call, so the caller can keep tree-level
    /// dirty accounting exact.
    pub(crate) fn mark_slots_dirty(&mut self, slot: usize, count: usize) -> usize {
        let mut newly_dirty = 0;
        for head in &mut self.heads[slot..slot + count] {
            if !head.is_dirty() {
                newly_dirty += 1;
            }
            head.mark_dirty();
        }
        newly_dirty
    }

    /// Clears dirty state of a slot range; returns how many slots were
    /// dirty before the call.
    pub(crate) fn clear_dirty_slots(&mut self, slot: usize, count: usize) -> usize {
        let mut cleared = 0;
        for head in &mut self.heads[slot..slot + count] {
            if head.clear_dirty() {
                cleared += 1;
            }
        }
        cleared
    }

    pub(crate) fn has_dirty_slots(&self) -> bool {
        self.heads.iter().any(BufferHead::is_dirty)
    }

    /// Overlays the result of a device-direct request onto this folio.
    ///
    /// `src` holds the bytes of the whole direct request starting at this
    /// folio's first overlapping slot. Dirty slots hold data newer than the
    /// device copy, so they keep their bytes when `preserve_dirty` is set
    /// (direct reads); direct writes pass `false` because any overlapping
    /// dirty state was written back before the device write.
    ///
    /// When every overlapping slot is preserved, no detachment or write occurs.
    /// Detachment failures leave all bytes, dirty bits, and generation intact.
    ///
    /// # Errors
    ///
    /// Returns [`BlockError::InvalidRequest`] when `src` does not match the
    /// slot range length, or [`BlockError::NoMemory`] when COW detachment
    /// fails before any byte or slot flag is modified.
    pub(crate) fn overlay_external(
        &mut self,
        slot: usize,
        count: usize,
        src: &[u8],
        preserve_dirty: bool,
    ) -> BlockResult<()> {
        let block = self.data.len() / self.heads.len();
        let expected = count.checked_mul(block).ok_or(BlockError::InvalidRequest)?;
        if src.len() != expected {
            return Err(BlockError::InvalidRequest);
        }
        let has_writable_slot = self.heads[slot..slot + count]
            .iter()
            .any(|head| !(preserve_dirty && head.is_dirty()));
        if !has_writable_slot {
            return Ok(());
        }
        let data = detach_bytes_mut(&mut self.data)?;
        for (offset, head) in self.heads[slot..slot + count].iter_mut().enumerate() {
            if preserve_dirty && head.is_dirty() {
                continue;
            }
            let src_block = &src[offset * block..(offset + 1) * block];
            let start = (slot + offset) * block;
            data[start..start + block].copy_from_slice(src_block);
            head.mark_uptodate();
        }
        Ok(())
    }

    /// Iterates runs of consecutive dirty slots in ascending order, so
    /// writeback can merge adjacent blocks into single device writes
    /// (the `__block_write_full_folio` rule: only dirty blocks are
    /// submitted, never whole folios).
    pub(crate) fn dirty_runs(&self) -> DirtyRuns<'_> {
        DirtyRuns {
            heads: &self.heads,
            cursor: 0,
        }
    }

    /// Creates an immutable writeback snapshot sharing this folio's bytes
    /// read-only while cloning slot flags and capturing the dirty generation.
    ///
    /// # Errors
    ///
    /// Returns [`BlockError::NoMemory`] if the slot-flag clone cannot be
    /// reserved, leaving the folio unchanged.
    pub(super) fn snapshot(&self) -> BlockResult<WritebackSnapshot> {
        let mut heads = Vec::new();
        heads
            .try_reserve_exact(self.heads.len())
            .map_err(|_| BlockError::NoMemory)?;
        heads.extend_from_slice(&self.heads);
        Ok(WritebackSnapshot {
            data: Arc::clone(&self.data),
            heads,
            generation: self.generation,
        })
    }

    /// Redirty never becomes clean because an older write completed.
    pub(super) fn finish_writeback(
        &mut self,
        snapshot: &WritebackSnapshot,
        slot: usize,
        count: usize,
    ) {
        self.finish_writeback_generation(snapshot.generation, slot, count);
    }

    pub(super) fn dirty_generation(&self) -> u64 {
        self.generation
    }

    pub(super) fn finish_writeback_generation(
        &mut self,
        generation: u64,
        slot: usize,
        count: usize,
    ) {
        if self.generation == generation {
            self.clear_dirty_slots(slot, count);
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.heads.fill(BufferHead::default());
    }

    #[cfg(test)]
    pub(super) fn data_ptr(&self) -> *const u8 {
        self.data.as_ptr()
    }

    #[cfg(test)]
    pub(super) fn data_ref_count(&self) -> usize {
        Arc::strong_count(&self.data)
    }
}

impl WritebackSnapshot {
    pub(super) fn dirty_runs(&self) -> DirtyRuns<'_> {
        DirtyRuns {
            heads: &self.heads,
            cursor: 0,
        }
    }

    pub(super) fn slot_bytes(&self, slot: usize, count: usize) -> &[u8] {
        let range = slot_range(self.data.len(), self.heads.len(), slot, count);
        &self.data[range]
    }

    #[cfg(test)]
    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    #[cfg(test)]
    pub(super) fn data_ptr(&self) -> *const u8 {
        self.data.as_ptr()
    }

    #[cfg(test)]
    pub(super) fn data_ref_count(&self) -> usize {
        Arc::strong_count(&self.data)
    }
}

impl Iterator for DirtyRuns<'_> {
    type Item = (usize, usize);

    fn next(&mut self) -> Option<Self::Item> {
        let start = self.heads[self.cursor..]
            .iter()
            .position(BufferHead::is_dirty)?
            + self.cursor;
        let end = self.heads[start..]
            .iter()
            .position(|head| !head.is_dirty())
            .map_or(self.heads.len(), |clean| start + clean);
        self.cursor = end;
        Some((start, end - start))
    }
}

/// Byte range covering `[slot, slot + count)` blocks inside a folio buffer.
fn slot_range(data_len: usize, slots: usize, slot: usize, count: usize) -> Range<usize> {
    let block = data_len / slots;
    slot * block..(slot + count) * block
}

/// Returns a uniquely owned mutable byte slice, cloning into a new fallibly
/// allocated `Arc<Vec<u8>>` only when another snapshot still shares `data`.
fn detach_bytes_mut(data: &mut Arc<Vec<u8>>) -> BlockResult<&mut [u8]> {
    if Arc::get_mut(data).is_none() {
        let mut copy = Vec::new();
        copy.try_reserve_exact(data.len())
            .map_err(|_| BlockError::NoMemory)?;
        copy.extend_from_slice(data);
        *data = Arc::try_new(copy).map_err(|_| BlockError::NoMemory)?;
    }
    Arc::get_mut(data)
        .map(Vec::as_mut_slice)
        .ok_or(BlockError::InvalidState)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_shares_bytes_until_first_mutation_and_keeps_metadata_independent() {
        let mut folio = CacheFolio::try_new(4096, 8).unwrap();
        folio.copy_into_slots(0, 1, &[0x11; 512]).unwrap();
        folio.mark_slots_dirty(0, 1);

        let initial_ptr = folio.data_ptr();
        let initial_gen = folio.dirty_generation();
        let snapshot = folio.snapshot().unwrap();

        assert_eq!(snapshot.data_ptr(), initial_ptr);
        assert_eq!(snapshot.generation(), initial_gen);
        assert_eq!(folio.data_ref_count(), 2);
        assert_eq!(snapshot.data_ref_count(), 2);

        // Read-only accesses and preserved-dirty overlays must not detach.
        let mut read_buf = [0u8; 512];
        folio.copy_from_slots(0, 1, &mut read_buf);
        assert_eq!(read_buf, [0x11; 512]);
        assert_eq!(folio.slot_bytes(0, 1), &[0x11; 512]);
        folio.overlay_external(0, 1, &[0x99; 512], true).unwrap();
        assert_eq!(folio.data_ptr(), initial_ptr);

        // First mutation detaches and leaves the snapshot untouched.
        folio.copy_into_slots(0, 1, &[0x22; 512]).unwrap();
        let detached_ptr = folio.data_ptr();
        assert_ne!(detached_ptr, initial_ptr);
        assert_eq!(snapshot.data_ptr(), initial_ptr);
        assert_eq!(snapshot.slot_bytes(0, 1), &[0x11; 512]);
        assert_eq!(folio.slot_bytes(0, 1), &[0x22; 512]);
        assert_eq!(folio.data_ref_count(), 1);
        assert_eq!(snapshot.data_ref_count(), 1);
        assert_eq!(folio.dirty_generation(), initial_gen + 1);

        // Second mutation reuses the detached buffer without copying again.
        folio.copy_into_slots(1, 1, &[0x33; 512]).unwrap();
        assert_eq!(folio.data_ptr(), detached_ptr);

        // Completing the older snapshot must not clear dirty bits.
        folio.finish_writeback(&snapshot, 0, 1);
        assert!(folio.slot(0).is_dirty());
        drop(snapshot);
        assert_eq!(folio.slot_bytes(0, 1), &[0x22; 512]);
        assert_eq!(folio.slot_bytes(1, 1), &[0x33; 512]);
    }

    #[test]
    fn dropping_unmutated_snapshot_avoids_copy_on_later_write() {
        let mut folio = CacheFolio::try_new(4096, 8).unwrap();
        folio.copy_into_slots(0, 1, &[0xAA; 512]).unwrap();
        folio.mark_slots_dirty(0, 1);
        let initial_ptr = folio.data_ptr();

        let snapshot = folio.snapshot().unwrap();
        assert_eq!(snapshot.data_ptr(), initial_ptr);
        assert_eq!(folio.data_ref_count(), 2);
        drop(snapshot);

        assert_eq!(folio.data_ref_count(), 1);
        folio.copy_into_slots(0, 1, &[0xBB; 512]).unwrap();
        assert_eq!(folio.data_ptr(), initial_ptr);
    }

    #[test]
    fn slot_bytes_mut_and_overlay_external_detach_before_writing() {
        let mut folio = CacheFolio::try_new(4096, 8).unwrap();
        folio.copy_into_slots(0, 1, &[0x12; 512]).unwrap();
        folio.mark_slots_dirty(0, 1);
        let snap_a = folio.snapshot().unwrap();
        let ptr_a = folio.data_ptr();
        folio.slot_bytes_mut(1, 1).unwrap().fill(0x34);
        assert_ne!(folio.data_ptr(), ptr_a);
        assert_eq!(snap_a.slot_bytes(1, 1), &[0x00; 512]);
        assert_eq!(folio.slot_bytes(1, 1), &[0x34; 512]);
        assert!(folio.slot(0).is_dirty());
        drop(snap_a);

        let snap_b = folio.snapshot().unwrap();
        let ptr_b = folio.data_ptr();
        assert_eq!(
            folio.overlay_external(0, 1, &[0x56; 16], false),
            Err(BlockError::InvalidRequest)
        );
        assert_eq!(folio.data_ptr(), ptr_b);
        assert_eq!(folio.data_ref_count(), 2);
        assert!(folio.slot(0).is_dirty());

        folio.overlay_external(0, 1, &[0x56; 512], false).unwrap();
        assert_ne!(folio.data_ptr(), ptr_b);
        assert_eq!(snap_b.slot_bytes(0, 1), &[0x12; 512]);
        assert_eq!(folio.slot_bytes(0, 1), &[0x56; 512]);
        drop(snap_b);
    }

    #[test]
    fn generation_overflow_fails_without_detaching_snapshot() {
        let mut folio = CacheFolio::try_new(4096, 8).unwrap();
        folio.copy_into_slots(0, 1, &[0x77; 512]).unwrap();
        folio.generation = u64::MAX;
        let snapshot = folio.snapshot().unwrap();
        let initial_ptr = folio.data_ptr();

        assert_eq!(
            folio.copy_into_slots(0, 1, &[0x88; 512]),
            Err(BlockError::InvalidState)
        );
        assert_eq!(folio.data_ptr(), initial_ptr);
        assert_eq!(folio.data_ref_count(), 2);
        drop(snapshot);
        assert_eq!(folio.data_ref_count(), 1);
    }
}
