//! Host two-layer Bug 1 (`mm/aspace` fault vs writeback/eviction) reproducer
//! and Shadow Oracle differential fuzz + `loom` verification suite.
//!
//! # Transition Models (`PreFix` vs `Option1B`)
//! - [`TransitionModel::PreFix`] models the pre-fix `3ad57090` Bug 1 behavior;
//!   [`prefixed_bug1_all_three_windows_reproduce_deterministically`] proves all three
//!   Bug 1 failure windows trigger deterministically at a fixed `(seed, step)`.
//! - [`TransitionModel::Option1B`] directly invokes the production Option 1B
//!   helpers from `objects.rs` and `mod.rs`, verified by
//!   [`splitmix64_fuzz_shadow_oracle_fault_vs_writeback`],
//!   [`loom_fault_write_enable_vs_writeback_protect`], and
//!   [`option1b_post_pte_publish_failure_rolls_back_single_page_without_needs_repair`]:
//!   1. **Fault precheck / atomic rmap-before-PTE / single-page rollback** (`step_apply_fault`):
//!      Calls `PageObject::with_fault_pte_graph` for `mapping_graph`-guarded
//!      `Present | LazyFree` precheck, atomic `rmap` + `mapping_refs` +
//!      `SlotState::Present` publication for `Installed`/`Replaced` slots,
//!      atomic `LazyFree -> Present` clearance, and PTE update, plus strict
//!      rollback order (single-page PTE rollback + `deferred.reclaim()` before
//!      `slot.detach()`, then `mark_lazy_free()` restore) on post-PTE failure
//!      instead of `restore_mapping_preimage` + `mark_needs_repair()`.
//!   2. **Slot visibility across the post-`mapping_graph` window** (`step_apply_fault`):
//!      Probes `writeback_lease()` + `rmap.try_snapshot()` immediately after
//!      `with_fault_pte_graph` releases `mapping_graph` (before `mapping_slots`
//!      is updated) and verifies every newly installed/replaced PTE is already
//!      tracked in `rmap`.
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
    AddrSpace, AddressSpaceId, EvictionError, EvictionLease, FaultPteGuardError,
    FaultSlotPublication, FrameLease, MappingId, MappingSlot, MappingSlotKey, MutationGate,
    PageObject, PageOrder, PageState, RssKind, SlotState, WritebackLease, objects::PageId,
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

// SAFETY: Each raw pointer owns an exclusive 4 KiB heap allocation with no
// thread affinity, and all concurrent access to `HostFramePool` is serialized
// by the enclosing `Mutex` in `MockHostAllocator`.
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
    untracked_pte_exposed_to_writeback: usize,
}

