//! Bounded compressed anonymous swap, owned by each address space.
//!
//! Like Linux swap entries, these owners survive a nonresident PTE and fork.
//! Unlike a disk swap device, an incompressible page stays resident. No I/O or
//! allocator callback enters this module: reclaim runs in a sleepable task.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};

use ax_memory_addr::{MemoryAddr, PAGE_SIZE_4K, VirtAddr, VirtAddrRange};
use ax_plat::{arch::trap::PageFaultFlags, mem::phys_to_virt};

use super::{
    AddrSpace, EvictMappingOutcome, FaultResult, MappingSlotKey, PageOrder, PageState, RssKind,
};
use crate::{StarryError, StarryResult};

static STORED_PAGES: AtomicUsize = AtomicUsize::new(0);
static STORED_BYTES: AtomicUsize = AtomicUsize::new(0);
static PAGE_INS: AtomicUsize = AtomicUsize::new(0);
static PAGE_OUTS: AtomicUsize = AtomicUsize::new(0);
const MAX_COMPRESSED_BYTES: usize = PAGE_SIZE_4K / 2;
pub(super) const RECENT_FAULT_WINDOW_CAPACITY: usize = 32;
/// Number of background scan visits a recently faulted anonymous page survives
/// before cooling down and regaining automatic reclaim eligibility.
pub(super) const RECENT_FAULT_PROTECTION_PASSES: u8 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RecentFaultEntry {
    va: VirtAddr,
    remaining_passes: u8,
}

impl RecentFaultEntry {
    const EMPTY: Self = Self {
        va: VirtAddr::from_usize(0),
        remaining_passes: 0,
    };
}

/// Fixed-capacity LRU window of recently faulted-in anonymous base pages.
///
/// Direct reclaim respects active entries without aging them so multi-page
/// instructions and syscalls cannot livelock by evicting their own working set.
/// Background reclaim ages visited entries along the existing scan cursor so
/// cooled pages return to automatic reclaim candidacy after a finite lifetime.
#[derive(Clone, Debug)]
pub(super) struct RecentFaultWindow {
    entries: [RecentFaultEntry; RECENT_FAULT_WINDOW_CAPACITY],
    len: usize,
}

impl RecentFaultWindow {
    pub(super) const fn new() -> Self {
        Self {
            entries: [RecentFaultEntry::EMPTY; RECENT_FAULT_WINDOW_CAPACITY],
            len: 0,
        }
    }

    pub(super) fn record(&mut self, address: VirtAddr) {
        let page = address.align_down_4k();
        if let Some(pos) = self.entries[..self.len]
            .iter()
            .position(|entry| entry.va == page)
        {
            self.entries[pos].remaining_passes = RECENT_FAULT_PROTECTION_PASSES;
            self.entries[pos..self.len].rotate_left(1);
            return;
        }
        let fresh = RecentFaultEntry {
            va: page,
            remaining_passes: RECENT_FAULT_PROTECTION_PASSES,
        };
        if self.len < RECENT_FAULT_WINDOW_CAPACITY {
            self.entries[self.len] = fresh;
            self.len += 1;
        } else {
            self.entries.copy_within(1.., 0);
            self.entries[RECENT_FAULT_WINDOW_CAPACITY - 1] = fresh;
        }
    }

    pub(super) fn is_protected(&self, address: VirtAddr) -> bool {
        let page = address.align_down_4k();
        self.entries[..self.len]
            .iter()
            .any(|entry| entry.va == page && entry.remaining_passes > 0)
    }

    /// Advances background aging for `address` during a cursor visit.
    ///
    /// Returns `true` if the page is still within its grace lifetime and should
    /// be skipped on this pass; when the remaining grace reaches zero the entry
    /// is retired so the next background pass can reclaim it if still cold.
    pub(super) fn age_visit(&mut self, address: VirtAddr) -> bool {
        let page = address.align_down_4k();
        let Some(pos) = self.entries[..self.len]
            .iter()
            .position(|entry| entry.va == page)
        else {
            return false;
        };
        let remaining = self.entries[pos].remaining_passes;
        if remaining == 0 {
            self.remove_at(pos);
            return false;
        }
        let next = remaining - 1;
        if next == 0 {
            self.remove_at(pos);
        } else {
            self.entries[pos].remaining_passes = next;
        }
        true
    }

