//! Host two-layer Bug 1 (`mm/aspace` fault vs writeback/eviction) reproducer
//! and Shadow Oracle differential fuzz + `loom` verification suite.
//!
//! # Transition Models (`PreFix` vs `Option1B`)
//! - [`TransitionModel::PreFix`] models the pre-fix `3ad57090` Bug 1 behavior;
//!   [`prefixed_bug1_all_three_windows_reproduce_under_10ms`] proves all three
//!   Bug 1 failure windows trigger deterministically under `10ms`.
//! - [`TransitionModel::Option1B`] directly invokes the production Option 1B
//!   helpers from `objects.rs` and `mod.rs`, verified by
//!   [`splitmix64_fuzz_shadow_oracle_fault_vs_writeback`],
//!   [`loom_fault_write_enable_vs_writeback_protect`], and
//!   [`option1b_post_pte_publish_failure_rolls_back_single_page_without_needs_repair`]:
//!   1. **Fault precheck / PTE write / single-page rollback** (`step_apply_fault`):
//!      Calls `PageObject::with_fault_pte_graph` for `mapping_graph`-guarded
//!      `Present | LazyFree` precheck, atomic `LazyFree -> Present` clearance,
//!      and PTE update, plus single-page `unmap_page_deferred` / `remap_page`
//!      rollback + `deferred.reclaim()` (and `mark_lazy_free()` restore) on
//!      post-PTE publication failure instead of `restore_mapping_preimage` +
//!      `mark_needs_repair()`.
//!   2. **Slot publication** (`step_apply_fault`):
//!      Calls `PageObject::classify_publish_state`,
//!      `PageObject::check_slot_publishable_under_graph`, and
//!      `MappingSlot::publish_checked` returning `Err(StarryError::ResourceBusy)`
//!      on `PageState::Writeback | Evicting` (leaving `MutationGate::needs_repair()`
//!      false).
//!   3. **Writeback protection & stale rmap filter** (`step_writeback_protect`):
//!      Calls `AddrSpace::collect_live_protect_slots` to filter out stale rmap
//!      entries (`None` or `!Arc::ptr_eq(&slot.page, page)`) when
//!      `!mutation_gate.needs_repair()`.

use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use std::{
    alloc::{Layout, alloc_zeroed, dealloc},
    sync::Mutex,
    time::Instant,
};

use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, VirtAddr};
use ax_runtime::hal::paging::MappingFlags;
use loom::{
    model::Builder as LoomBuilder,
    sync::{
        Arc as LoomArc, Mutex as LoomMutex,
        atomic::{AtomicBool as LoomBool, AtomicU8 as LoomU8, Ordering as LoomOrdering},
    },
    thread as loom_thread,
};
use page_table_generic::{FrameAllocator, PageTable, PageTableEntry, PagingError, TableMeta};

use super::{
    AddrSpace, AddressSpaceId, EvictionLease, FaultPteGuardError, FrameLease, MappingId,
    MappingSlot, MappingSlotKey, MutationGate, PageObject, PageOrder, PageState, RssKind,
    SlotState, WritebackLease, objects::PageId,
};
use crate::StarryError;

// ---------------------------------------------------------------------------
// Real `page_table_generic` host mock allocator + 4-level 4 KiB page table
// ---------------------------------------------------------------------------

#[derive(Default)]
struct HostFramePool {
    /// Indexed by `(paddr / 4096) - 1`; `Some(ptr)` while allocated.
    slots: Vec<Option<*mut u8>>,
    live_count: usize,
}

// SAFETY: Host test frames are exclusive 4 KiB heap allocations accessed via
// `PageTable` under test ownership or `&self` reads.
unsafe impl Send for HostFramePool {}

impl HostFramePool {
    fn alloc_frame(&mut self) -> Option<PhysAddr> {
        let layout = Layout::from_size_align(PAGE_SIZE_4K, PAGE_SIZE_4K).ok()?;
        // SAFETY: non-zero 4 KiB page-aligned layout.
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            return None;
        }
        if let Some((idx, slot)) = self
            .slots
            .iter_mut()
            .enumerate()
            .find(|(_, slot)| slot.is_none())
        {
            *slot = Some(ptr);
            self.live_count += 1;
            return Some(PhysAddr::from_usize((idx + 1) * PAGE_SIZE_4K));
        }
        self.slots.push(Some(ptr));
        self.live_count += 1;
        Some(PhysAddr::from_usize(self.slots.len() * PAGE_SIZE_4K))
    }

    fn dealloc_frame(&mut self, paddr: PhysAddr) {
        let raw = paddr.as_usize();
        assert!(
            raw >= PAGE_SIZE_4K && raw.is_multiple_of(PAGE_SIZE_4K),
            "invalid mock physical frame address {raw:#x}"
        );
        let idx = (raw / PAGE_SIZE_4K) - 1;
        let ptr = self.slots[idx]
            .take()
            .expect("double free or unknown mock physical frame");
        self.live_count -= 1;
        let layout = Layout::from_size_align(PAGE_SIZE_4K, PAGE_SIZE_4K).unwrap();
        // SAFETY: `ptr` was allocated with `alloc_zeroed(layout)` above.
        unsafe { dealloc(ptr, layout) };
    }

    fn phys_to_virt(&self, paddr: PhysAddr) -> *mut u8 {
        let raw = paddr.as_usize();
        let idx = (raw / PAGE_SIZE_4K) - 1;
        self.slots[idx].expect("dangling mock physical frame")
    }
}

impl Drop for HostFramePool {
    fn drop(&mut self) {
        let layout = Layout::from_size_align(PAGE_SIZE_4K, PAGE_SIZE_4K).unwrap();
        for slot in &mut self.slots {
            if let Some(ptr) = slot.take() {
                // SAFETY: `ptr` was allocated with `alloc_zeroed(layout)`.
                unsafe { dealloc(ptr, layout) };
            }
        }
    }
}

#[derive(Clone)]
struct MockHostAllocator {
    pool: Arc<Mutex<HostFramePool>>,
}

impl MockHostAllocator {
    fn new() -> Self {
        Self {
            pool: Arc::new(Mutex::new(HostFramePool::default())),
        }
    }