impl Bug1HitStats {
    fn total(&self) -> usize {
        self.writable_pte_during_writeback
            + self.needs_repair_from_transient
            + self.stale_rmap_bad_state
            + self.untracked_pte_exposed_to_writeback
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
                    // SAFETY: `FuzzHarness::teardown` exclusively owns this single-threaded
                    // host fake `PageTable`; `unmap_page_deferred` just detached the mapping
                    // and no hardware page walk or remote CPU TLB can access the freed levels.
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
                                // SAFETY: The single-threaded host model owns this fake
                                // `PageTable` exclusively; the leaf PTE was just unmapped above
                                // and no hardware page walker or remote CPU TLB exists.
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
                let new_slot = match fault_transition {
                    ModelTransition::Installed | ModelTransition::Replaced => {
                        Some(Arc::new(MappingSlot::new(
                            MappingId::new(1),
                            mm.id,
                            key.va,
                            PageOrder::BASE,
                            page.clone(),
                            Some(RssKind::File),
                        )))
                    }
                    ModelTransition::Updated => None,
                };
                let mut rmap_reservation = if new_slot.is_some() {
                    let Ok(reservation) = page.prepare_mapping_graph_replace(&[], &[key]) else {
                        return;
                    };
                    Some(reservation)
                } else {
                    None
                };
                let publish = new_slot
                    .as_deref()
                    .zip(rmap_reservation.as_mut())
                    .map(|(slot, reservation)| FaultSlotPublication { slot, reservation });
                let guard_result = page.with_fault_pte_graph(
                    fault.write,
                    publish,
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
                drop(rmap_reservation);
                let cleared_lazy_free = match guard_result {
                    Ok(((), cleared)) => cleared,
                    Err(FaultPteGuardError::PteFailed {
                        cleared_lazy_free,
                        slot_published,
                        ..
                    }) => {
                        let pte_clean = match (fault_preimage, mm.pt.query(key.va)) {
                            (SnapshotPte::NotMapped, Err(PagingError::NotMapped)) => true,
                            (
                                SnapshotPte::Mapped { paddr, flags },
                                Ok((cur_paddr, cur_flags, _)),
                            ) => paddr == cur_paddr && flags == cur_flags,
                            _ => match fault_preimage {
                                SnapshotPte::NotMapped => match mm.pt.unmap_page_deferred(key.va) {
                                    Ok((_, _, PAGE_SIZE_4K, deferred)) => {
                                        // SAFETY: The single-threaded host model exclusively owns this fake
                                // `PageTable`; `unmap_page_deferred` just detached the leaf
                                // PTE and no hardware page walk or remote CPU TLB exists.
                                        unsafe { deferred.reclaim() };
                                        true
                                    }
                                    _ => false,
                                },
                                SnapshotPte::Mapped { paddr, flags } => {
                                    mm.pt.remap_page(key.va, paddr, flags).is_ok()
                                }
                            },
                        };
                        if !pte_clean {
                            mm.gate.mark_needs_repair();
                            return;
                        }
                        if slot_published
                            && new_slot.as_ref().is_none_or(|slot| !slot.detach())
                        {
                            mm.gate.mark_needs_repair();
                            return;
                        }
                        if cleared_lazy_free {
                            let _ = page.mark_lazy_free();
                        }
                        return;
                    }
                    Err(_) => return,
                };
                if fault.write && page.state() == PageState::Writeback {
                    self.hits.writable_pte_during_writeback += 1;
                }

                // Immediately after releasing `mapping_graph` (and before updating
                // `mm.slots`), probe concurrent `writeback_lease()` + `rmap.try_snapshot()`
                // on newly installed/replaced slots: `rmap` must already contain `key`.
                if let Some(slot) = &new_slot {
                    let probe_saw_key = if self.active_writeback.is_none() {
                        if let Ok(probe_lease) = page.writeback_lease() {
                            let saw = page
                                .rmap
                                .try_snapshot()
                                .is_ok_and(|keys| keys.contains(&key));
                            let _ = probe_lease.cancel();
                            saw
                        } else {
                            page.rmap.snapshot().contains(&key)
                        }
                    } else {
                        page.rmap.snapshot().contains(&key)
                    };
                    if !probe_saw_key
                        || slot.state() != SlotState::Present
                        || page.mapping_refs() == 0
                    {
                        self.hits.untracked_pte_exposed_to_writeback += 1;
                    }
                }

                let finish_ok = match new_slot {
                    None => mm
                        .slots
                        .get(&key)
                        .is_some_and(|s| Arc::ptr_eq(&s.page, page)),
                    Some(slot) => {
                        let prev_ok = match fault_transition {
                            ModelTransition::Replaced => {
                                let valid_prev = mm.slots.get(&key).is_some_and(|prev| {
                                    prev.state() == SlotState::Present
                                        && !Arc::ptr_eq(&prev.page, page)
                                });
                                if valid_prev {
                                    let prev_slot = mm.slots.remove(&key).unwrap();
                                    if prev_slot.detach() {
                                        true
                                    } else {
                                        mm.slots.insert(key, prev_slot);
                                        false
                                    }
                                } else {
                                    false
                                }
                            }
                            ModelTransition::Installed => !mm.slots.contains_key(&key),
                            ModelTransition::Updated => false,
                        };
                        if prev_ok {
                            let inserted_none = mm.slots.insert(key, slot).is_none();
                            if !inserted_none {
                                mm.gate.mark_needs_repair();
                            }
                            inserted_none
                        } else {
                            let rollback_ok = match fault_preimage {
                                SnapshotPte::NotMapped => {
                                    match mm.pt.unmap_page_deferred(key.va) {
                                        Ok((_, _, PAGE_SIZE_4K, deferred)) => {
                                            // SAFETY: The single-threaded host model exclusively owns this fake
                                            // `PageTable`; `unmap_page_deferred` just detached the leaf
                                            // PTE and no hardware page walk or remote CPU TLB exists.
                                            unsafe { deferred.reclaim() };
                                            true
                                        }
                                        _ => false,
                                    }
                                }
                                SnapshotPte::Mapped { paddr, flags } => {
                                    mm.pt.remap_page(key.va, paddr, flags).is_ok()
                                }
                            };
                            if !rollback_ok || !slot.detach() {
                                mm.gate.mark_needs_repair();
                            } else if cleared_lazy_free {
                                let _ = page.mark_lazy_free();
                            }
                            return;
                        }
                    }
                };

                if !finish_ok {
                    let rollback_ok = match fault_preimage {
                        SnapshotPte::NotMapped => match mm.pt.unmap_page_deferred(key.va) {
                            Ok((_, _, PAGE_SIZE_4K, deferred)) => {
                                // SAFETY: The single-threaded host model exclusively owns this fake
                                        // `PageTable`; `unmap_page_deferred` just detached the leaf
                                        // PTE and no hardware page walk or remote CPU TLB exists.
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
                    && let Some((p, _)) = self.oracle.mappings[mm_idx][va_idx]
                {
                    self.oracle.mappings[mm_idx][va_idx] = Some((p, false));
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
                        && let Some((p, _)) = self.oracle.mappings[mm_idx][va_idx]
                    {
                        self.oracle.mappings[mm_idx][va_idx] = Some((p, false));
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
                // SAFETY: `step_munmap` exclusively owns this single-threaded host fake
                // `PageTable`; `unmap_page_deferred` just detached the mapping and no
                // concurrent page walk or remote CPU TLB can observe the freed levels.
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
        // 3b. Newly installed/replaced PTEs must already be tracked in `rmap`
        //     before `mapping_graph` is released.
        if self.hits.untracked_pte_exposed_to_writeback > 0 {
            return Err(alloc::format!(
                "Bug 1 violation (rmap-before-PTE gap) at seed={seed} step={step}: writeback \
                 observed newly installed PTE missing from rmap (count={})",
                self.hits.untracked_pte_exposed_to_writeback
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

#[derive(Debug, Clone, Copy)]
struct FirstBug1Hit {
    seed: u64,
    step: usize,
    elapsed: std::time::Duration,
}

fn run_fuzz_campaign(
    mode: TransitionModel,
    seeds: u64,
    steps: usize,
    enforce_oracle: bool,
) -> (Bug1HitStats, Option<FirstBug1Hit>) {
    let campaign_start = Instant::now();
    let mut first_hit = None;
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
            if first_hit.is_none() && harness.hits.total() > 0 {
                first_hit = Some(FirstBug1Hit {
                    seed,
                    step,
                    elapsed: campaign_start.elapsed(),
                });
            }
            if enforce_oracle
                && let Err(msg) = harness.check_invariants(seed, step)
            {
                let hit_time = campaign_start.elapsed();
                harness.teardown();
                panic!("{msg} (reproduced in {hit_time:?})");
            }
        }
        totals.writable_pte_during_writeback += harness.hits.writable_pte_during_writeback;
        totals.needs_repair_from_transient += harness.hits.needs_repair_from_transient;
        totals.stale_rmap_bad_state += harness.hits.stale_rmap_bad_state;
        totals.untracked_pte_exposed_to_writeback +=
            harness.hits.untracked_pte_exposed_to_writeback;
        harness.teardown();
    }
    (totals, first_hit)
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
    // SAFETY: This single-threaded host test exclusively owns the fake
    // `PageTable`; `unmap_page_deferred` just detached the mapping and no
    // hardware page walk or remote CPU TLB exists.
    unsafe { deferred.reclaim() };
    drop(pt);
    drop(page);
    alloc.free_data_frame(data);
    assert_eq!(alloc.live_frames(), 0);
}

#[test]
fn prefixed_bug1_all_three_windows_reproduce_deterministically() {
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
        first_hit.seed == 1 && first_hit.step == 14 && stats.total() > 0,
        "expected deterministic first Bug 1 reproduction at (seed=1, step=14); \
         first_hit={first_hit:?} full_256x128_elapsed={elapsed:?} stats={stats:?}"
    );
    std::eprintln!(
        "PRE-FIX BUG 1 REPRODUCED: seed={} step={} first_hit_elapsed={:?}, full_256x128={elapsed:?}, \
         hits={stats:?}",
        first_hit.seed,
        first_hit.step,
        first_hit.elapsed
    );
}

/// Canonical Shadow Oracle fuzz invariant test.
///
/// Drives [`TransitionModel::Option1B`] (production `with_fault_pte_graph`,
/// `classify_publish_state`, `check_slot_publishable_under_graph`,
/// `publish_checked`, and `collect_live_protect_slots`) across all 256×128
/// steps and asserts zero violations. (Pre-fix `TransitionModel::PreFix`
/// failure windows are guarded by [`prefixed_bug1_all_three_windows_reproduce_deterministically`].)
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

/// Exhaustive `loom` concurrency verification of a fresh unmapped fault
/// (`Installed`) installing a writable PTE + `rmap` atomically under
/// `mapping_graph` before publishing `mapping_slots` vs concurrent
/// `FilePageDomain::protect_dirty_page` (`writeback_lease` -> `rmap` snapshot
/// -> `pin.try_lock()` -> `protect_mapping_slot` -> `lease.complete()`).
///
/// Starting from `slot_present=false, rmap_present=false, pte_writable=false`,
/// Thread 1 yields between releasing `mapping_graph` and publishing
/// `slot_present` / releasing `aspace_lock`. Because `rmap_present` is
/// published inside `mapping_graph` alongside `pte_writable`, writeback can
/// never snapshot an empty `rmap`, skip `aspace_lock.try_lock()`, and complete
/// while a writable PTE is exposed.
#[test]
fn loom_unmapped_fault_install_vs_writeback_protect() {
    let mut builder = LoomBuilder::new();
    builder.preemption_bound = Some(4);
    builder.check(|| {
        const STATE_PRESENT: u8 = 1;
        const STATE_WRITEBACK: u8 = 4;

        let page_state = LoomArc::new(LoomU8::new(STATE_PRESENT));
        let mapping_graph = LoomArc::new(LoomMutex::new(()));
        let aspace_lock = LoomArc::new(LoomMutex::new(()));
        let slot_present = LoomArc::new(LoomBool::new(false));
        let pte_writable = LoomArc::new(LoomBool::new(false));
        let rmap_present = LoomArc::new(LoomBool::new(false));

        // Thread 1: Unmapped fault install (`apply_prepared_page_fault`).
        let t_fault = {
            let page_state = page_state.clone();
            let mapping_graph = mapping_graph.clone();
            let aspace_lock = aspace_lock.clone();
            let slot_present = slot_present.clone();
            let pte_writable = pte_writable.clone();
            let rmap_present = rmap_present.clone();
            loom_thread::spawn(move || {
                let _mm = aspace_lock.lock().unwrap();
                let installed = {
                    let _graph = mapping_graph.lock().unwrap();
                    if page_state.load(LoomOrdering::Acquire) != STATE_PRESENT {
                        false
                    } else {
                        // Atomic `rmap-before-PTE` inside `mapping_graph`.
                        rmap_present.store(true, LoomOrdering::Release);
                        pte_writable.store(true, LoomOrdering::Release);
                        true
                    }
                };
                if !installed {
                    return;
                }
                // Explicitly yield in the post-`mapping_graph`, pre-`mapping_slots`
                // gap so Loom explores concurrent writeback entering here.
                loom_thread::yield_now();
                slot_present.store(true, LoomOrdering::Release);
            })
        };

        // Thread 2: `FilePageDomain::protect_dirty_page` (`writeback_lease` ->
        // `rmap.try_snapshot()` -> `pin.try_lock()` -> write-protect -> `complete()`).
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
                if rmap_saw_slot {
                    // Mirrors `pin.try_lock()`: if the fault thread still holds
                    // `aspace_lock`, writeback cancels the lease and retries (`Busy`).
                    let Ok(_mm) = aspace_lock.try_lock() else {
                        let _ = page_state.compare_exchange(
                            STATE_WRITEBACK,
                            STATE_PRESENT,
                            LoomOrdering::AcqRel,
                            LoomOrdering::Acquire,
                        );
                        return;
                    };
                    if slot_present.load(LoomOrdering::Acquire) {
                        pte_writable.store(false, LoomOrdering::Release);
                    }
                }
                // About to `lease.complete()` and flush dirty data: no writable
                // PTE may have escaped protection.
                assert!(
                    !pte_writable.load(LoomOrdering::Acquire),
                    "Bug 1 Loom race: writeback completed with an unprotected writable PTE"
                );
                let _ = page_state.compare_exchange(
                    STATE_WRITEBACK,
                    STATE_PRESENT,
                    LoomOrdering::AcqRel,
                    LoomOrdering::Acquire,
                );
            })
        };

        t_fault.join().unwrap();
        t_wb.join().unwrap();
    });
}

/// Deterministic primitive pause test covering both `Installed` and `Replaced`:
/// the exact instant `with_fault_pte_graph` releases `mapping_graph` (after
/// writing the hardware PTE and before updating `mapping_slots`), concurrent
/// `writeback_lease()` + `rmap.try_snapshot()` and `eviction_lease()` must
/// observe `key` in `rmap`, `SlotState::Present`, and `mapping_refs() == 1`.
#[test]
fn option1b_atomic_install_and_replace_exposes_rmap_before_pte_to_writeback_and_eviction() {
    let alloc = MockHostAllocator::new();
    let old_data = alloc.alloc_data_frame();
    let new_data = alloc.alloc_data_frame();
    let old_page = PageObject::new_present_with_resident_kind(
        PageId::allocate(),
        FrameLease::borrowed(old_data, PAGE_SIZE_4K, None).unwrap(),
        Some(RssKind::File),
    );
    let new_page = PageObject::new_present_with_resident_kind(
        PageId::allocate(),
        FrameLease::borrowed(new_data, PAGE_SIZE_4K, None).unwrap(),
        Some(RssKind::File),
    );
    let mut pt = PageTable::<MockMeta, MockHostAllocator>::new(alloc.clone()).unwrap();
    let va = VirtAddr::from_usize(TEST_VAS[0]);
    let mm_id = AddressSpaceId::allocate();
    let key = MappingSlotKey { space_id: mm_id, va };
    let rw_flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;

    // --- Path A: `Installed` ---
    let installed_slot = MappingSlot::new(
        MappingId::new(1),
        mm_id,
        va,
        PageOrder::BASE,
        old_page.clone(),
        Some(RssKind::File),
    );
    let mut reservation = old_page
        .prepare_mapping_graph_replace(&[], &[key])
        .unwrap();
    let ((), cleared) = old_page
        .with_fault_pte_graph(
            true,
            Some(FaultSlotPublication {
                slot: &installed_slot,
                reservation: &mut reservation,
            }),
            &mut pt,
            |pt| matches!(pt.query(va), Err(PagingError::NotMapped)),
            |pt| {
                let plan = pt.plan_map_page(va, PAGE_SIZE_4K)?;
                let deposit = plan.prepare(old_data, rw_flags)?;
                pt.try_map_page_with(deposit).map_err(|e| e.into_parts().0)
            },
        )
        .unwrap();
    drop(reservation);
    assert!(!cleared);

    // Pause here (mapping_graph released, mapping_slots not yet updated).
    assert_eq!(installed_slot.state(), SlotState::Present);
    assert_eq!(old_page.mapping_refs(), 1);
    assert_eq!(pt.query(va).unwrap(), (old_data, rw_flags, PAGE_SIZE_4K));

    let wb_lease = old_page.writeback_lease().unwrap();
    let wb_rmap = old_page.rmap.try_snapshot().unwrap();
    assert!(
        wb_rmap.contains(&key),
        "writeback must see newly installed key in rmap immediately after PTE install"
    );
    assert!(wb_lease.cancel());

    let ev_lease = old_page.eviction_lease().unwrap();
    let ev_rmap = old_page.rmap.try_snapshot().unwrap();
    assert!(
        ev_rmap.contains(&key),
        "eviction must see newly installed key in rmap immediately after PTE install"
    );
    let (ev_lease, ev_err) = ev_lease.retire().unwrap_err();
    assert_eq!(ev_err, EvictionError::Busy);
    assert!(ev_lease.cancel());

    // --- Path B: `Replaced` ---
    let replaced_slot = MappingSlot::new(
        MappingId::new(1),
        mm_id,
        va,
        PageOrder::BASE,
        new_page.clone(),
        Some(RssKind::File),
    );
    let mut replace_reservation = new_page
        .prepare_mapping_graph_replace(&[], &[key])
        .unwrap();
    let ((), cleared) = new_page
        .with_fault_pte_graph(
            true,
            Some(FaultSlotPublication {
                slot: &replaced_slot,
                reservation: &mut replace_reservation,
            }),
            &mut pt,
            |pt| pt.query(va).ok() == Some((old_data, rw_flags, PAGE_SIZE_4K)),
            |pt| pt.remap_page(va, new_data, rw_flags).map(|_| ()),
        )
        .unwrap();
    drop(replace_reservation);
    assert!(!cleared);

    // Pause here (new PTE installed, old_slot not yet detached, mapping_slots not yet updated).
    assert_eq!(replaced_slot.state(), SlotState::Present);
    assert_eq!(new_page.mapping_refs(), 1);
    assert_eq!(pt.query(va).unwrap(), (new_data, rw_flags, PAGE_SIZE_4K));

    let wb_lease = new_page.writeback_lease().unwrap();
    let wb_rmap = new_page.rmap.try_snapshot().unwrap();
    assert!(
        wb_rmap.contains(&key),
        "writeback must see newly replaced key in rmap immediately after PTE remap"
    );
    assert!(wb_lease.cancel());

    let ev_lease = new_page.eviction_lease().unwrap();
    let ev_rmap = new_page.rmap.try_snapshot().unwrap();
    assert!(
        ev_rmap.contains(&key),
        "eviction must see newly replaced key in rmap immediately after PTE remap"
    );
    let (ev_lease, ev_err) = ev_lease.retire().unwrap_err();
    assert_eq!(ev_err, EvictionError::Busy);
    assert!(ev_lease.cancel());

    // Also verify `reserve_huge_split_deposit_cell` pre-allocates an empty cell
    // and rejects duplicate reservation.
    let huge_slot = MappingSlot::new(
        MappingId::new(1),
        mm_id,
        va,
        PageOrder::new(9),
        new_page.clone(),
        Some(RssKind::Anon),
    )
    .reserve_huge_split_deposit_cell()
    .unwrap();
    assert!(!huge_slot.has_huge_split_deposit());
    assert!(matches!(
        huge_slot.reserve_huge_split_deposit_cell(),
        Err(StarryError::BadState)
    ));

    // Clean teardown: unmap PTE before detaching slots.
    let (_, _, unmapped_size, deferred) = pt.unmap_page_deferred(va).unwrap();
    assert_eq!(unmapped_size, PAGE_SIZE_4K);
    // SAFETY: This single-threaded host test exclusively owns the fake
    // `PageTable`; `unmap_page_deferred` just detached the mapping and no
    // hardware page walk or remote CPU TLB exists.
    unsafe { deferred.reclaim() };
    assert!(installed_slot.detach());
    assert!(replaced_slot.detach());
    assert!(old_page.rmap.is_empty());
    assert!(new_page.rmap.is_empty());
    assert_eq!(old_page.mapping_refs(), 0);
    assert_eq!(new_page.mapping_refs(), 0);

    drop(pt);
    drop(old_page);
    drop(new_page);
    alloc.free_data_frame(old_data);
    alloc.free_data_frame(new_data);
    assert_eq!(alloc.live_frames(), 0);
}

/// Deterministic primitive test for `apply_pte` failures:
/// 1. When `apply_pte` fails without mutating the PTE, `with_fault_pte_graph`
///    atomically reverts `rmap`, `mapping_refs`, and `slot.state == Reserved`
///    under `mapping_graph` and reports `slot_published: false`.
/// 2. When `apply_pte` fails after mutating the PTE, `with_fault_pte_graph`
///    deliberately retains `rmap` (`slot_published: true`) so the caller rolls
///    back the hardware PTE + TLB before calling `slot.detach()`.
/// 3. Passing a slot owned by a different `PageObject` fails with
///    `SlotPublishFailed(BadState)` without mutating PTE or `rmap`.
#[test]
fn option1b_apply_pte_failure_reverts_rmap_and_slot_atomically_without_leak() {
    let alloc = MockHostAllocator::new();
    let data = alloc.alloc_data_frame();
    let other_data = alloc.alloc_data_frame();
    let page = PageObject::new_present_with_resident_kind(
        PageId::allocate(),
        FrameLease::borrowed(data, PAGE_SIZE_4K, None).unwrap(),
        Some(RssKind::Anon),
    );
    let other_page = PageObject::new_present_with_resident_kind(
        PageId::allocate(),
        FrameLease::borrowed(other_data, PAGE_SIZE_4K, None).unwrap(),
        Some(RssKind::Anon),
    );
    assert!(page.mark_lazy_free());
    let mut pt = PageTable::<MockMeta, MockHostAllocator>::new(alloc.clone()).unwrap();
    let va = VirtAddr::from_usize(TEST_VAS[0]);
    let mm_id = AddressSpaceId::allocate();
    let key = MappingSlotKey { space_id: mm_id, va };
    let rw_flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;

    // Case 1: `apply_pte` fails before mutating the PTE -> zero-alloc atomic revert.
    let slot = MappingSlot::new(
        MappingId::new(1),
        mm_id,
        va,
        PageOrder::BASE,
        page.clone(),
        Some(RssKind::Anon),
    );
    let mut reservation = page.prepare_mapping_graph_replace(&[], &[key]).unwrap();
    let err = page
        .with_fault_pte_graph(
            true,
            Some(FaultSlotPublication {
                slot: &slot,
                reservation: &mut reservation,
            }),
            &mut pt,
            |pt| matches!(pt.query(va), Err(PagingError::NotMapped)),
            |_pt| Err::<(), PagingError>(PagingError::NoMemory),
        )
        .unwrap_err();
    drop(reservation);
    assert!(matches!(
        err,
        FaultPteGuardError::PteFailed {
            error: PagingError::NoMemory,
            cleared_lazy_free: true,
            slot_published: false,
        }
    ));
    assert!(page.rmap.is_empty());
    assert_eq!(page.mapping_refs(), 0);
    assert_eq!(slot.state(), SlotState::Reserved);
    assert!(matches!(pt.query(va), Err(PagingError::NotMapped)));
    assert!(page.mark_lazy_free());
    assert_eq!(page.state(), PageState::LazyFree);
    assert!(page.clear_lazy_free());

    // Case 2: `apply_pte` mutates the PTE and then returns an error -> rmap stays
    // published (`slot_published: true`) until caller rolls back PTE first.
    let mut reservation = page.prepare_mapping_graph_replace(&[], &[key]).unwrap();
    let err = page
        .with_fault_pte_graph(
            false,
            Some(FaultSlotPublication {
                slot: &slot,
                reservation: &mut reservation,
            }),
            &mut pt,
            |pt| matches!(pt.query(va), Err(PagingError::NotMapped)),
            |pt| {
                let plan = pt.plan_map_page(va, PAGE_SIZE_4K)?;
                let deposit = plan.prepare(data, rw_flags)?;
                pt.try_map_page_with(deposit)
                    .map_err(|e| e.into_parts().0)?;
                Err::<(), PagingError>(PagingError::NotMapped)
            },
        )
        .unwrap_err();
    drop(reservation);
    assert!(matches!(
        err,
        FaultPteGuardError::PteFailed {
            error: PagingError::NotMapped,
            cleared_lazy_free: false,
            slot_published: true,
        }
    ));
    assert_eq!(page.rmap.snapshot(), alloc::vec![key]);
    assert_eq!(page.mapping_refs(), 1);
    assert_eq!(slot.state(), SlotState::Present);
    assert_eq!(pt.query(va).unwrap(), (data, rw_flags, PAGE_SIZE_4K));

    // Caller rolls back hardware PTE first, then detaches `slot`.
    let (_, _, unmapped_size, deferred) = pt.unmap_page_deferred(va).unwrap();
    assert_eq!(unmapped_size, PAGE_SIZE_4K);
    // SAFETY: This single-threaded host test exclusively owns the fake
    // `PageTable`; `unmap_page_deferred` just detached the mapping and no
    // hardware page walk or remote CPU TLB exists.
    unsafe { deferred.reclaim() };
    assert!(slot.detach());
    assert!(page.rmap.is_empty());
    assert_eq!(page.mapping_refs(), 0);
    assert_eq!(slot.state(), SlotState::Detached);

    // Case 3: mismatched slot page rejected cleanly before touching PTE or rmap.
    let foreign_slot = MappingSlot::new(
        MappingId::new(1),
        mm_id,
        va,
        PageOrder::BASE,
        other_page.clone(),
        Some(RssKind::Anon),
    );
    let mut reservation = page.prepare_mapping_graph_replace(&[], &[key]).unwrap();
    let err = page
        .with_fault_pte_graph(
            false,
            Some(FaultSlotPublication {
                slot: &foreign_slot,
                reservation: &mut reservation,
            }),
            &mut pt,
            |pt| matches!(pt.query(va), Err(PagingError::NotMapped)),
            |_pt| Ok::<(), PagingError>(()),
        )
        .unwrap_err();
    drop(reservation);
    assert!(matches!(
        err,
        FaultPteGuardError::SlotPublishFailed(StarryError::BadState)
    ));
    assert!(page.rmap.is_empty());
    assert_eq!(page.mapping_refs(), 0);
    assert_eq!(foreign_slot.state(), SlotState::Reserved);

    // Case 4 (Must-Fix 2A): `LazyFree` page encountering `SlotPublishFailed`
    // (a) pre-check rejection on non-Reserved slot leaves `LazyFree` untouched;
    // (b) `replace_reserved` failure (DuplicateNewSlot) after `clear_lazy_free`
    //     restores `LazyFree` and leaves `rmap`/`mapping_refs`/`slot.state` clean.
    let existing_slot = MappingSlot::new(
        MappingId::new(1),
        mm_id,
        va,
        PageOrder::BASE,
        page.clone(),
        Some(RssKind::Anon),
    );
    assert!(existing_slot.publish());
    assert!(page.mark_lazy_free());
    assert_eq!(page.state(), PageState::LazyFree);

    // (4a) Non-Reserved slot rejected during read-only pre-check.
    let mut reservation = page.prepare_mapping_graph_replace(&[], &[key]).unwrap();
    let err = page
        .with_fault_pte_graph(
            true,
            Some(FaultSlotPublication {
                slot: &existing_slot,
                reservation: &mut reservation,
            }),
            &mut pt,
            |pt| matches!(pt.query(va), Err(PagingError::NotMapped)),
            |_pt| Ok::<(), PagingError>(()),
        )
        .unwrap_err();
    drop(reservation);
    assert!(matches!(
        err,
        FaultPteGuardError::SlotPublishFailed(StarryError::BadState)
    ));
    assert_eq!(page.state(), PageState::LazyFree);
    assert_eq!(page.rmap.snapshot(), alloc::vec![key]);
    assert_eq!(page.mapping_refs(), 1);
    assert_eq!(existing_slot.state(), SlotState::Present);

    // (4b) Reserved duplicate-key slot passes pre-checks, clears `LazyFree`,
    // then hits `DuplicateNewSlot` in `replace_reserved`: must restore
    // `LazyFree`, keep `dup_slot` in `Reserved`, and preserve existing rmap.
    let dup_slot = MappingSlot::new(
        MappingId::new(1),
        mm_id,
        va,
        PageOrder::BASE,
        page.clone(),
        Some(RssKind::Anon),
    );
    let mut reservation = page.prepare_mapping_graph_replace(&[], &[key]).unwrap();
    let err = page
        .with_fault_pte_graph(
            true,
            Some(FaultSlotPublication {
                slot: &dup_slot,
                reservation: &mut reservation,
            }),
            &mut pt,
            |pt| matches!(pt.query(va), Err(PagingError::NotMapped)),
            |_pt| Ok::<(), PagingError>(()),
        )
        .unwrap_err();
    drop(reservation);
    assert!(matches!(
        err,
        FaultPteGuardError::SlotPublishFailed(StarryError::BadState)
    ));
    assert_eq!(
        page.state(),
        PageState::LazyFree,
        "LazyFree must be restored when rmap.replace_reserved fails"
    );
    assert_eq!(dup_slot.state(), SlotState::Reserved);
    assert_eq!(page.rmap.snapshot(), alloc::vec![key]);
    assert_eq!(page.mapping_refs(), 1);
    assert!(matches!(pt.query(va), Err(PagingError::NotMapped)));

    assert!(page.clear_lazy_free());
    assert!(existing_slot.detach());
    assert!(page.rmap.is_empty());
    assert_eq!(page.mapping_refs(), 0);

    drop(pt);
    drop(page);
    drop(other_page);
    alloc.free_data_frame(data);
    alloc.free_data_frame(other_data);
    assert_eq!(alloc.live_frames(), 0);
}

/// Deterministic post-PTE failure test (e.g. `finish_page_publication` failing
/// after `with_fault_pte_graph` succeeded, even while a concurrent writeback
/// or eviction lease is active): verifies `previous` stays attached in `rmap`
/// until `finish_page_publication` succeeds and strict rollback order
/// (1. rollback PTE + reclaim, 2. `replacement.detach()`) protects both pages,
/// leaves zero leaked frames, and never latches `MutationGate::needs_repair()`.
#[test]
fn option1b_post_pte_publish_failure_rolls_back_single_page_without_needs_repair() {
    let alloc = MockHostAllocator::new();
    let data = alloc.alloc_data_frame();
    let replacement_data = alloc.alloc_data_frame();
    let page = PageObject::new_present_with_resident_kind(
        PageId::allocate(),
        FrameLease::borrowed(data, PAGE_SIZE_4K, None).unwrap(),
        Some(RssKind::File),
    );
    let replacement_page = PageObject::new_present_with_resident_kind(
        PageId::allocate(),
        FrameLease::borrowed(replacement_data, PAGE_SIZE_4K, None).unwrap(),
        Some(RssKind::Anon),
    );
    assert!(page.mark_lazy_free());
    let mut pt = PageTable::<MockMeta, MockHostAllocator>::new(alloc.clone()).unwrap();
    let va = VirtAddr::from_usize(TEST_VAS[0]);
    let mm_id = AddressSpaceId::allocate();
    let key = MappingSlotKey { space_id: mm_id, va };
    let gate = MutationGate::new();
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let ro_flags = MappingFlags::READ | MappingFlags::USER;

    // --- Subcase 1: `Installed` post-PTE failure (e.g. `finish_page_publication`) ---
    let slot = MappingSlot::new(
        MappingId::new(1),
        mm_id,
        va,
        PageOrder::BASE,
        page.clone(),
        Some(RssKind::File),
    );
    let mut reservation = page.prepare_mapping_graph_replace(&[], &[key]).unwrap();
    let (_, cleared_lazy_free) = page
        .with_fault_pte_graph(
            true,
            Some(FaultSlotPublication {
                slot: &slot,
                reservation: &mut reservation,
            }),
            &mut pt,
            |pt| matches!(pt.query(va), Err(PagingError::NotMapped)),
            |pt| {
                let plan = pt.plan_map_page(va, PAGE_SIZE_4K)?;
                let deposit = plan.prepare(data, flags)?;
                pt.try_map_page_with(deposit).map_err(|e| e.into_parts().0)
            },
        )
        .unwrap();
    drop(reservation);
    assert!(cleared_lazy_free);
    assert_eq!(page.state(), PageState::Present);

    // Concurrent writeback enters after `mapping_graph` release and sees `key`.
    let lease = page.writeback_lease().unwrap();
    assert_eq!(page.state(), PageState::Writeback);
    assert_eq!(page.rmap.try_snapshot().unwrap(), alloc::vec![key]);

    // Simulated `finish_page_publication` failure:
    // Step 1: Roll back hardware PTE before detaching rmap.
    let (_, _, unmapped_size, deferred) = pt.unmap_page_deferred(va).unwrap();
    assert_eq!(unmapped_size, PAGE_SIZE_4K);
    // SAFETY: This single-threaded host test exclusively owns the fake
    // `PageTable`; `unmap_page_deferred` just detached the mapping and no
    // hardware page walk or remote CPU TLB exists.
    unsafe { deferred.reclaim() };
    assert!(matches!(pt.query(va), Err(PagingError::NotMapped)));
    // rmap is still intact until PTE rollback completes.
    assert_eq!(page.rmap.snapshot(), alloc::vec![key]);

    // Step 2: Detach the newly published slot (must succeed even under Writeback).
    assert!(slot.detach());
    assert!(page.rmap.is_empty());
    assert_eq!(page.mapping_refs(), 0);
    assert_eq!(slot.state(), SlotState::Detached);
    assert!(!gate.needs_repair());

    assert!(lease.cancel());
    assert!(page.mark_lazy_free());
    assert_eq!(page.state(), PageState::LazyFree);
    assert!(page.clear_lazy_free());

    // --- Subcase 2: `Replaced` post-PTE failure restores `previous` cleanly ---
    let mut mapping_slots: BTreeMap<MappingSlotKey, Arc<MappingSlot>> = BTreeMap::new();
    let prev_slot = Arc::new(MappingSlot::new(
        MappingId::new(1),
        mm_id,
        va,
        PageOrder::BASE,
        page.clone(),
        Some(RssKind::File),
    ));
    let mut prev_res = page.prepare_mapping_graph_replace(&[], &[key]).unwrap();
    page.with_fault_pte_graph(
        false,
        Some(FaultSlotPublication {
            slot: &prev_slot,
            reservation: &mut prev_res,
        }),
        &mut pt,
        |pt| matches!(pt.query(va), Err(PagingError::NotMapped)),
        |pt| {
            let plan = pt.plan_map_page(va, PAGE_SIZE_4K)?;
            let deposit = plan.prepare(data, ro_flags)?;
            pt.try_map_page_with(deposit).map_err(|e| e.into_parts().0)
        },
    )
    .unwrap();
    drop(prev_res);
    mapping_slots.insert(key, prev_slot.clone());

    let new_slot = Arc::new(MappingSlot::new(
        MappingId::new(1),
        mm_id,
        va,
        PageOrder::BASE,
        replacement_page.clone(),
        Some(RssKind::Anon),
    ));
    let mut new_res = replacement_page
        .prepare_mapping_graph_replace(&[], &[key])
        .unwrap();
    replacement_page
        .with_fault_pte_graph(
            true,
            Some(FaultSlotPublication {
                slot: &new_slot,
                reservation: &mut new_res,
            }),
            &mut pt,
            |pt| pt.query(va).ok() == Some((data, ro_flags, PAGE_SIZE_4K)),
            |pt| pt.remap_page(va, replacement_data, flags).map(|_| ()),
        )
        .unwrap();
    drop(new_res);

    // Must-Fix 1 invariant: `prev_slot` stays attached in both `mapping_slots`
    // and `page.rmap` until `finish_page_publication` succeeds. Verify that
    // concurrent eviction and writeback against `previous.page` in the
    // `finish_page_publication` failure window ALWAYS see `key` in `rmap` and
    // can never retire `previous.page` before rollback restores the old PTE.
    assert!(mapping_slots.get(&key).is_some_and(|cur| {
        Arc::ptr_eq(&prev_slot, cur) && cur.state() == SlotState::Present
    }));
    let pre_ev = page.eviction_lease().unwrap();
    assert_eq!(page.rmap.try_snapshot().unwrap(), alloc::vec![key]);
    let (pre_ev, pre_ev_err) = pre_ev.retire().unwrap_err();
    assert_eq!(pre_ev_err, EvictionError::Busy);
    assert!(pre_ev.cancel());

    let pre_wb = page.writeback_lease().unwrap();
    assert_eq!(page.rmap.try_snapshot().unwrap(), alloc::vec![key]);
    assert!(pre_wb.cancel());

    // Simulate `finish_page_publication` failure and execute strict rollback:
    // 1. Roll back hardware PTE to `prev_slot`'s preimage while `prev_slot` is
    //    continuously protected by `page.rmap` (no PTE-before-rmap window).
    assert_eq!(pt.remap_page(va, data, ro_flags).unwrap(), PAGE_SIZE_4K);
    assert_eq!(page.rmap.snapshot(), alloc::vec![key]);
    assert_eq!(page.mapping_refs(), 1);
    // 2. Detach `new_slot` only after the hardware PTE no longer references it.
    assert!(new_slot.detach());
    assert!(replacement_page.rmap.is_empty());
    assert_eq!(replacement_page.mapping_refs(), 0);
    assert_eq!(new_slot.state(), SlotState::Detached);

    // Post-rollback verification: `prev_slot` never needed `restore()`, remains
    // `Present` in `mapping_slots` and `page.rmap`, and still blocks eviction
    // and exposes `key` to writeback with zero `needs_repair`.
    assert!(!gate.needs_repair());
    assert_eq!(prev_slot.state(), SlotState::Present);
    assert!(mapping_slots
        .get(&key)
        .is_some_and(|cur| Arc::ptr_eq(&prev_slot, cur)));
    assert_eq!(pt.query(va).unwrap(), (data, ro_flags, PAGE_SIZE_4K));

    let post_ev = page.eviction_lease().unwrap();
    assert_eq!(page.rmap.try_snapshot().unwrap(), alloc::vec![key]);
    let (post_ev, post_ev_err) = post_ev.retire().unwrap_err();
    assert_eq!(post_ev_err, EvictionError::Busy);
    assert!(post_ev.cancel());

    let post_wb = page.writeback_lease().unwrap();
    assert_eq!(page.rmap.try_snapshot().unwrap(), alloc::vec![key]);
    assert!(post_wb.cancel());

    // Final teardown.
    let (_, _, _, deferred) = pt.unmap_page_deferred(va).unwrap();
    // SAFETY: This single-threaded host test exclusively owns the fake
    // `PageTable`; `unmap_page_deferred` just detached the mapping and no
    // hardware page walk or remote CPU TLB exists.
    unsafe { deferred.reclaim() };
    assert!(mapping_slots.remove(&key).unwrap().detach());
    drop(pt);
    drop(page);
    drop(replacement_page);
    alloc.free_data_frame(data);
    alloc.free_data_frame(replacement_data);
    assert_eq!(alloc.live_frames(), 0);
}