    fn remove_at(&mut self, pos: usize) {
        if pos + 1 < self.len {
            self.entries.copy_within((pos + 1)..self.len, pos);
        }
        self.len -= 1;
    }

    pub(super) fn remove_range(&mut self, range: VirtAddrRange) {
        let mut write = 0;
        for read in 0..self.len {
            let entry = self.entries[read];
            if !range.contains(entry.va) {
                self.entries[write] = entry;
                write += 1;
            }
        }
        self.len = write;
    }

    pub(super) fn clear(&mut self) {
        self.len = 0;
    }
}

fn available_swap_bytes(total_ram: usize, stored_pages: usize, stored_bytes: usize) -> usize {
    let pages = (total_ram / 2 / PAGE_SIZE_4K).saturating_sub(stored_pages);
    let bytes = (total_ram / 8).saturating_sub(stored_bytes);
    pages.min(bytes / MAX_COMPRESSED_BYTES) * PAGE_SIZE_4K
}

/// Conservative capacity for additional pages, in logical bytes.
pub(crate) fn swap_free_bytes() -> usize {
    available_swap_bytes(
        ax_plat::mem::total_ram_size(),
        STORED_PAGES.load(Ordering::Relaxed),
        STORED_BYTES.load(Ordering::Relaxed),
    )
}

/// Immutable contents; fork shares storage until each MM faults or unmaps it.
pub(super) struct SwapPage {
    compressed: [Vec<u8>; 2],
}

impl SwapPage {
    fn compress(source: &[u8]) -> StarryResult<Option<Arc<Self>>> {
        let mut scratch = [0; lz4_flex::block::get_maximum_output_size(PAGE_SIZE_4K)];
        let size =
            lz4_flex::block::compress_into(source, &mut scratch).map_err(|_| StarryError::Io)?;
        if size > MAX_COMPRESSED_BYTES {
            return Ok(None);
        }
        // A 2 KiB slab object consumes a whole 4 KiB slab after its aligned
        // header. Split the payload so each allocation fits a class that
        // packs multiple objects per slab and actually saves physical RAM.
        let mut compressed = [Vec::new(), Vec::new()];
        for (buffer, chunk) in compressed
            .iter_mut()
            .zip(scratch[..size].chunks(MAX_COMPRESSED_BYTES / 2))
        {
            buffer
                .try_reserve_exact(chunk.len())
                .map_err(|_| StarryError::NoMemory)?;
            buffer.extend_from_slice(chunk);
        }
        let bytes = compressed.iter().map(Vec::capacity).sum();
        let limit = ax_plat::mem::total_ram_size() / 8;
        if STORED_BYTES
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes).filter(|next| *next <= limit)
            })
            .is_err()
        {
            return Ok(None);
        }
        let page_limit = ax_plat::mem::total_ram_size() / 2 / PAGE_SIZE_4K;
        if STORED_PAGES
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |pages| {
                (pages < page_limit).then_some(pages + 1)
            })
            .is_err()
        {
            STORED_BYTES.fetch_sub(bytes, Ordering::Relaxed);
            return Ok(None);
        }
        Arc::try_new(Self { compressed })
            .map(Some)
            .map_err(|_| StarryError::NoMemory)
    }

    pub(super) fn read_into(&self, destination: &mut [u8]) -> StarryResult {
        if destination.len() != PAGE_SIZE_4K {
            return Err(StarryError::InvalidInput);
        }
        let mut encoded = [0; MAX_COMPRESSED_BYTES];
        let mut length = 0;
        for chunk in &self.compressed {
            encoded[length..length + chunk.len()].copy_from_slice(chunk);
            length += chunk.len();
        }
        let size = lz4_flex::block::decompress_into(&encoded[..length], destination)
            .map_err(|_| StarryError::Io)?;
        if size != PAGE_SIZE_4K {
            return Err(StarryError::Io);
        }
        Ok(())
    }

    fn available_pages() -> usize {
        swap_free_bytes() / PAGE_SIZE_4K
    }
}