    fn live_frames(&self) -> usize {
        self.pool.lock().unwrap().live_count
    }

    fn alloc_data_frame(&self) -> PhysAddr {
        self.pool
            .lock()
            .unwrap()
            .alloc_frame()
            .expect("host test data frame allocation must succeed")
    }

    fn free_data_frame(&self, paddr: PhysAddr) {
        self.pool.lock().unwrap().dealloc_frame(paddr);
    }
}

impl FrameAllocator for MockHostAllocator {
    fn alloc_frame(&self) -> Option<PhysAddr> {
        self.pool.lock().unwrap().alloc_frame()
    }

    fn dealloc_frame(&self, frame: PhysAddr) {
        self.pool.lock().unwrap().dealloc_frame(frame);
    }

    fn phys_to_virt(&self, paddr: PhysAddr) -> *mut u8 {
        self.pool.lock().unwrap().phys_to_virt(paddr)
    }
}

#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
struct MockPte(u64);

impl MockPte {
    const VALID: u64 = 1 << 0;
    const READ: u64 = 1 << 1;
    const WRITE: u64 = 1 << 2;
    const EXEC: u64 = 1 << 3;
    const USER: u64 = 1 << 4;
    const DEVICE: u64 = 1 << 5;
    const UNCACHED: u64 = 1 << 6;
    const HUGE: u64 = 1 << 7;
    const PA_MASK: u64 = 0x0000_FFFF_FFFF_F000;
}

impl PageTableEntry for MockPte {
    type PteConfig = MappingFlags;

    fn new_page(paddr: PhysAddr, config: Self::PteConfig, is_huge: bool) -> Self {
        if config.is_empty() && paddr.as_usize() == 0 {
            return Self(0);
        }
        let mut bits = (paddr.as_usize() as u64) & Self::PA_MASK;
        if !config.is_empty() {
            bits |= Self::VALID;
        }
        if config.contains(MappingFlags::READ) {
            bits |= Self::READ;
        }
        if config.contains(MappingFlags::WRITE) {
            bits |= Self::WRITE;
        }
        if config.contains(MappingFlags::EXECUTE) {
            bits |= Self::EXEC;
        }
        if config.contains(MappingFlags::USER) {
            bits |= Self::USER;
        }
        if config.contains(MappingFlags::DEVICE) {
            bits |= Self::DEVICE;
        }
        if config.contains(MappingFlags::UNCACHED) {
            bits |= Self::UNCACHED;
        }
        if is_huge {
            bits |= Self::HUGE;
        }
        Self(bits)
    }

    fn new_table(paddr: PhysAddr) -> Self {
        Self(((paddr.as_usize() as u64) & Self::PA_MASK) | Self::VALID)
    }

    fn paddr(&self, _is_dir: bool) -> PhysAddr {
        PhysAddr::from_usize((self.0 & Self::PA_MASK) as usize)
    }

    fn config(&self, _is_dir: bool) -> Self::PteConfig {
        if !self.present() {
            return MappingFlags::empty();
        }
        let mut flags = MappingFlags::empty();
        if self.0 & Self::READ != 0 {
            flags |= MappingFlags::READ;
        }
        if self.0 & Self::WRITE != 0 {
            flags |= MappingFlags::WRITE;
        }
        if self.0 & Self::EXEC != 0 {
            flags |= MappingFlags::EXECUTE;
        }
        if self.0 & Self::USER != 0 {
            flags |= MappingFlags::USER;
        }
        if self.0 & Self::DEVICE != 0 {
            flags |= MappingFlags::DEVICE;
        }
        if self.0 & Self::UNCACHED != 0 {
            flags |= MappingFlags::UNCACHED;
        }
        flags
    }

    fn present(&self) -> bool {
        self.0 & Self::VALID != 0
    }

    fn huge(&self, is_dir: bool) -> bool {
        is_dir && (self.0 & Self::HUGE != 0)
    }

    fn unused(&self) -> bool {
        self.0 == 0
    }

    fn clear(&mut self) {
        self.0 = 0;
    }
}

#[derive(Clone, Copy, Debug)]
struct MockMeta;

impl TableMeta for MockMeta {
    type P = MockPte;
    const PAGE_SIZE: usize = PAGE_SIZE_4K;
    const LEVEL_BITS: &[usize] = &[9, 9, 9, 9];
    const MAX_BLOCK_LEVEL: usize = 3;

    fn flush(_vaddr: Option<VirtAddr>) {}
}

// ---------------------------------------------------------------------------
// Deterministic SplitMix64 PRNG
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct SplitMix64(u64);

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }
}

// ---------------------------------------------------------------------------
// State-machine model + Pure Rust Shadow Oracle
// ---------------------------------------------------------------------------

const NUM_MMS: usize = 2;
const NUM_VAS: usize = 2;
const NUM_PAGES: usize = 2;
const FUZZ_SEEDS: u64 = 256;
const FUZZ_STEPS: usize = 128;

const TEST_VAS: [usize; NUM_VAS] = [0x4000_0000, 0x4000_1000];

#[derive(Clone, Copy, PartialEq, Eq)]
enum TransitionModel {
    /// Pre-fix `3ad57090` transition rules (Bug 1 active).
    PreFix,
    /// Production Option 1B helpers (`with_fault_pte_graph`, `publish_checked`,
    /// `check_slot_publishable_under_graph`, `collect_live_protect_slots`).
    Option1B,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ModelTransition {
    Installed,
    Updated,
    Replaced,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SnapshotPte {
    NotMapped,
    Mapped {
        paddr: PhysAddr,
        flags: MappingFlags,
    },
}

struct PreparedFault {
    mm_idx: usize,
    va_idx: usize,
    page_idx: usize,
    write: bool,
    transition: ModelTransition,
    preimage: SnapshotPte,
    expected_paddr: PhysAddr,
}

struct ActiveWriteback {
    page_idx: usize,
    lease: WritebackLease,
    rmap_snapshot: Vec<MappingSlotKey>,
    cursor: usize,
    protected_ok: bool,
}

struct ActiveEviction {
    page_idx: usize,
    lease: EvictionLease,
}

struct HostMm {
    id: AddressSpaceId,
    pt: PageTable<MockMeta, MockHostAllocator>,
    slots: BTreeMap<MappingSlotKey, Arc<MappingSlot>>,
    gate: MutationGate,
}

impl HostMm {
    fn new(allocator: MockHostAllocator) -> Self {
        Self {
            id: AddressSpaceId::allocate(),
            pt: PageTable::new(allocator).expect("host mock page table must allocate root"),
            slots: BTreeMap::new(),
            gate: MutationGate::new(),
        }
    }

    fn key(&self, va_idx: usize) -> MappingSlotKey {
        MappingSlotKey {
            space_id: self.id,
            va: VirtAddr::from_usize(TEST_VAS[va_idx]),
        }
    }
}

#[derive(Default, Debug)]
struct Bug1HitStats {
    writable_pte_during_writeback: usize,
    needs_repair_from_transient: usize,
    stale_rmap_bad_state: usize,
}

impl Bug1HitStats {
    fn total(&self) -> usize {
        self.writable_pte_during_writeback
            + self.needs_repair_from_transient
            + self.stale_rmap_bad_state
    }
}

/// Pure Rust Shadow Oracle tracking ground-truth invariants independently of
/// `PageObject` / `PageTable` / `MutationGate` internals.
struct ShadowOracle {
    /// Expected logical PTE state per `(mm, va)`: `(page_idx, writable)`.
    mappings: [[Option<(usize, bool)>; NUM_VAS]; NUM_MMS],
    /// Whether page `i` has an active writeback lease that finished protecting
    /// (or is actively writeback-locked against new writable PTE installs).
    in_writeback: [bool; NUM_PAGES],
    /// Must NEVER latch true on transient `Writeback`/`Evicting` or stale rmap.
    needs_repair: [bool; NUM_MMS],
}

impl ShadowOracle {
    fn new() -> Self {
        Self {
            mappings: [[None; NUM_VAS]; NUM_MMS],
            in_writeback: [false; NUM_PAGES],
            needs_repair: [false; NUM_MMS],
        }
    }
}

struct FuzzHarness {
    mode: TransitionModel,
    alloc: MockHostAllocator,
    mms: [HostMm; NUM_MMS],
    pages: [Arc<PageObject>; NUM_PAGES],
    data_frames: [PhysAddr; NUM_PAGES],
    prepared_fault: Option<PreparedFault>,
    active_writeback: Option<ActiveWriteback>,
    active_eviction: Option<ActiveEviction>,
    oracle: ShadowOracle,
    hits: Bug1HitStats,
}

impl FuzzHarness {
    fn new(mode: TransitionModel) -> Self {
        let alloc = MockHostAllocator::new();
        let data0 = alloc.alloc_data_frame();
        let data1 = alloc.alloc_data_frame();
        let page0 = PageObject::new_present_with_resident_kind(
            PageId::allocate(),
            FrameLease::borrowed(data0, PAGE_SIZE_4K, None).unwrap(),
            Some(RssKind::File),
        );
        let page1 = PageObject::new_present_with_resident_kind(
            PageId::allocate(),
            FrameLease::borrowed(data1, PAGE_SIZE_4K, None).unwrap(),
            Some(RssKind::File),
        );
        let mm0 = HostMm::new(alloc.clone());
        let mm1 = HostMm::new(alloc.clone());
        Self {
            mode,
            alloc,
            mms: [mm0, mm1],
            pages: [page0, page1],
            data_frames: [data0, data1],
            prepared_fault: None,
            active_writeback: None,
            active_eviction: None,
            oracle: ShadowOracle::new(),
            hits: Bug1HitStats::default(),
        }
    }

    fn teardown(mut self) {
        if let Some(wb) = self.active_writeback.take() {
            let _ = wb.lease.cancel();
        }
        if let Some(ev) = self.active_eviction.take() {
            let _ = ev.lease.cancel();
        }
        for mm in &mut self.mms {
            let keys: Vec<_> = mm.slots.keys().copied().collect();
            for key in keys {
                if let Some(slot) = mm.slots.remove(&key) {
                    let _ = slot.detach();
                }
                if let Ok((_, _, _, deferred)) = mm.pt.unmap_page_deferred(key.va) {
                    // SAFETY: single-owner host teardown; no remote CPU TLB exists.
                    unsafe { deferred.reclaim() };
                }
            }
        }
        let [mm0, mm1] = self.mms;
        drop(mm0);
        drop(mm1);
        drop(self.pages);
        for paddr in self.data_frames {
            self.alloc.free_data_frame(paddr);
        }
        assert_eq!(
            self.alloc.live_frames(),
            0,
            "host page-table allocator must leak zero frames on teardown"
        );
    }

    fn step_prepare_fault(&mut self, mm_idx: usize, va_idx: usize, page_idx: usize, write: bool) {
        if self.prepared_fault.is_some() {
            return;
        }
        let mm = &self.mms[mm_idx];
        let key = mm.key(va_idx);
        let preimage = match mm.pt.query(key.va) {
            Ok((paddr, flags, _)) => SnapshotPte::Mapped { paddr, flags },
            Err(PagingError::NotMapped) => SnapshotPte::NotMapped,
            Err(_) => return,
        };
        let target_paddr = self.pages[page_idx].frame().paddr();
        let transition = match preimage {
            SnapshotPte::NotMapped => ModelTransition::Installed,
            SnapshotPte::Mapped { paddr, flags } => {
                if paddr == target_paddr {
                    if write && !flags.contains(MappingFlags::WRITE) {
                        ModelTransition::Updated
                    } else {
                        return;
                    }
                } else {
                    ModelTransition::Replaced
                }
            }
        };
        self.prepared_fault = Some(PreparedFault {
            mm_idx,
            va_idx,
            page_idx,
            write,
            transition,
            preimage,
            expected_paddr: target_paddr,
        });
    }

    /// Fault application transition (`TransitionModel::PreFix` vs `TransitionModel::Option1B`):
    /// - `TransitionModel::PreFix` reproduces `mod.rs:6718-6810` (`3ad57090`):
    ///   no `mapping_graph` check before writing the PTE, `slot.publish()`
    ///   instead of `publish_checked()`, and `restore_mapping_preimage` calling
    ///   `detach` + `slot.restore()` + `mark_needs_repair()` on publish failure.
    /// - `TransitionModel::Option1B` calls production `PageObject::with_fault_pte_graph`,
    ///   `PageObject::classify_publish_state`, `PageObject::check_slot_publishable_under_graph`,
    ///   `MappingSlot::publish_checked`, and single-page PTE rollback.
    fn step_apply_fault(&mut self) {
        let Some(fault) = self.prepared_fault.take() else {
            return;
        };
        let mm = &mut self.mms[fault.mm_idx];
        if mm.gate.needs_repair() {
            return;
        }
        let key = mm.key(fault.va_idx);
        let page = &self.pages[fault.page_idx];
        let desired_flags = if fault.write {
            MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER
        } else {
            MappingFlags::READ | MappingFlags::USER
        };

        // Check if fault_preimage still matches current PTE (as `apply_prepared_page_fault` does).
        let current_matches = match (fault.preimage, mm.pt.query(key.va)) {
            (SnapshotPte::NotMapped, Err(PagingError::NotMapped)) => true,
            (SnapshotPte::Mapped { paddr, flags }, Ok((cur_paddr, cur_flags, _))) => {
                paddr == cur_paddr && flags == cur_flags
            }
            _ => false,
        };
        if !current_matches {
            return;
        }

        match self.mode {
            TransitionModel::PreFix => {
                // Window 1 (Bug 1): `apply_prepared_page_fault` writes hardware PTE
                // without locking `page.mapping_graph` or checking `Present | LazyFree`.
                let pte_res = match fault.transition {
                    ModelTransition::Installed => {
                        let Ok(plan) = mm.pt.plan_map_page(key.va, PAGE_SIZE_4K) else {
                            return;
                        };
                        let Ok(deposit) = plan.prepare(fault.expected_paddr, desired_flags) else {
                            return;
                        };
                        mm.pt
                            .try_map_page_with(deposit)
                            .map_err(|e| e.into_parts().0)
                    }
                    ModelTransition::Updated | ModelTransition::Replaced => mm
                        .pt
                        .remap_page(key.va, fault.expected_paddr, desired_flags)
                        .map(|_| ()),
                };
                if pte_res.is_err() {
                    return;
                }
                if fault.write && page.state() == PageState::Writeback {
                    self.hits.writable_pte_during_writeback += 1;
                }

                // Now attempt slot publication (post-PTE write), matching `publish_prepared_fault_owner`.
                let pub_ok = match fault.transition {
                    ModelTransition::Updated => {
                        // Pre-fix `prepare_slot_publication` rejects non-Present/LazyFree
                        // as `BadState` before `apply_slot_publication`, then triggers
                        // `restore_mapping_preimage`!
                        matches!(page.state(), PageState::Present | PageState::LazyFree)
                            && mm
                                .slots
                                .get(&key)
                                .is_some_and(|s| Arc::ptr_eq(&s.page, page))
                    }
                    ModelTransition::Installed | ModelTransition::Replaced => {
                        if !matches!(page.state(), PageState::Present | PageState::LazyFree) {
                            false
                        } else {
                            let prev = mm.slots.remove(&key);
                            if let Some(prev_slot) = &prev
                                && !prev_slot.detach()
                            {
                                mm.slots.insert(key, prev_slot.clone());
                                false
                            } else {
                                let new_slot = Arc::new(MappingSlot::new(
                                    MappingId::new(1),
                                    mm.id,
                                    key.va,
                                    PageOrder::BASE,
                                    page.clone(),
                                    Some(RssKind::File),
                                ));
                                if new_slot.publish() {
                                    mm.slots.insert(key, new_slot);
                                    true
                                } else {
                                    if let Some(prev_slot) = prev
                                        && (!prev_slot.restore()
                                            || mm.slots.insert(key, prev_slot).is_some())
                                    {
                                        mm.gate.mark_needs_repair();
                                    }
                                    false
                                }
                            }
                        }
                    }
                };

                if !pub_ok {
                    // Window 2 (Bug 1): `apply_prepared_page_fault` calls
                    // `restore_mapping_preimage`, which detaches and tries `slot.restore()`.
                    // When the current/previous page is in `Writeback` or `Evicting`,
                    // `slot.restore()` fails and latches `mutation_gate.mark_needs_repair()`!
                    if let Some(existing) = mm.slots.remove(&key) {
                        let _ = existing.detach();
                        if !existing.restore() || mm.slots.insert(key, existing).is_some() {
                            mm.gate.mark_needs_repair();
                            if matches!(page.state(), PageState::Writeback | PageState::Evicting) {
                                self.hits.needs_repair_from_transient += 1;
                            }
                        }
                    }
                    // Restore PTE back to preimage.
                    match fault.preimage {
                        SnapshotPte::NotMapped => {
                            if let Ok((_, _, _, deferred)) = mm.pt.unmap_page_deferred(key.va) {
                                unsafe { deferred.reclaim() };
                            }
                        }
                        SnapshotPte::Mapped { paddr, flags } => {
                            let _ = mm.pt.remap_page(key.va, paddr, flags);
                        }
                    }
                } else {
                    self.oracle.mappings[fault.mm_idx][fault.va_idx] =
                        Some((fault.page_idx, fault.write));
                }
            }
            TransitionModel::Option1B => {
                let expected_paddr = fault.expected_paddr;
                let fault_preimage = fault.preimage;
                let fault_transition = fault.transition;
                let guard_result = page.with_fault_pte_graph(
                    fault.write,
                    &mut mm.pt,
                    |pt| match (fault_preimage, pt.query(key.va)) {
                        (SnapshotPte::NotMapped, Err(PagingError::NotMapped)) => true,
                        (SnapshotPte::Mapped { paddr, flags }, Ok((cur_paddr, cur_flags, _))) => {
                            paddr == cur_paddr && flags == cur_flags
                        }
                        _ => false,
                    },
                    |pt| match fault_transition {
                        ModelTransition::Installed => {
                            let plan = pt.plan_map_page(key.va, PAGE_SIZE_4K)?;
                            let deposit = plan.prepare(expected_paddr, desired_flags)?;
                            pt.try_map_page_with(deposit).map_err(|e| e.into_parts().0)
                        }
                        ModelTransition::Updated | ModelTransition::Replaced => pt
                            .remap_page(key.va, expected_paddr, desired_flags)
                            .map(|_| ()),
                    },
                );
                let cleared_lazy_free = match guard_result {
                    Ok(((), cleared)) => cleared,
                    Err(FaultPteGuardError::PteFailed {
                        cleared_lazy_free: true,
                        ..
                    }) => {
                        let _ = page.mark_lazy_free();
                        return;
                    }
                    Err(_) => return,
                };
                if fault.write && page.state() == PageState::Writeback {
                    self.hits.writable_pte_during_writeback += 1;
                }

                let pub_res: Result<(), StarryError> =
                    PageObject::classify_publish_state(page.state()).and_then(|()| {
                        match fault_transition {
                            ModelTransition::Updated => {
                                if mm
                                    .slots
                                    .get(&key)
                                    .is_none_or(|s| !Arc::ptr_eq(&s.page, page))
                                {
                                    return Err(StarryError::BadState);
                                }
                                page.check_slot_publishable_under_graph()
                            }
                            ModelTransition::Installed | ModelTransition::Replaced => {
                                let prev = mm.slots.remove(&key);
                                if let Some(prev_slot) = &prev
                                    && !prev_slot.detach()
                                {
                                    mm.slots.insert(key, prev_slot.clone());
                                    return Err(StarryError::BadState);
                                }
                                let new_slot = Arc::new(MappingSlot::new(
                                    MappingId::new(1),
                                    mm.id,
                                    key.va,
                                    PageOrder::BASE,
                                    page.clone(),
                                    Some(RssKind::File),
                                ));
                                match new_slot.publish_checked() {
                                    Ok(()) => {
                                        mm.slots.insert(key, new_slot);
                                        Ok(())
                                    }
                                    Err(err) => {
                                        if let Some(prev_slot) = prev
                                            && (!prev_slot.restore()
                                                || mm.slots.insert(key, prev_slot).is_some())
                                        {
                                            mm.gate.mark_needs_repair();
                                            return Err(StarryError::BadState);
                                        }
                                        Err(err)
                                    }
                                }
                            }
                        }
                    });

                if pub_res.is_err() {
                    // Option 1B: single-page PTE rollback only (no `restore_mapping_preimage`).
                    let rollback_ok = match fault_preimage {
                        SnapshotPte::NotMapped => match mm.pt.unmap_page_deferred(key.va) {
                            Ok((_, _, PAGE_SIZE_4K, deferred)) => {
                                // SAFETY: single-owner host test; no remote CPU TLB exists.
                                unsafe { deferred.reclaim() };
                                true
                            }
                            _ => false,
                        },
                        SnapshotPte::Mapped { paddr, flags } => {
                            mm.pt.remap_page(key.va, paddr, flags).is_ok()
                        }
                    };
                    if !rollback_ok {
                        mm.gate.mark_needs_repair();
                    } else if cleared_lazy_free {
                        let _ = page.mark_lazy_free();
                    }
                } else {
                    self.oracle.mappings[fault.mm_idx][fault.va_idx] =
                        Some((fault.page_idx, fault.write));
                }
            }
        }
    }

    fn step_begin_writeback(&mut self, page_idx: usize) {
        if self.active_writeback.is_some() {
            return;
        }
        let page = &self.pages[page_idx];
        let Ok(lease) = page.writeback_lease() else {
            return;
        };
        let Ok(rmap_snapshot) = page.rmap.try_snapshot() else {
            let _ = lease.cancel();
            return;
        };
        self.oracle.in_writeback[page_idx] = true;
        self.active_writeback = Some(ActiveWriteback {
            page_idx,
            lease,
            rmap_snapshot,
            cursor: 0,
            protected_ok: true,
        });
    }

    /// Writeback protection transition (`TransitionModel::PreFix` vs `TransitionModel::Option1B`):
    /// - `TransitionModel::PreFix` reproduces `mod.rs:3195, 3338-3375` (`3ad57090`):
    ///   stale rmap entries (missing key or replaced page) return `Err(BadState)`.
    /// - `TransitionModel::Option1B` invokes `AddrSpace::collect_live_protect_slots`
    ///   to filter stale rmap entries when `!mm.gate.needs_repair()`.
    fn step_writeback_protect(&mut self) {
        let Some(wb) = self.active_writeback.as_mut() else {
            return;
        };
        if wb.cursor >= wb.rmap_snapshot.len() {
            return;
        }
        let key = wb.rmap_snapshot[wb.cursor];
        wb.cursor += 1;
        let page = &self.pages[wb.page_idx];
        let Some(mm_idx) = self.mms.iter().position(|mm| mm.id == key.space_id) else {
            return;
        };
        let mm = &mut self.mms[mm_idx];
        if mm.gate.needs_repair() {
            wb.protected_ok = false;
            return;
        }
        let va_idx = TEST_VAS
            .iter()
            .position(|&va| va == key.va.as_usize())
            .unwrap();

        match self.mode {
            TransitionModel::PreFix => {
                // Window 3 (Bug 1): `mapping_slot_ranges` rejects stale rmap snapshot
                // with `Err(StarryError::BadState)`.
                let Some(slot) = mm.slots.get(&key) else {
                    wb.protected_ok = false;
                    self.hits.stale_rmap_bad_state += 1;
                    return;
                };
                if !Arc::ptr_eq(&slot.page, page) {
                    wb.protected_ok = false;
                    self.hits.stale_rmap_bad_state += 1;
                    return;
                }
                if let Ok((paddr, flags, _)) = mm.pt.query(key.va)
                    && flags.contains(MappingFlags::WRITE)
                    && mm
                        .pt
                        .remap_page(key.va, paddr, flags - MappingFlags::WRITE)
                        .is_ok()
                {
                    if let Some((p, _)) = self.oracle.mappings[mm_idx][va_idx] {
                        self.oracle.mappings[mm_idx][va_idx] = Some((p, false));
                    }
                }
            }
            TransitionModel::Option1B => {
                let requested = [(key, page.clone())];
                let live_pages = match AddrSpace::collect_live_protect_slots(
                    mm.id, &mm.slots, &mm.gate, &requested,
                ) {
                    Ok(live) => live,
                    Err(StarryError::BadState) => {
                        wb.protected_ok = false;
                        self.hits.stale_rmap_bad_state += 1;
                        return;
                    }
                    Err(_) => {
                        wb.protected_ok = false;
                        return;
                    }
                };
                for (live_key, _) in live_pages {
                    if let Ok((paddr, flags, _)) = mm.pt.query(live_key.va)
                        && flags.contains(MappingFlags::WRITE)
                        && mm
                            .pt
                            .remap_page(live_key.va, paddr, flags - MappingFlags::WRITE)
                            .is_ok()
                    {
                        if let Some((p, _)) = self.oracle.mappings[mm_idx][va_idx] {
                            self.oracle.mappings[mm_idx][va_idx] = Some((p, false));
                        }
                    }
                }
            }
        }
    }

    fn step_finish_writeback(&mut self, cancel: bool) {
        let Some(wb) = self.active_writeback.take() else {
            return;
        };
        self.oracle.in_writeback[wb.page_idx] = false;
        if cancel || !wb.protected_ok {
            let _ = wb.lease.cancel();
        } else {
            let _ = wb.lease.complete();
        }
    }

    fn step_begin_eviction(&mut self, page_idx: usize) {
        if self.active_eviction.is_some() {
            return;
        }
        let Ok(lease) = self.pages[page_idx].eviction_lease() else {
            return;
        };
        self.active_eviction = Some(ActiveEviction { page_idx, lease });
    }

    fn step_finish_eviction(&mut self) {
        let Some(ev) = self.active_eviction.take() else {
            return;
        };
        let _ = ev.lease.cancel();
        let _ = ev.page_idx;
    }

    fn step_munmap(&mut self, mm_idx: usize, va_idx: usize) {
        let mm = &mut self.mms[mm_idx];
        if mm.gate.needs_repair() {
            return;
        }
        let key = mm.key(va_idx);
        if let Some(slot) = mm.slots.remove(&key) {
            let _ = slot.detach();
            if let Ok((_, _, _, deferred)) = mm.pt.unmap_page_deferred(key.va) {
                unsafe { deferred.reclaim() };
            }
            self.oracle.mappings[mm_idx][va_idx] = None;
        }
    }

    fn check_invariants(&self, seed: u64, step: usize) -> Result<(), alloc::string::String> {
        // 1. No MM may enter `needs_repair` due to transient `Writeback`/`Evicting`
        //    or stale rmap snapshot.
        for (mm_idx, mm) in self.mms.iter().enumerate() {
            if mm.gate.needs_repair() && !self.oracle.needs_repair[mm_idx] {
                return Err(alloc::format!(
                    "Bug 1 violation (Window 2) at seed={seed} step={step}: mm[{mm_idx}] latched \
                     MutationGate::needs_repair()"
                ));
            }
        }
        // 2. No page in `PageState::Writeback` may have a writable PTE installed
        //    after a fault apply / writeback protection step.
        if self.hits.writable_pte_during_writeback > 0 {
            return Err(alloc::format!(
                "Bug 1 violation (Window 1) at seed={seed} step={step}: writable PTE installed \
                 while PageState == Writeback (count={})",
                self.hits.writable_pte_during_writeback
            ));
        }
        // 3. Stale rmap snapshots must not trigger `BadState` writeback failure.
        if self.hits.stale_rmap_bad_state > 0 {
            return Err(alloc::format!(
                "Bug 1 violation (Window 3) at seed={seed} step={step}: protect_mapping_slots \
                 rejected stale rmap snapshot with BadState (count={})",
                self.hits.stale_rmap_bad_state
            ));
        }
        // 4. Every live MappingSlot must match the physical frame in PageTable.
        for (mm_idx, mm) in self.mms.iter().enumerate() {
            if mm.gate.needs_repair() {
                continue;
            }
            for (va_idx, _) in TEST_VAS.iter().enumerate() {
                let key = mm.key(va_idx);
                match (mm.slots.get(&key), mm.pt.query(key.va)) {
                    (Some(slot), Ok((paddr, flags, _))) => {
                        if slot.state() != SlotState::Present || slot.mapped_paddr() != Some(paddr)
                        {
                            return Err(alloc::format!(
                                "slot/PTE mismatch at seed={seed} step={step} mm={mm_idx} \
                                 va={va_idx}"
                            ));
                        }
                        if slot.page.state() == PageState::Writeback
                            && flags.contains(MappingFlags::WRITE)
                            && self.active_writeback.as_ref().is_some_and(|wb| {
                                Arc::ptr_eq(&self.pages[wb.page_idx], &slot.page)
                                    && wb.cursor >= wb.rmap_snapshot.len()
                            })
                        {
                            return Err(alloc::format!(
                                "writable PTE survived completed writeback protect at seed={seed} \
                                 step={step}"
                            ));
                        }
                    }
                    (None, Err(PagingError::NotMapped)) => {}
                    _ => {
                        return Err(alloc::format!(
                            "oracle slot/PTE presence divergence at seed={seed} step={step} \
                             mm={mm_idx} va={va_idx}"
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

fn run_fuzz_campaign(
    mode: TransitionModel,
    seeds: u64,
    steps: usize,
    enforce_oracle: bool,
) -> (Bug1HitStats, Option<std::time::Duration>) {
    let campaign_start = Instant::now();
    let mut first_hit_elapsed = None;
    let mut totals = Bug1HitStats::default();
    for seed in 1..=seeds {
        let mut rng = SplitMix64::new(seed ^ 0xA5A5_5A5A_1234_5678);
        let mut harness = FuzzHarness::new(mode);
        for step in 0..steps {
            let op = rng.next_usize(10);
            let mm_idx = rng.next_usize(NUM_MMS);
            let va_idx = rng.next_usize(NUM_VAS);
            let page_idx = rng.next_usize(NUM_PAGES);
            let write = (rng.next_u64() & 1) == 1;
            match op {
                0..=2 => harness.step_prepare_fault(mm_idx, va_idx, page_idx, write),
                3..=4 => harness.step_apply_fault(),
                5 => harness.step_begin_writeback(page_idx),
                6 => harness.step_writeback_protect(),
                7 => harness.step_finish_writeback(rng.next_usize(4) == 0),
                8 => {
                    if harness.active_eviction.is_some() {
                        harness.step_finish_eviction();
                    } else {
                        harness.step_begin_eviction(page_idx);
                    }
                }
                _ => harness.step_munmap(mm_idx, va_idx),
            }
            if first_hit_elapsed.is_none() && harness.hits.total() > 0 {
                first_hit_elapsed = Some(campaign_start.elapsed());
            }
            if enforce_oracle {
                if let Err(msg) = harness.check_invariants(seed, step) {
                    let hit_time = campaign_start.elapsed();
                    harness.teardown();
                    panic!("{msg} (reproduced in {hit_time:?})");
                }
            }
        }
        totals.writable_pte_during_writeback += harness.hits.writable_pte_during_writeback;
        totals.needs_repair_from_transient += harness.hits.needs_repair_from_transient;
        totals.stale_rmap_bad_state += harness.hits.stale_rmap_bad_state;
        harness.teardown();
    }
    (totals, first_hit_elapsed)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn page_table_generic_host_allocator_smoke() {
    let alloc = MockHostAllocator::new();
    let data = alloc.alloc_data_frame();
    let page = PageObject::new_present_with_resident_kind(
        PageId::allocate(),
        FrameLease::borrowed(data, PAGE_SIZE_4K, None).unwrap(),
        Some(RssKind::File),
    );
    let mut pt = PageTable::<MockMeta, MockHostAllocator>::new(alloc.clone()).unwrap();
    let va = VirtAddr::from_usize(TEST_VAS[0]);
    let plan = pt.plan_map_page(va, PAGE_SIZE_4K).unwrap();
    let deposit = plan
        .prepare(
            page.frame().paddr(),
            MappingFlags::READ | MappingFlags::USER,
        )
        .unwrap();
    pt.try_map_page_with(deposit).unwrap();

    let mm_id = AddressSpaceId::allocate();
    let slot = MappingSlot::new(
        MappingId::new(1),
        mm_id,
        va,
        PageOrder::BASE,
        page.clone(),
        Some(RssKind::File),
    );
    assert!(slot.publish());
    assert_eq!(page.rmap.snapshot().len(), 1);

    let (mapped_pa, flags, size) = pt.query(va).unwrap();
    assert_eq!(mapped_pa, data);
    assert_eq!(flags, MappingFlags::READ | MappingFlags::USER);
    assert_eq!(size, PAGE_SIZE_4K);

    let gate = MutationGate::new();
    assert!(!gate.needs_repair());

    assert!(slot.detach());
    let (_, _, _, deferred) = pt.unmap_page_deferred(va).unwrap();
    // SAFETY: host test owns the page table exclusively.
    unsafe { deferred.reclaim() };
    drop(pt);
    drop(page);
    alloc.free_data_frame(data);
    assert_eq!(alloc.live_frames(), 0);
}

#[test]
fn prefixed_bug1_all_three_windows_reproduce_under_10ms() {
    let start = Instant::now();
    let (stats, first_hit) =
        run_fuzz_campaign(TransitionModel::PreFix, FUZZ_SEEDS, FUZZ_STEPS, false);
    let elapsed = start.elapsed();
    let first_hit = first_hit.expect("expected Bug 1 hit on pre-fix model");

    assert!(
        stats.writable_pte_during_writeback > 0,
        "expected Bug 1 Window 1 (writable PTE installed during Writeback), got {stats:?}"
    );
    assert!(
        stats.needs_repair_from_transient > 0,
        "expected Bug 1 Window 2 (MutationGate::needs_repair latched on transient state), got \
         {stats:?}"
    );
    assert!(
        stats.stale_rmap_bad_state > 0,
        "expected Bug 1 Window 3 (stale rmap snapshot rejected as BadState), got {stats:?}"
    );
    assert!(
        first_hit.as_millis() < 10 && stats.total() > 0,
        "first pre-fix deterministic reproduction must happen in <10ms;          \
         first_hit={first_hit:?} full_256x128_elapsed={elapsed:?} stats={stats:?}"
    );
    std::eprintln!(
        "PRE-FIX BUG 1 REPRODUCED: first_hit={first_hit:?}, full_256x128={elapsed:?}, \
         hits={stats:?}"
    );
}

/// Canonical Shadow Oracle fuzz invariant test.
///
/// Drives [`TransitionModel::Option1B`] (production `with_fault_pte_graph`,
/// `classify_publish_state`, `check_slot_publishable_under_graph`,
/// `publish_checked`, and `collect_live_protect_slots`) across all 256×128
/// steps and asserts zero violations. (Pre-fix `TransitionModel::PreFix`
/// failure windows are guarded by [`prefixed_bug1_all_three_windows_reproduce_under_10ms`].)
#[test]
fn splitmix64_fuzz_shadow_oracle_fault_vs_writeback() {
    let start = Instant::now();
    let (stats, _) = run_fuzz_campaign(TransitionModel::Option1B, FUZZ_SEEDS, FUZZ_STEPS, true);
    let elapsed = start.elapsed();
    assert_eq!(stats.total(), 0);
    std::eprintln!("OPTION 1B FUZZ ORACLE PASSED in {elapsed:?}");
}

/// Exhaustive `loom` concurrency verification of Option 1B fault write-enable
/// vs `writeback_lease` + `rmap` snapshot + `collect_live_protect_slots` +
/// `munmap` detach.
///
/// Models `with_fault_pte_graph` guarding the fault `PageState` check + PTE
/// write under `mapping_graph` and `collect_live_protect_slots` skipping stale
/// detached slots cleanly.
#[test]
fn loom_fault_write_enable_vs_writeback_protect() {
    let mut builder = LoomBuilder::new();
    builder.preemption_bound = Some(3);
    builder.check(|| {
        const STATE_PRESENT: u8 = 1;
        const STATE_WRITEBACK: u8 = 4;

        let page_state = LoomArc::new(LoomU8::new(STATE_PRESENT));
        let mapping_graph = LoomArc::new(LoomMutex::new(()));
        let aspace_lock = LoomArc::new(LoomMutex::new(()));
        let slot_present = LoomArc::new(LoomBool::new(true));
        let pte_writable = LoomArc::new(LoomBool::new(false));
        let rmap_present = LoomArc::new(LoomBool::new(true));

        // Thread 1: Fault write-enable (`prepare_page_fault` -> `apply_prepared_page_fault`).
        let t_fault = {
            let page_state = page_state.clone();
            let aspace_lock = aspace_lock.clone();
            let pte_writable = pte_writable.clone();
            let slot_present = slot_present.clone();
            let _mapping_graph = mapping_graph.clone();
            loom_thread::spawn(move || {
                // Pre-fix `prepare_page_fault` observes `Present` outside locks.
                let prepared_state = page_state.load(LoomOrdering::Acquire);
                if prepared_state != STATE_PRESENT {
                    return;
                }
                let _mm = aspace_lock.lock().unwrap();
                if !slot_present.load(LoomOrdering::Acquire) {
                    return;
                }
                let _graph = _mapping_graph.lock().unwrap();
                if page_state.load(LoomOrdering::Acquire) != STATE_PRESENT {
                    return;
                }
                pte_writable.store(true, LoomOrdering::Release);
            })
        };

        // Thread 2: `FilePageDomain::protect_dirty_page` (`writeback_lease` ->
        // `rmap.try_snapshot()` -> `aspace.lock()` -> `protect_mapping_slot`).
        let t_wb = {
            let page_state = page_state.clone();
            let mapping_graph = mapping_graph.clone();
            let aspace_lock = aspace_lock.clone();
            let slot_present = slot_present.clone();
            let pte_writable = pte_writable.clone();
            let rmap_present = rmap_present.clone();
            loom_thread::spawn(move || {
                let acquired = {
                    let _graph = mapping_graph.lock().unwrap();
                    page_state
                        .compare_exchange(
                            STATE_PRESENT,
                            STATE_WRITEBACK,
                            LoomOrdering::AcqRel,
                            LoomOrdering::Acquire,
                        )
                        .is_ok()
                };
                if !acquired {
                    return;
                }
                let rmap_saw_slot = rmap_present.load(LoomOrdering::Acquire);
                let _mm = aspace_lock.lock().unwrap();
                if rmap_saw_slot {
                    if !slot_present.load(LoomOrdering::Acquire) {
                        // Option 1B `collect_live_protect_slots` skips stale rmap cleanly.
                    } else {
                        pte_writable.store(false, LoomOrdering::Release);
                    }
                }
                // Check post-protection invariant while `WritebackLease` is still held:
                // no writable PTE may exist for a protected slot while `Writeback` is active.
                assert!(
                    !pte_writable.load(LoomOrdering::Acquire)
                        || !slot_present.load(LoomOrdering::Acquire),
                    "Bug 1 Loom race: writable PTE observed while WritebackLease is active"
                );
            })
        };

        // Thread 3: Concurrent `munmap` detaching the slot before writeback locks `aspace`.
        let t_munmap = {
            let aspace_lock = aspace_lock.clone();
            let slot_present = slot_present.clone();
            let pte_writable = pte_writable.clone();
            let rmap_present = rmap_present.clone();
            loom_thread::spawn(move || {
                let _mm = aspace_lock.lock().unwrap();
                slot_present.store(false, LoomOrdering::Release);
                pte_writable.store(false, LoomOrdering::Release);
                rmap_present.store(false, LoomOrdering::Release);
            })
        };

        t_fault.join().unwrap();
        t_wb.join().unwrap();
        t_munmap.join().unwrap();
    });
}

#[test]
fn option1b_post_pte_publish_failure_rolls_back_single_page_without_needs_repair() {
    let alloc = MockHostAllocator::new();
    let data = alloc.alloc_data_frame();
    let page = PageObject::new_present_with_resident_kind(
        PageId::allocate(),
        FrameLease::borrowed(data, PAGE_SIZE_4K, None).unwrap(),
        Some(RssKind::File),
    );
    assert!(page.mark_lazy_free());
    let mut pt = PageTable::<MockMeta, MockHostAllocator>::new(alloc.clone()).unwrap();
    let va = VirtAddr::from_usize(TEST_VAS[0]);
    let mm_id = AddressSpaceId::allocate();
    let gate = MutationGate::new();

    // 1. Atomic `with_fault_pte_graph` installs PTE and clears `LazyFree -> Present`.
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let (_, cleared_lazy_free) = page
        .with_fault_pte_graph(
            true,
            &mut pt,
            |pt| matches!(pt.query(va), Err(PagingError::NotMapped)),
            |pt| {
                let plan = pt.plan_map_page(va, PAGE_SIZE_4K)?;
                let deposit = plan.prepare(data, flags)?;
                pt.try_map_page_with(deposit).map_err(|e| e.into_parts().0)
            },
        )
        .unwrap();
    assert!(cleared_lazy_free);
    assert_eq!(page.state(), PageState::Present);

    // 2. Concurrent writeback starts between PTE write and slot publication.
    let lease = page.writeback_lease().unwrap();
    assert_eq!(page.state(), PageState::Writeback);

    let slot = MappingSlot::new(
        MappingId::new(1),
        mm_id,
        va,
        PageOrder::BASE,
        page.clone(),
        Some(RssKind::File),
    );
    assert!(matches!(
        slot.publish_checked(),
        Err(StarryError::ResourceBusy)
    ));
    assert_eq!(slot.state(), SlotState::Reserved);
    assert!(!gate.needs_repair());

    // 3. Single-page PTE rollback reclaims intermediate frames without `needs_repair`.
    let (_, _, unmapped_size, deferred) = pt.unmap_page_deferred(va).unwrap();
    assert_eq!(unmapped_size, PAGE_SIZE_4K);
    // SAFETY: host test owns the page table exclusively.
    unsafe { deferred.reclaim() };
    assert!(matches!(pt.query(va), Err(PagingError::NotMapped)));
    assert!(!gate.needs_repair());

    assert!(lease.cancel());
    assert!(page.mark_lazy_free());
    assert_eq!(page.state(), PageState::LazyFree);

    drop(pt);
    drop(page);
    alloc.free_data_frame(data);
    assert_eq!(alloc.live_frames(), 0);
}