impl Drop for SwapPage {
    fn drop(&mut self) {
        let bytes = self.compressed.iter().map(Vec::capacity).sum();
        STORED_BYTES.fetch_sub(bytes, Ordering::Relaxed);
        STORED_PAGES.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Diagnostic counters only; the MM's swap entries remain authoritative.
pub(crate) fn swap_usage() -> (usize, usize, usize, usize) {
    (
        STORED_PAGES.load(Ordering::Relaxed) * PAGE_SIZE_4K,
        STORED_BYTES.load(Ordering::Relaxed),
        PAGE_INS.load(Ordering::Relaxed),
        PAGE_OUTS.load(Ordering::Relaxed),
    )
}

impl AddrSpace {
    pub(crate) fn swapped_page_count(&self) -> usize {
        self.swapped_pages.len()
    }

    pub(super) fn forget_swap_range(&mut self, range: VirtAddrRange) {
        self.recent_fault_pages.remove_range(range);
        while let Some((&address, _)) = self.swapped_pages.range(range.start..range.end).next() {
            self.swapped_pages.remove(&address);
        }
    }

    pub(super) fn record_recent_fault_page(&mut self, address: VirtAddr) {
        let key = MappingSlotKey {
            space_id: self.id,
            va: address.align_down_4k(),
        };
        if matches!(self.is_swap_candidate(key), Ok(true)) {
            self.recent_fault_pages.record(key.va);
        }
    }

    pub(super) fn finish_swap_in(&mut self, address: VirtAddr) {
        if self.swapped_pages.remove(&address).is_some() {
            self.record_recent_fault_page(address);
            PAGE_INS.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Restore before the enclosing populate transaction takes its preimage.
    /// The MM mutex excludes reclaim/fork throughout this synchronous path.
    pub(crate) fn restore_swapped_range(&mut self, range: VirtAddrRange) -> StarryResult {
        while let Some((&address, _)) = self.swapped_pages.range(range.start..range.end).next() {
            match self.handle_page_fault_result(address, PageFaultFlags::empty()) {
                FaultResult::Handled => {}
                FaultResult::NoMemory => return Err(StarryError::NoMemory),
                FaultResult::Retry => return Err(StarryError::ResourceBusy),
                _ => return Err(StarryError::Io),
            }
        }
        Ok(())
    }

    /// Scan a bounded number of resident slots, resuming after the last visit.
    /// Background reclaim ages recently faulted working-set entries along the
    /// scan cursor so cooled anonymous pages regain reclaim eligibility.
    pub(crate) fn swap_out_batch(&mut self, scan_limit: usize) -> StarryResult<usize> {
        self.swap_out_batch_with_limits(scan_limit, scan_limit, None)
    }

    /// Scan up to `scan_limit` resident slots and evict at most `reclaim_limit`
    /// cold anonymous pages.
    ///
    /// Direct reclaim (`exclude_va = Some(fault_page)`) protects `fault_page`
    /// and the short-term recent-fault working set without aging it away.
    /// Background reclaim (`exclude_va = None`) ages visited recent-fault
    /// entries so cooled pages re-enter automatic reclaim on the next pass.
    pub(crate) fn swap_out_batch_with_limits(
        &mut self,
        scan_limit: usize,
        reclaim_limit: usize,
        exclude_va: Option<VirtAddr>,
    ) -> StarryResult<usize> {
        let reclaim_limit = reclaim_limit.min(SwapPage::available_pages());
        if scan_limit == 0 || reclaim_limit == 0 {
            return Ok(0);
        }
        let exclude_page = exclude_va.map(MemoryAddr::align_down_4k);
        let age_recent_window = exclude_page.is_none();
        let mut keys = Vec::new();
        keys.try_reserve(reclaim_limit.min(scan_limit))
            .map_err(|_| StarryError::NoMemory)?;
        for _ in 0..scan_limit {
            if keys.len() >= reclaim_limit {
                break;
            }
            let next = match self.swap_scan_cursor {
                Some(after) => self
                    .mapping_slots
                    .range((
                        core::ops::Bound::Excluded(after),
                        core::ops::Bound::Unbounded,
                    ))
                    .next(),
                None => self.mapping_slots.iter().next(),
            };
            let Some((&key, _)) = next else {
                self.swap_scan_cursor = None;
                break;
            };
            self.swap_scan_cursor = Some(key);
            if !self.is_swap_candidate(key)? {
                continue;
            }
            if exclude_page == Some(key.va) {
                continue;
            }
            let protected = if age_recent_window {
                self.recent_fault_pages.age_visit(key.va)
            } else {
                self.recent_fault_pages.is_protected(key.va)
            };
            if protected {
                continue;
            }
            keys.push(key);
        }
        if keys.is_empty() {
            return Ok(0);
        }
        self.swap_out_pages(&keys)
    }

    fn is_swap_candidate(&self, key: MappingSlotKey) -> StarryResult<bool> {
        let Some(slot) = self.mapping_slots.get(&key) else {
            return Ok(false);
        };
        if slot.page_order != PageOrder::BASE
            || slot.resident_kind() != Some(RssKind::Anon)
            || slot.page.state() != PageState::Present
            || slot.page.mapping_refs() != 1
            || !slot.page.frame().is_exclusive_base_allocation()
        {
            return Ok(false);
        }
        let Some(entry) = self.vma_root.lookup_entry(key.va) else {
            return Err(StarryError::BadState);
        };
        if entry.snapshot().lock_mode.is_locked() || !entry.operation().is_private_anonymous() {
            return Ok(false);
        }
        // Swap-out candidacy is an operation safe point: destroy the previous
        // cycle's deferred retirement first, so a buried displaced owner is
        // not mistaken for a live external holder of this page.
        entry.operation().drain_deferred_retirement();
        Ok(Arc::strong_count(&slot.page) == 1)
    }

    fn swap_candidate(&self, key: MappingSlotKey) -> StarryResult<Option<Arc<super::PageObject>>> {
        if !self.is_swap_candidate(key)? {
            return Ok(None);
        }
        Ok(self.mapping_slots.get(&key).map(|slot| slot.page.clone()))
    }

    fn swap_out_pages(&mut self, keys: &[MappingSlotKey]) -> StarryResult<usize> {
        self.swap_out_pages_with_capacity(keys, SwapPage::available_pages())
    }

    fn swap_out_pages_with_capacity(
        &mut self,
        keys: &[MappingSlotKey],
        capacity: usize,
    ) -> StarryResult<usize> {
        // Reserve enough *potential* storage for each selected candidate
        // before revoking writes. Actual atomic reservations still happen at
        // compression, since another MM can consume this observed capacity.
        // A full pool must not turn every write into another futile fault.
        let keys = &keys[..keys.len().min(capacity)];
        if keys.is_empty() {
            return Ok(0);
        }
        let mut candidates = Vec::new();
        candidates
            .try_reserve(keys.len())
            .map_err(|_| StarryError::NoMemory)?;
        for &key in keys {
            if let Some(page) = self.swap_candidate(key)? {
                candidates.push((key, page));
            }
        }
        if candidates.is_empty() {
            return Ok(0);
        }
        // Freeze the whole bounded batch with one cross-CPU acknowledgement.
        self.protect_mapping_slots(&candidates)?;
        let mut pages = Vec::new();
        let mut stored = Vec::new();
        pages
            .try_reserve(candidates.len())
            .map_err(|_| StarryError::NoMemory)?;
        stored
            .try_reserve(candidates.len())
            .map_err(|_| StarryError::NoMemory)?;
        for (key, page) in candidates {
            // SAFETY: `page` retains an exclusive owned 4 KiB frame. The MM
            // mutex excludes fork and mapping changes; the batch receipt has
            // revoked every writable translation before this immutable read.
            // Shared mappings, anchored frames and extra page references were
            // excluded before collecting any candidate owners.
            let source = unsafe {
                core::slice::from_raw_parts(
                    phys_to_virt(page.frame().paddr()).as_ptr(),
                    PAGE_SIZE_4K,
                )
            };
            if let Some(content) = SwapPage::compress(source)? {
                pages.push((key, page));
                stored.push((key.va, content));
            }
        }
        // No swap entry is visible until all fallible compression succeeds.
        // The MM mutex prevents faults from seeing resident+swap preparation.
        self.swapped_pages.extend(stored);
        match self.evict_mapping_slots(&pages) {
            Ok(EvictMappingOutcome::Complete) => {
                PAGE_OUTS.fetch_add(pages.len(), Ordering::Relaxed);
                Ok(pages.len())
            }
            Ok(EvictMappingOutcome::PublishedPendingTlb) => {
                // Source frames remain quarantined until the shared receipt
                // completes. Refault services it before restoring contents.
                PAGE_OUTS.fetch_add(pages.len(), Ordering::Relaxed);
                Ok(0)
            }
            Ok(EvictMappingOutcome::NeedsRepair) => Err(StarryError::BadState),
            Err(error) => {
                if !self.mutation_gate.needs_repair() {
                    for (key, _) in pages {
                        self.swapped_pages.remove(&key.va);
                    }
                }
                Err(error)
            }
        }
    }

    /// Best-effort PAGEOUT; return the next cursor after at most 128 slots.
    pub(crate) fn pageout_anonymous_batch(
        &mut self,
        range: VirtAddrRange,
    ) -> StarryResult<VirtAddr> {
        let start = MappingSlotKey {
            space_id: self.id,
            va: range.start,
        };
        let end = MappingSlotKey {
            space_id: self.id,
            va: range.end,
        };
        let mut keys = Vec::new();
        keys.try_reserve(128).map_err(|_| StarryError::NoMemory)?;
        keys.extend(
            self.mapping_slots
                .range(start..end)
                .take(128)
                .map(|(&key, _)| key),
        );
        let cursor = if keys.len() == 128 {
            keys.last().ok_or(StarryError::BadState)?.va + PAGE_SIZE_4K
        } else {
            range.end
        };
        self.swap_out_pages(&keys)?;
        if let Some(covered) = VirtAddrRange::try_from_start_size(
            range.start,
            cursor.as_usize().saturating_sub(range.start.as_usize()),
        ) {
            self.recent_fault_pages.remove_range(covered);
        }
        Ok(cursor)
    }
}

#[cfg(all(test, axtest))]
mod tests {
    use ax_mm::paging::MappingFlags;

    use super::{
        super::{HugePageAdvice, MappingOperation},
        *,
    };

    #[axtest::axtest]
    fn swap_protection_waits_for_an_earlier_shootdown() {
        use super::super::{MutationError, TlbRange};

        let start = VirtAddr::from(0x7280_0000usize);
        let range = VirtAddrRange::from_start_size(start, PAGE_SIZE_4K);
        let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
        let mut space = AddrSpace::new_empty(start, PAGE_SIZE_4K).unwrap();
        space
            .map(
                start,
                PAGE_SIZE_4K,
                flags,
                true,
                MappingOperation::new_alloc(start, PAGE_SIZE_4K, "[swap-shootdown]"),
            )
            .unwrap();
        space.write(start, &[0x31; PAGE_SIZE_4K]).unwrap();
        let pages: Vec<_> = space
            .mapping_slots
            .iter()
            .map(|(&key, slot)| (key, slot.page.clone()))
            .collect();
        space.protect_mapping_slots(&pages).unwrap();
        // This MM is not installed on hardware. Retain a real mutation receipt
        // to model protection whose PTE is published but whose CPU has not acked.
        let mut protection = space.mutation_gate.begin(space.id, 1);
        protection.add_tlb_range(TlbRange::new(start, PAGE_SIZE_4K).unwrap());
        assert_eq!(
            space.mutation_gate.commit(protection).unwrap_err(),
            MutationError::TlbPending
        );
        let epoch = space.vm_epoch();
        let blocked = matches!(
            space.protect_mapping_slots(&pages),
            Err(StarryError::ResourceBusy)
        );
        let frame = pages[0].1.frame().paddr();
        // SAFETY: the test retains the exclusive initialized frame, and no
        // hardware CPU uses it. Emulate the final store through a stale TLB
        // before acknowledging the protection; no compression slice is live.
        unsafe {
            phys_to_virt(frame)
                .as_mut_ptr()
                .write_bytes(0x7a, PAGE_SIZE_4K)
        };
        space
            .mutation_gate
            .acknowledge(space.id, epoch, 0)
            .unwrap()
            .unwrap();
        drop(pages);
        assert_eq!(space.pageout_anonymous_batch(range).unwrap(), range.end);
        assert_eq!(space.swapped_page_count(), 1);
        assert_eq!(
            space.handle_page_fault_result(start, PageFaultFlags::READ),
            FaultResult::Handled
        );
        let mut restored = [0; PAGE_SIZE_4K];
        space.read(start, &mut restored).unwrap();
        space.reset_uninstalled_for_loader().unwrap();
        assert!(
            blocked,
            "read-only PTEs must not bypass a pending write-protection receipt"
        );
        assert_eq!(restored, [0x7a; PAGE_SIZE_4K]);
    }

    #[axtest::axtest]
    fn swap_capacity_obeys_both_quotas() {
        let total = 48 * PAGE_SIZE_4K;
        let byte_limit = total / 8;
        // Byte reservations can fill the pool while logical slots remain.
        assert_eq!(
            available_swap_bytes(total, 4, byte_limit),
            0,
            "a full compressed byte pool cannot advertise free swap"
        );
        assert_eq!(
            available_swap_bytes(total, 4, byte_limit - MAX_COMPRESSED_BYTES),
            PAGE_SIZE_4K
        );
        assert_eq!(available_swap_bytes(total, total / 2 / PAGE_SIZE_4K, 0), 0);
    }

    #[axtest::axtest]
    fn anonymous_swap_preserves_fork_move_discard_and_replacement() {
        // A moderately compressible page must use genuinely smaller backing
        // allocations. The 2 KiB slab class fits only one object per 4 KiB
        // slab, so accepting one such buffer would release no physical page.
        let mut source = [0; PAGE_SIZE_4K];
        let mut random = 0x4a32_8731u32;
        for byte in &mut source[..1536] {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            *byte = random as u8;
        }
        for index in 1536..source.len() {
            source[index] = source[index % 1536];
        }
        let stored = SwapPage::compress(&source).unwrap().unwrap();
        assert!(stored.compressed.iter().map(Vec::len).sum::<usize>() > 1024);
        let largest_allocation = stored.compressed.iter().map(Vec::capacity).max().unwrap();
        let mut restored = [0; PAGE_SIZE_4K];
        stored.read_into(&mut restored).unwrap();
        assert_eq!(restored, source);
        drop(stored);

        let base = VirtAddr::from(0x7200_0000usize);
        let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
        let mut parent = AddrSpace::new_empty(base, 16 * PAGE_SIZE_4K).unwrap();
        parent
            .map(
                base,
                4 * PAGE_SIZE_4K,
                flags,
                true,
                MappingOperation::new_alloc(base, PAGE_SIZE_4K, "[swap-test]"),
            )
            .unwrap();
        for number in 0..4 {
            parent
                .write(
                    base + number * PAGE_SIZE_4K,
                    &[number as u8 + 1; PAGE_SIZE_4K],
                )
                .unwrap();
        }
        let range = VirtAddrRange::from_start_size(base, 4 * PAGE_SIZE_4K);
        let keys: Vec<_> = parent.mapping_slots.keys().copied().collect();
        let evicted_without_capacity = parent.swap_out_pages_with_capacity(&keys, 0).unwrap();
        let unchanged_without_capacity = evicted_without_capacity == 0
            && parent.swapped_pages.is_empty()
            && parent.resident_pages.anon == 4
            && parent
                .pt
                .query(base)
                .is_ok_and(|(_, flags, _)| flags.contains(MappingFlags::WRITE));
        assert!(
            largest_allocation <= 1024 && unchanged_without_capacity,
            "swap backing/capacity contract: largest allocation={largest_allocation}, unchanged \
             without capacity={unchanged_without_capacity}"
        );
        // Fail write-protection publication, then eviction publication. Both
        // transactions must restore all four pages without publishing swap.
        parent.mutation_gate.fail_next_commit_before_publish();
        assert!(parent.pageout_anonymous_batch(range).is_err());
        assert!(parent.swapped_pages.is_empty());
        assert_eq!(parent.resident_pages.anon, 4);
        let pages: Vec<_> = parent
            .mapping_slots
            .iter()
            .map(|(&key, slot)| (key, slot.page.clone()))
            .collect();
        parent.protect_mapping_slots(&pages).unwrap();
        drop(pages);
        parent.mutation_gate.fail_next_commit_before_publish();
        assert!(parent.pageout_anonymous_batch(range).is_err());
        assert!(parent.swapped_pages.is_empty());
        assert_eq!(parent.resident_pages.anon, 4);
        for number in 0..4 {
            let mut observed = [0; PAGE_SIZE_4K];
            parent
                .read(base + number * PAGE_SIZE_4K, &mut observed)
                .unwrap();
            assert_eq!(observed, [number as u8 + 1; PAGE_SIZE_4K]);
        }
        assert_eq!(parent.swap_out_batch(16).unwrap(), 4);
        assert_eq!(parent.resident_pages.anon, 0);
        assert!(parent.mapping_slots.is_empty());
        parent.mutation_gate.fail_next_commit_before_publish();
        assert_eq!(
            parent.handle_page_fault_result(base, PageFaultFlags::READ),
            FaultResult::Retry
        );
        assert_eq!(parent.swapped_pages.len(), 4);
        assert!(parent.mapping_slots.is_empty());

        let child = parent.try_clone().unwrap();
        let mut child = child.lock();
        let target = base + 8 * PAGE_SIZE_4K;
        let source = child.mremap_source(base).unwrap();
        child
            .mremap_move_from_source(
                &source,
                base,
                4 * PAGE_SIZE_4K,
                target,
                4 * PAGE_SIZE_4K,
                HugePageAdvice::Default,
                false,
                0,
                false,
                None,
            )
            .unwrap();
        assert!(child.swapped_pages.get(&base).is_none());
        assert_eq!(child.swapped_pages.len(), 4);
        child
            .populate_area(target, 4 * PAGE_SIZE_4K, MappingFlags::READ)
            .unwrap();
        assert!(child.swapped_pages.is_empty());
        let mut observed = [0; PAGE_SIZE_4K];
        for number in 0..4 {
            child
                .read(target + number * PAGE_SIZE_4K, &mut observed)
                .unwrap();
            assert_eq!(observed, [number as u8 + 1; PAGE_SIZE_4K]);
        }
        child.write(target, &[0x55; PAGE_SIZE_4K]).unwrap();
        assert_eq!(
            parent.handle_page_fault_result(base, PageFaultFlags::READ),
            FaultResult::Handled
        );
        parent.read(base, &mut observed).unwrap();
        assert_eq!(observed, [1; PAGE_SIZE_4K]);
        parent
            .discard_range(base + PAGE_SIZE_4K, PAGE_SIZE_4K)
            .unwrap();
        parent
            .populate_area(base + PAGE_SIZE_4K, PAGE_SIZE_4K, MappingFlags::READ)
            .unwrap();
        parent.read(base + PAGE_SIZE_4K, &mut observed).unwrap();
        assert_eq!(observed, [0; PAGE_SIZE_4K]);
        parent
            .unmap(base + 2 * PAGE_SIZE_4K, 2 * PAGE_SIZE_4K)
            .unwrap();
        parent
            .map(
                base + 2 * PAGE_SIZE_4K,
                2 * PAGE_SIZE_4K,
                flags,
                true,
                MappingOperation::new_alloc(base + 2 * PAGE_SIZE_4K, PAGE_SIZE_4K, "[swap-reuse]"),
            )
            .unwrap();
        parent.read(base + 2 * PAGE_SIZE_4K, &mut observed).unwrap();
        assert_eq!(observed, [0; PAGE_SIZE_4K]);
        assert!(parent.swapped_pages.is_empty());
        child.reset_uninstalled_for_loader().unwrap();
        parent.reset_uninstalled_for_loader().unwrap();

        // A failed rollback must keep old translations' frames alive, even
        // after every caller-owned reference and resident slot is gone.
        for eviction in [false, true] {
            let mut space = AddrSpace::new_empty(base, 4 * PAGE_SIZE_4K).unwrap();
            space
                .map(
                    base,
                    PAGE_SIZE_4K,
                    flags,
                    true,
                    MappingOperation::new_alloc(base, PAGE_SIZE_4K, "[swap-rollback]"),
                )
                .unwrap();
            let pages: Vec<_> = space
                .mapping_slots
                .iter()
                .map(|(&key, slot)| (key, slot.page.clone()))
                .collect();
            let weak = Arc::downgrade(&pages[0].1);
            space.fail_restore_after_detach = true;
            if eviction {
                space.fail_eviction_after_unmap = true;
                assert!(matches!(
                    space.evict_mapping_slots(&pages),
                    Ok(EvictMappingOutcome::NeedsRepair)
                ));
            } else {
                space.mutation_gate.fail_next_commit_before_publish();
                assert!(space.protect_mapping_slots(&pages).is_err());
            }
            drop(pages);
            assert!(space.mapping_slots.is_empty());
            assert!(space.mutation_gate.needs_repair());
            assert!(
                weak.upgrade().is_some(),
                "rollback released a frame before TLB acknowledgement"
            );
            // This test MM was never installed; acknowledge its empty target
            // set before releasing the quarantined frames for test cleanup.
            let epoch = space.mutation_gate.current_epoch().checked_next().unwrap();
            space
                .confirm_restored_mapping_owners(
                    epoch,
                    &[VirtAddrRange::from_start_size(base, PAGE_SIZE_4K)],
                )
                .unwrap();
            assert!(weak.upgrade().is_none());
            space.mutation_gate.clear_repair();
            space.reset_uninstalled_for_loader().unwrap();
        }
    }
}

#[cfg(all(test, not(axtest)))]
mod unit_tests {
    use ax_memory_addr::{PAGE_SIZE_4K, VirtAddr, VirtAddrRange};

    use super::{RECENT_FAULT_PROTECTION_PASSES, RECENT_FAULT_WINDOW_CAPACITY, RecentFaultWindow};

    #[test]
    fn recent_fault_window_tracks_lru_and_evicts_oldest() {
        let base = VirtAddr::from(0x1000_0000usize);
        let mut window = RecentFaultWindow::new();

        for i in 0..RECENT_FAULT_WINDOW_CAPACITY {
            // Unaligned addresses must normalize to their base page.
            window.record(base + i * PAGE_SIZE_4K + 0x123);
        }
        assert!(window.is_protected(base));
        assert!(window.is_protected(base + (RECENT_FAULT_WINDOW_CAPACITY - 1) * PAGE_SIZE_4K));

        // Re-recording the oldest page promotes it to MRU so page 1 is evicted next.
        window.record(base + 0x77);
        window.record(base + RECENT_FAULT_WINDOW_CAPACITY * PAGE_SIZE_4K);
        assert!(window.is_protected(base));
        assert!(!window.is_protected(base + PAGE_SIZE_4K));
        assert!(window.is_protected(base + RECENT_FAULT_WINDOW_CAPACITY * PAGE_SIZE_4K));
    }

    #[test]
    fn recent_fault_window_ages_out_after_grace_passes_and_refreshes_on_refault() {
        let base = VirtAddr::from(0x1800_0000usize);
        let p0 = base;
        let p1 = base + PAGE_SIZE_4K;
        let mut window = RecentFaultWindow::new();

        window.record(p0);
        window.record(p1);
        assert!(window.is_protected(p0));
        assert!(window.is_protected(p1));

        // Direct reclaim checks do not consume the grace lifetime.
        for _ in 0..4 {
            assert!(window.is_protected(p0));
        }

        // Background visits protect the page for RECENT_FAULT_PROTECTION_PASSES
        // and then retire it so the next background pass can reclaim it.
        for _ in 0..RECENT_FAULT_PROTECTION_PASSES {
            assert!(window.age_visit(p0));
            assert!(window.age_visit(p1));
        }
        assert!(!window.is_protected(p0));
        assert!(!window.is_protected(p1));

        // Re-recording p0 restores full grace, while cold p1 stays reclaimable.
        window.record(p0);
        assert!(window.age_visit(p0));
        assert!(!window.age_visit(p1));
        // Once p0 finishes its renewed grace pass, it becomes reclaimable too.
        assert!(!window.age_visit(p0));
    }

    #[test]
    fn recent_fault_window_removes_ranges_and_clears() {
        let base = VirtAddr::from(0x2000_0000usize);
        let mut window = RecentFaultWindow::new();
        for i in 0..6 {
            window.record(base + i * PAGE_SIZE_4K);
        }
        let remove = VirtAddrRange::from_start_size(base + PAGE_SIZE_4K, 3 * PAGE_SIZE_4K);
        window.remove_range(remove);
        assert!(window.is_protected(base));
        assert!(!window.is_protected(base + PAGE_SIZE_4K));
        assert!(!window.is_protected(base + 2 * PAGE_SIZE_4K));
        assert!(!window.is_protected(base + 3 * PAGE_SIZE_4K));
        assert!(window.is_protected(base + 4 * PAGE_SIZE_4K));
        assert!(window.is_protected(base + 5 * PAGE_SIZE_4K));

        window.clear();
        assert!(!window.is_protected(base));
        assert!(!window.is_protected(base + 5 * PAGE_SIZE_4K));
    }
}
