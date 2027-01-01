use alloc::{boxed::Box, vec::Vec};
use core::{
    cell::UnsafeCell,
    num::NonZeroUsize,
    sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
};

use ax_sync::RawSpinLock;

use super::{BufferHandoffState, BufferPoolStats, ContiguousBufferConfig, PoolGrowthPolicy};
use crate::{ContiguousArray, DeviceDma, DmaAccessError, DmaError};

const SLOT_UNINIT: u8 = 0;
const SLOT_FREE: u8 = 1;
const SLOT_CHECKED_OUT: u8 = 2;
const SLOT_RETURNING: u8 = 3;
const SLOT_QUARANTINED: u8 = 4;
const SLOT_RETIRED: u8 = 5;

const HANDOFF_CPU_OWNED: u8 = 0;
const HANDOFF_PREPARED: u8 = 1;
const HANDOFF_IN_FLIGHT: u8 = 2;
const HANDOFF_QUARANTINED: u8 = 3;

static NEXT_POOL_ID: AtomicUsize = AtomicUsize::new(0);

pub(super) struct PoolShared {
    pool_id: NonZeroUsize,
    dev: DeviceDma,
    config: ContiguousBufferConfig,
    growth: PoolGrowthPolicy,
    slots: Box<[PoolSlot]>,
    lists: RawSpinLock<PoolLists>,
    grow_state: RawSpinLock<GrowState>,
    quarantined: AtomicBool,
    counters: PoolCounters,
}

// SAFETY: `slots` has an immutable address and length after construction. Each
// `PoolSlot::backing` is written only under exclusive construction or for a
// slot exclusively reserved from `grow_state` while `SLOT_UNINIT`, read/written
// while `SLOT_CHECKED_OUT` only by the unique `!Sync` token carrying the
// matching generation, and dropped only inside `PoolShared::drop`. All other
// fields are atomic, guarded by `RawSpinLock`, or use the target-selected
// `PoolU64` / `PoolCounters` synchronization wrapper.
unsafe impl Send for PoolShared {}
unsafe impl Sync for PoolShared {}

impl PoolShared {
    pub(super) fn create_strict(
        dev: DeviceDma,
        config: ContiguousBufferConfig,
        initial_cap: usize,
        growth: PoolGrowthPolicy,
    ) -> Result<Self, DmaError> {
        let max_capacity = match growth {
            PoolGrowthPolicy::Fixed => initial_cap,
            PoolGrowthPolicy::Growable { max_capacity } => {
                if max_capacity < initial_cap {
                    return Err(DmaError::NoMemory);
                }
                max_capacity
            }
        };
        let init_allocs = u64::try_from(initial_cap).map_err(|_| DmaError::NoMemory)?;
        let mut shared = Self::allocate_shell(dev, config, growth, initial_cap, max_capacity)?;
        let lists = shared.lists.get_mut();
        for index in 0..initial_cap {
            let backing = allocate_backing(&shared.dev, &shared.config)?;
            // SAFETY: `shared` has not been wrapped in `Arc` yet; this loop has
            // exclusive ownership of every slot.
            unsafe {
                shared.slots[index].init_backing(backing);
            }
            let pushed = lists.local_free.push(index);
            debug_assert!(pushed, "preallocated free list must fit initial_cap");
        }
        shared.counters.set_init_allocs(init_allocs);
        shared.grow_state.get_mut().init_allocated(initial_cap);
        Ok(shared)
    }

    fn allocate_shell(
        dev: DeviceDma,
        config: ContiguousBufferConfig,
        growth: PoolGrowthPolicy,
        initial_cap: usize,
        max_capacity: usize,
    ) -> Result<Self, DmaError> {
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(max_capacity)
            .map_err(|_| DmaError::NoMemory)?;
        for _ in 0..max_capacity {
            slots.push(PoolSlot::uninit());
        }
        Ok(Self {
            pool_id: reserve_pool_id(),
            dev,
            config,
            growth,
            slots: slots.into_boxed_slice(),
            lists: RawSpinLock::new_initialized(PoolLists {
                local_free: FixedIndexRing::try_new(max_capacity)?,
                remote_return: FixedIndexRing::try_new(max_capacity)?,
            }),
            grow_state: RawSpinLock::new_initialized(GrowState::try_new(
                initial_cap,
                max_capacity,
                growth,
            )?),
            quarantined: AtomicBool::new(false),
            counters: PoolCounters::new(),
        })
    }

    pub(super) fn pool_id(&self) -> NonZeroUsize {
        self.pool_id
    }

    pub(super) fn device_dma(&self) -> &DeviceDma {
        &self.dev
    }

    pub(super) fn growth_policy(&self) -> PoolGrowthPolicy {
        self.growth
    }

    pub(super) fn max_capacity(&self) -> usize {
        self.slots.len()
    }

    pub(super) fn slot(&self, index: usize) -> &PoolSlot {
        &self.slots[index]
    }

    pub(super) fn is_quarantined(&self) -> bool {
        self.quarantined.load(Ordering::Acquire)
    }

    pub(super) fn publish_prepared(&self, slot: &PoolSlot) -> Result<(), DmaAccessError> {
        slot.publish_prepared(&self.quarantined)
    }

    pub(super) fn quarantine(&self) {
        self.quarantined.store(true, Ordering::SeqCst);
        for slot in &self.slots {
            if slot
                .handoff
                .compare_exchange(
                    HANDOFF_IN_FLIGHT,
                    HANDOFF_QUARANTINED,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_ok()
            {
                slot.state.store(SLOT_QUARANTINED, Ordering::Release);
            }
        }
    }

    pub(super) fn checkout_shared(&self) -> Result<(usize, u64), DmaError> {
        if self.quarantined.load(Ordering::SeqCst) {
            self.counters.record_rejected_quarantined();
            return Err(DmaError::NoMemory);
        }
        loop {
            let candidate = {
                let mut lists = self.lists.lock_irqsave();
                lists.local_free.pop().or_else(|| lists.remote_return.pop())
            };
            if let Some(index) = candidate {
                if self.quarantined.load(Ordering::SeqCst) {
                    self.push_free_index(index);
                    self.counters.record_rejected_quarantined();
                    return Err(DmaError::NoMemory);
                }
                if let Some(generation) = self.slots[index].try_checkout() {
                    self.counters.record_checkout();
                    return Ok((index, generation));
                }
                continue;
            }
            if let Some(index) = self.try_grow_slot_index()? {
                if self.quarantined.load(Ordering::SeqCst) {
                    self.push_free_index(index);
                    self.counters.record_rejected_quarantined();
                    return Err(DmaError::NoMemory);
                }
                if let Some(generation) = self.slots[index].try_checkout() {
                    self.counters.record_checkout();
                    return Ok((index, generation));
                }
                continue;
            }
            self.counters.record_backpressure();
            return Err(DmaError::NoMemory);
        }
    }

    pub(super) fn checkout_prepared_index(&self, index: usize) -> Result<Option<u64>, DmaError> {
        if self.quarantined.load(Ordering::SeqCst) {
            self.counters.record_rejected_quarantined();
            return Err(DmaError::NoMemory);
        }
        let Some(generation) = self.slots[index].try_checkout() else {
            return Ok(None);
        };
        self.counters.record_checkout();
        Ok(Some(generation))
    }

    pub(super) fn drain_into_local(&self, local: &mut Vec<usize>) -> usize {
        if self.is_quarantined() {
            return 0;
        }
        let mut lists = self.lists.lock_irqsave();
        let mut drained = 0usize;
        while let Some(index) = lists.remote_return.pop() {
            local.push(index);
            drained += 1;
        }
        if drained == 0 {
            while let Some(index) = lists.local_free.pop() {
                local.push(index);
                drained += 1;
            }
        }
        drained
    }

    pub(super) fn try_grow_one(&self) -> Result<(), DmaError> {
        let Some(index) = self.try_grow_slot_index()? else {
            return Err(DmaError::NoMemory);
        };
        self.push_free_index(index);
        Ok(())
    }

    fn try_grow_slot_index(&self) -> Result<Option<usize>, DmaError> {
        if matches!(self.growth, PoolGrowthPolicy::Fixed) {
            if self.is_quarantined() {
                self.counters.record_rejected_quarantined();
                return Err(DmaError::NoMemory);
            }
            return Ok(None);
        }
        let reserve = {
            let mut state = self.grow_state.lock_irqsave();
            if self.quarantined.load(Ordering::SeqCst) {
                ReserveOutcome::Quarantined
            } else if let Some(index) = state.reserve(self.slots.len()) {
                ReserveOutcome::Reserved(index)
            } else {
                ReserveOutcome::AtCapacity
            }
        };
        let index = match reserve {
            ReserveOutcome::Reserved(index) => index,
            ReserveOutcome::AtCapacity => return Ok(None),
            ReserveOutcome::Quarantined => {
                self.counters.record_rejected_quarantined();
                return Err(DmaError::NoMemory);
            }
        };
        // Keep the slot reservation armed until commit or explicit release under
        // `grow_state`, so allocation failures or unwinds never leave index holes.
        let mut reservation = GrowReservation::new(self, index);
        let backing = allocate_backing(&self.dev, &self.config)?;
        let outcome = {
            let mut state = self.grow_state.lock_irqsave();
            if self.quarantined.load(Ordering::SeqCst) {
                state.release_reservation(reservation.index());
                reservation.mark_handled();
                GrowCommitOutcome::Quarantined(backing)
            } else {
                // SAFETY: `grow_state` exclusively reserved `index` while `SLOT_UNINIT`.
                unsafe {
                    self.slots[reservation.index()].init_backing(backing);
                }
                state.finish_commit();
                let committed = reservation.index();
                reservation.mark_handled();
                GrowCommitOutcome::Committed(committed)
            }
        };
        match outcome {
            GrowCommitOutcome::Committed(committed) => {
                self.counters.record_grow_alloc();
                Ok(Some(committed))
            }
            GrowCommitOutcome::Quarantined(backing) => {
                // Drop the aborted backing after releasing `grow_state`.
                drop(backing);
                self.counters.record_rejected_quarantined();
                Err(DmaError::NoMemory)
            }
        }
    }

    fn push_free_index(&self, index: usize) {
        let pushed = self.lists.lock_irqsave().local_free.push(index);
        debug_assert!(pushed, "free list capacity matches max_capacity");
    }

    pub(super) fn return_from_drop(&self, index: usize, generation: u64) {
        let slot = &self.slots[index];
        if slot.generation.load(Ordering::Acquire) != generation || slot.is_quarantined() {
            slot.mark_quarantined();
            self.counters.record_leaked_in_flight_drop();
            return;
        }
        if slot.handoff.load(Ordering::Acquire) == HANDOFF_IN_FLIGHT {
            // Post-publish drop without confirmed hardware stop: quarantine
            // permanently instead of returning the slot to a free list.
            slot.mark_quarantined();
            self.counters.record_leaked_in_flight_drop();
            return;
        }
        slot.set_cpu_owned();
        slot.state.store(SLOT_RETURNING, Ordering::Release);
        let pushed = self.lists.lock_irqsave().remote_return.push(index);
        debug_assert!(pushed, "bounded cross-core return ring cannot overflow");
        self.counters.record_remote_return();
    }

    pub(super) fn mark_local_return(
        &self,
        index: usize,
        generation: u64,
    ) -> Result<(), DmaAccessError> {
        let slot = &self.slots[index];
        if slot.is_quarantined() || self.is_quarantined() {
            // Refuse local reuse without pinning unpublished memory. Dropping
            // the returned token still isolates any unretired DMA.
            return Err(DmaAccessError::Quarantined);
        }
        if slot.generation.load(Ordering::Acquire) != generation {
            return Err(DmaAccessError::WrongOwner);
        }
        if slot.handoff.load(Ordering::Acquire) == HANDOFF_IN_FLIGHT {
            return Err(DmaAccessError::Busy);
        }
        slot.set_cpu_owned();
        slot.state.store(SLOT_RETURNING, Ordering::Release);
        self.counters.record_local_return();
        Ok(())
    }

    pub(super) fn flush_local_indices(&self, indices: &mut Vec<usize>) {
        if indices.is_empty() {
            return;
        }
        let mut lists = self.lists.lock_irqsave();
        while let Some(index) = indices.pop() {
            if !self.slots[index].is_quarantined() {
                let pushed = lists.local_free.push(index);
                debug_assert!(pushed, "shared free list capacity matches max_capacity");
            }
        }
    }

    pub(super) fn record_sync_to_device(&self) {
        self.counters.record_sync_to_device();
    }

    pub(super) fn record_sync_to_device_skipped(&self) {
        self.counters.record_sync_to_device_skipped();
    }

    pub(super) fn record_sync_to_cpu(&self) {
        self.counters.record_sync_to_cpu();
    }

    pub(super) fn record_sync_to_cpu_skipped(&self) {
        self.counters.record_sync_to_cpu_skipped();
    }

    pub(super) fn record_rejected_quarantined(&self) {
        self.counters.record_rejected_quarantined();
    }

    pub(super) fn stats(&self) -> BufferPoolStats {
        let mut allocated_slots = 0usize;
        let mut available_slots = 0usize;
        let mut checked_out_slots = 0usize;
        let mut quarantined_slots = 0usize;
        let mut retired_slots = 0usize;
        for slot in &self.slots {
            match slot.state.load(Ordering::Acquire) {
                SLOT_UNINIT => {}
                SLOT_FREE | SLOT_RETURNING => {
                    allocated_slots += 1;
                    available_slots += 1;
                }
                SLOT_CHECKED_OUT => {
                    allocated_slots += 1;
                    checked_out_slots += 1;
                }
                SLOT_QUARANTINED => {
                    allocated_slots += 1;
                    quarantined_slots += 1;
                }
                SLOT_RETIRED => {
                    allocated_slots += 1;
                    retired_slots += 1;
                }
                _ => {}
            }
        }
        let counters = self.counters.snapshot();
        BufferPoolStats {
            max_capacity: self.slots.len(),
            allocated_slots,
            available_slots,
            checked_out_slots,
            quarantined_slots,
            retired_slots,
            reserved_bytes: allocated_slots.saturating_mul(self.config.size),
            init_allocs: counters.init_allocs,
            grow_allocs: counters.grow_allocs,
            checkouts: counters.checkouts,
            backpressure_events: counters.backpressure_events,
            rejected_quarantined: counters.rejected_quarantined,
            local_returns: counters.local_returns,
            remote_returns: counters.remote_returns,
            sync_to_device_count: counters.sync_to_device_count,
            sync_to_device_skipped: counters.sync_to_device_skipped,
            sync_to_cpu_count: counters.sync_to_cpu_count,
            sync_to_cpu_skipped: counters.sync_to_cpu_skipped,
            leaked_in_flight_drops: counters.leaked_in_flight_drops,
        }
    }
}

impl Drop for PoolShared {
    fn drop(&mut self) {
        for slot in &mut self.slots {
            let state = *slot.state.get_mut();
            let handoff = *slot.handoff.get_mut();
            let Some(backing) = slot.backing.get_mut().take() else {
                continue;
            };
            if state == SLOT_QUARANTINED
                || state == SLOT_CHECKED_OUT
                || handoff == HANDOFF_QUARANTINED
                || handoff == HANDOFF_IN_FLIGHT
            {
                log::error!(
                    "DMA buffer pool {} dropped with quarantined or in-flight slot; retaining \
                     backing",
                    self.pool_id
                );
                core::mem::forget(backing);
            }
        }
    }
}

/// One preallocated backing slot whose address never moves while the pool lives.
pub(super) struct PoolSlot {
    /// Initialized at most once while transitioning from `SLOT_UNINIT` to `SLOT_FREE`.
    /// While `state == SLOT_CHECKED_OUT`, only the unique matching-generation token
    /// may access the backing storage.
    backing: UnsafeCell<Option<ContiguousArray<u8>>>,
    state: AtomicU8,
    handoff: AtomicU8,
    generation: PoolU64,
    prepared_len: AtomicUsize,
}

impl PoolSlot {
    fn uninit() -> Self {
        Self {
            backing: UnsafeCell::new(None),
            state: AtomicU8::new(SLOT_UNINIT),
            handoff: AtomicU8::new(HANDOFF_CPU_OWNED),
            generation: PoolU64::new(0),
            prepared_len: AtomicUsize::new(0),
        }
    }

    /// Initializes an empty slot prior to publishing its index to a free list.
    ///
    /// # Safety
    ///
    /// The caller must hold exclusive permission to initialize this slot
    /// (constructor before sharing `Arc`, or owning an exclusive reservation
    /// from `grow_state` while the slot state is `SLOT_UNINIT`).
    unsafe fn init_backing(&self, backing: ContiguousArray<u8>) {
        debug_assert_eq!(self.state.load(Ordering::Relaxed), SLOT_UNINIT);
        // SAFETY: exclusive initialization permission guarantees no concurrent reader.
        unsafe {
            debug_assert!((*self.backing.get()).is_none());
            *self.backing.get() = Some(backing);
        }
        self.handoff.store(HANDOFF_CPU_OWNED, Ordering::Relaxed);
        self.prepared_len.store(0, Ordering::Relaxed);
        self.state.store(SLOT_FREE, Ordering::Release);
    }

    /// Borrows the initialized backing of a checked-out slot.
    ///
    /// # Safety
    ///
    /// The caller must own the unique live token for `(slot, generation)`.
    pub(super) unsafe fn backing_ref(&self) -> &ContiguousArray<u8> {
        // SAFETY: the unique live token outlives this borrow and is `!Sync`,
        // so no concurrent mutable reference exists.
        unsafe { (*self.backing.get()).as_ref() }
            .expect("checked-out pool slot must retain its backing")
    }

    /// Mutably borrows the initialized backing of a checked-out slot.
    ///
    /// # Safety
    ///
    /// The caller must hold `&mut` to the unique live token for `(slot, generation)`.
    pub(super) unsafe fn backing_ptr(&self) -> *mut ContiguousArray<u8> {
        // SAFETY: `&mut` on the unique live token excludes all other borrows.
        unsafe { (*self.backing.get()).as_mut() }
            .expect("checked-out pool slot must retain its backing")
    }

    pub(super) fn is_quarantined(&self) -> bool {
        self.state.load(Ordering::Acquire) == SLOT_QUARANTINED
            || self.handoff.load(Ordering::Acquire) == HANDOFF_QUARANTINED
    }

    pub(super) fn handoff_state(&self) -> BufferHandoffState {
        if self.is_quarantined() {
            return BufferHandoffState::Quarantined;
        }
        match self.handoff.load(Ordering::Acquire) {
            HANDOFF_PREPARED => BufferHandoffState::Prepared,
            HANDOFF_IN_FLIGHT => BufferHandoffState::InFlight,
            _ => BufferHandoffState::CpuOwned,
        }
    }

    pub(super) fn prepared_len(&self) -> usize {
        self.prepared_len.load(Ordering::Acquire)
    }

    pub(super) fn set_prepared(&self, len: usize) {
        self.prepared_len.store(len, Ordering::Release);
        self.handoff.store(HANDOFF_PREPARED, Ordering::Release);
    }

    pub(super) fn set_cpu_owned(&self) {
        self.prepared_len.store(0, Ordering::Release);
        self.handoff.store(HANDOFF_CPU_OWNED, Ordering::Release);
    }

    /// Order admission against closure without taking the shared free-list lock.
    /// The unique token owner has already checked that the slot is prepared.
    fn publish_prepared(&self, closed: &AtomicBool) -> Result<(), DmaAccessError> {
        // Pair with quarantine's close-then-scan. In the single SeqCst order,
        // either this admission observes closure or the scan observes flight.
        self.handoff.store(HANDOFF_IN_FLIGHT, Ordering::SeqCst);
        if closed.load(Ordering::SeqCst) {
            // No descriptor has been exposed. Never undo terminal isolation if
            // the concurrent scan already claimed this slot.
            let _ = self.handoff.compare_exchange(
                HANDOFF_IN_FLIGHT,
                HANDOFF_PREPARED,
                Ordering::SeqCst,
                Ordering::Relaxed,
            );
            return Err(DmaAccessError::Quarantined);
        }
        Ok(())
    }

    pub(super) fn mark_quarantined(&self) {
        self.handoff.store(HANDOFF_QUARANTINED, Ordering::Release);
        self.state.store(SLOT_QUARANTINED, Ordering::Release);
    }

    /// Attempts to transition a free/returning slot into checked-out state.
    ///
    /// Returns `None` if the monotonic generation counter is exhausted or the
    /// slot is quarantined/retired.
    fn try_checkout(&self) -> Option<u64> {
        let state = self.state.load(Ordering::Acquire);
        if state != SLOT_FREE && state != SLOT_RETURNING {
            return None;
        }
        let Some(next_gen) = self.generation.checked_inc() else {
            self.state.store(SLOT_RETIRED, Ordering::Release);
            return None;
        };
        self.prepared_len.store(0, Ordering::Release);
        self.handoff.store(HANDOFF_CPU_OWNED, Ordering::Release);
        self.state.store(SLOT_CHECKED_OUT, Ordering::Release);
        Some(next_gen)
    }
}

/// Preallocated bounded FIFO ring of slot indices.
///
/// Capacity equals the pool's `max_capacity`, so returning a checked-out slot
/// index never allocates and never drops a token.
pub(super) struct FixedIndexRing {
    buf: Box<[usize]>,
    head: usize,
    tail: usize,
    len: usize,
}

impl FixedIndexRing {
    fn try_new(capacity: usize) -> Result<Self, DmaError> {
        let mut buf = Vec::new();
        buf.try_reserve_exact(capacity)
            .map_err(|_| DmaError::NoMemory)?;
        buf.resize(capacity, 0);
        Ok(Self {
            buf: buf.into_boxed_slice(),
            head: 0,
            tail: 0,
            len: 0,
        })
    }

    fn push(&mut self, value: usize) -> bool {
        if self.len == self.buf.len() {
            return false;
        }
        self.buf[self.tail] = value;
        self.tail = (self.tail + 1) % self.buf.len();
        self.len += 1;
        true
    }

    fn pop(&mut self) -> Option<usize> {
        if self.len == 0 {
            return None;
        }
        let value = self.buf[self.head];
        self.head = (self.head + 1) % self.buf.len();
        self.len -= 1;
        Some(value)
    }
}

struct PoolLists {
    local_free: FixedIndexRing,
    remote_return: FixedIndexRing,
}

struct GrowState {
    max_capacity: usize,
    next_unreserved: usize,
    /// Reserved indices returned after failed or aborted allocations so later
    /// growth reuses them before advancing `next_unreserved`.
    recycled_reserved: FixedIndexRing,
    in_flight: usize,
}

impl GrowState {
    fn try_new(
        initial_cap: usize,
        max_capacity: usize,
        growth: PoolGrowthPolicy,
    ) -> Result<Self, DmaError> {
        let recycle_cap = match growth {
            PoolGrowthPolicy::Fixed => 0,
            PoolGrowthPolicy::Growable { .. } => max_capacity.saturating_sub(initial_cap),
        };
        Ok(Self {
            max_capacity,
            next_unreserved: 0,
            recycled_reserved: FixedIndexRing::try_new(recycle_cap)?,
            in_flight: 0,
        })
    }

    fn init_allocated(&mut self, initial_cap: usize) {
        self.next_unreserved = initial_cap;
    }

    fn reserve(&mut self, slots_len: usize) -> Option<usize> {
        if let Some(index) = self.recycled_reserved.pop() {
            self.in_flight += 1;
            return Some(index);
        }
        let limit = self.max_capacity.min(slots_len);
        if self.next_unreserved < limit {
            let index = self.next_unreserved;
            self.next_unreserved += 1;
            self.in_flight += 1;
            return Some(index);
        }
        None
    }

    fn release_reservation(&mut self, index: usize) {
        debug_assert!(self.in_flight > 0, "grow reservation count underflow");
        self.in_flight -= 1;
        let pushed = self.recycled_reserved.push(index);
        debug_assert!(pushed, "recycled reservation ring cannot overflow");
    }

    fn finish_commit(&mut self) {
        debug_assert!(self.in_flight > 0, "grow reservation count underflow");
        self.in_flight -= 1;
    }
}

enum ReserveOutcome {
    Reserved(usize),
    AtCapacity,
    Quarantined,
}

enum GrowCommitOutcome {
    Committed(usize),
    Quarantined(ContiguousArray<u8>),
}

struct GrowReservation<'a> {
    shared: &'a PoolShared,
    index: usize,
    active: bool,
}

impl<'a> GrowReservation<'a> {
    fn new(shared: &'a PoolShared, index: usize) -> Self {
        Self {
            shared,
            index,
            active: true,
        }
    }

    fn index(&self) -> usize {
        self.index
    }

    fn mark_handled(&mut self) {
        self.active = false;
    }
}

impl Drop for GrowReservation<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut state = self.shared.grow_state.lock_irqsave();
            state.release_reservation(self.index);
        }
    }
}

#[derive(Clone, Copy, Default)]
struct PoolStatsValues {
    init_allocs: u64,
    grow_allocs: u64,
    checkouts: u64,
    backpressure_events: u64,
    rejected_quarantined: u64,
    local_returns: u64,
    remote_returns: u64,
    sync_to_device_count: u64,
    sync_to_device_skipped: u64,
    sync_to_cpu_count: u64,
    sync_to_cpu_skipped: u64,
    leaked_in_flight_drops: u64,
}

// Keep the 64-bit generation and statistics selection in one place: targets
// with native `AtomicU64` stay lock-free on the hot path, while targets
// without it guard the full 64-bit values with short IRQ-save `ax-sync` locks.
#[cfg(target_has_atomic = "64")]
struct PoolU64(core::sync::atomic::AtomicU64);

#[cfg(target_has_atomic = "64")]
impl PoolU64 {
    fn new(value: u64) -> Self {
        Self(core::sync::atomic::AtomicU64::new(value))
    }

    fn load(&self, ordering: Ordering) -> u64 {
        self.0.load(ordering)
    }

    #[cfg(test)]
    fn store(&self, value: u64, ordering: Ordering) {
        self.0.store(value, ordering);
    }

    fn checked_inc(&self) -> Option<u64> {
        let next = self.0.load(Ordering::Relaxed).checked_add(1)?;
        self.0.store(next, Ordering::Release);
        Some(next)
    }
}

#[cfg(not(target_has_atomic = "64"))]
struct PoolU64(RawSpinLock<u64>);

#[cfg(not(target_has_atomic = "64"))]
impl PoolU64 {
    fn new(value: u64) -> Self {
        Self(RawSpinLock::new_initialized(value))
    }

    fn load(&self, _ordering: Ordering) -> u64 {
        *self.0.lock_irqsave()
    }

    #[cfg(test)]
    fn store(&self, value: u64, _ordering: Ordering) {
        *self.0.lock_irqsave() = value;
    }

    fn checked_inc(&self) -> Option<u64> {
        let mut value = self.0.lock_irqsave();
        let next = value.checked_add(1)?;
        *value = next;
        Some(next)
    }
}

#[cfg(target_has_atomic = "64")]
struct PoolCounters {
    init_allocs: core::sync::atomic::AtomicU64,
    grow_allocs: core::sync::atomic::AtomicU64,
    checkouts: core::sync::atomic::AtomicU64,
    backpressure_events: core::sync::atomic::AtomicU64,
    rejected_quarantined: core::sync::atomic::AtomicU64,
    local_returns: core::sync::atomic::AtomicU64,
    remote_returns: core::sync::atomic::AtomicU64,
    sync_to_device_count: core::sync::atomic::AtomicU64,
    sync_to_device_skipped: core::sync::atomic::AtomicU64,
    sync_to_cpu_count: core::sync::atomic::AtomicU64,
    sync_to_cpu_skipped: core::sync::atomic::AtomicU64,
    leaked_in_flight_drops: core::sync::atomic::AtomicU64,
}

#[cfg(target_has_atomic = "64")]
impl PoolCounters {
    fn new() -> Self {
        Self {
            init_allocs: core::sync::atomic::AtomicU64::new(0),
            grow_allocs: core::sync::atomic::AtomicU64::new(0),
            checkouts: core::sync::atomic::AtomicU64::new(0),
            backpressure_events: core::sync::atomic::AtomicU64::new(0),
            rejected_quarantined: core::sync::atomic::AtomicU64::new(0),
            local_returns: core::sync::atomic::AtomicU64::new(0),
            remote_returns: core::sync::atomic::AtomicU64::new(0),
            sync_to_device_count: core::sync::atomic::AtomicU64::new(0),
            sync_to_device_skipped: core::sync::atomic::AtomicU64::new(0),
            sync_to_cpu_count: core::sync::atomic::AtomicU64::new(0),
            sync_to_cpu_skipped: core::sync::atomic::AtomicU64::new(0),
            leaked_in_flight_drops: core::sync::atomic::AtomicU64::new(0),
        }
    }

    fn set_init_allocs(&mut self, count: u64) {
        *self.init_allocs.get_mut() = count;
    }

    fn record_grow_alloc(&self) {
        self.grow_allocs.fetch_add(1, Ordering::Relaxed);
    }

    fn record_checkout(&self) {
        self.checkouts.fetch_add(1, Ordering::Relaxed);
    }

    fn record_backpressure(&self) {
        self.backpressure_events.fetch_add(1, Ordering::Relaxed);
    }

    fn record_rejected_quarantined(&self) {
        self.rejected_quarantined.fetch_add(1, Ordering::Relaxed);
    }

    fn record_local_return(&self) {
        self.local_returns.fetch_add(1, Ordering::Relaxed);
    }

    fn record_remote_return(&self) {
        self.remote_returns.fetch_add(1, Ordering::Relaxed);
    }

    fn record_sync_to_device(&self) {
        self.sync_to_device_count.fetch_add(1, Ordering::Relaxed);
    }

    fn record_sync_to_device_skipped(&self) {
        self.sync_to_device_skipped.fetch_add(1, Ordering::Relaxed);
    }

    fn record_sync_to_cpu(&self) {
        self.sync_to_cpu_count.fetch_add(1, Ordering::Relaxed);
    }

    fn record_sync_to_cpu_skipped(&self) {
        self.sync_to_cpu_skipped.fetch_add(1, Ordering::Relaxed);
    }

    fn record_leaked_in_flight_drop(&self) {
        self.leaked_in_flight_drops.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> PoolStatsValues {
        PoolStatsValues {
            init_allocs: self.init_allocs.load(Ordering::Relaxed),
            grow_allocs: self.grow_allocs.load(Ordering::Relaxed),
            checkouts: self.checkouts.load(Ordering::Relaxed),
            backpressure_events: self.backpressure_events.load(Ordering::Relaxed),
            rejected_quarantined: self.rejected_quarantined.load(Ordering::Relaxed),
            local_returns: self.local_returns.load(Ordering::Relaxed),
            remote_returns: self.remote_returns.load(Ordering::Relaxed),
            sync_to_device_count: self.sync_to_device_count.load(Ordering::Relaxed),
            sync_to_device_skipped: self.sync_to_device_skipped.load(Ordering::Relaxed),
            sync_to_cpu_count: self.sync_to_cpu_count.load(Ordering::Relaxed),
            sync_to_cpu_skipped: self.sync_to_cpu_skipped.load(Ordering::Relaxed),
            leaked_in_flight_drops: self.leaked_in_flight_drops.load(Ordering::Relaxed),
        }
    }
}

#[cfg(not(target_has_atomic = "64"))]
struct PoolCounters(RawSpinLock<PoolStatsValues>);

#[cfg(not(target_has_atomic = "64"))]
impl PoolCounters {
    fn new() -> Self {
        Self(RawSpinLock::new_initialized(PoolStatsValues::default()))
    }

    fn set_init_allocs(&mut self, count: u64) {
        self.0.get_mut().init_allocs = count;
    }

    fn record_grow_alloc(&self) {
        self.0.lock_irqsave().grow_allocs += 1;
    }

    fn record_checkout(&self) {
        self.0.lock_irqsave().checkouts += 1;
    }

    fn record_backpressure(&self) {
        self.0.lock_irqsave().backpressure_events += 1;
    }

    fn record_rejected_quarantined(&self) {
        self.0.lock_irqsave().rejected_quarantined += 1;
    }

    fn record_local_return(&self) {
        self.0.lock_irqsave().local_returns += 1;
    }

    fn record_remote_return(&self) {
        self.0.lock_irqsave().remote_returns += 1;
    }

    fn record_sync_to_device(&self) {
        self.0.lock_irqsave().sync_to_device_count += 1;
    }

    fn record_sync_to_device_skipped(&self) {
        self.0.lock_irqsave().sync_to_device_skipped += 1;
    }

    fn record_sync_to_cpu(&self) {
        self.0.lock_irqsave().sync_to_cpu_count += 1;
    }

    fn record_sync_to_cpu_skipped(&self) {
        self.0.lock_irqsave().sync_to_cpu_skipped += 1;
    }

    fn record_leaked_in_flight_drop(&self) {
        self.0.lock_irqsave().leaked_in_flight_drops += 1;
    }

    fn snapshot(&self) -> PoolStatsValues {
        *self.0.lock_irqsave()
    }
}

fn allocate_backing(
    dev: &DeviceDma,
    config: &ContiguousBufferConfig,
) -> Result<ContiguousArray<u8>, DmaError> {
    ContiguousArray::new_zero_with_align(dev, config.size, config.align, config.direction)
}

fn reserve_pool_id() -> NonZeroUsize {
    let mut issued = NEXT_POOL_ID.load(Ordering::Relaxed);
    loop {
        let next = issued
            .checked_add(1)
            .expect("DMA buffer pool identifiers are exhausted");
        match NEXT_POOL_ID.compare_exchange_weak(issued, next, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => {
                return NonZeroUsize::new(next).expect("DMA buffer pool identifier is non-zero");
            }
            Err(observed) => issued = observed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_generation_exhaustion_retires_instead_of_wrapping() {
        let slot = PoolSlot::uninit();
        slot.state.store(SLOT_FREE, Ordering::Release);
        slot.generation.store(u64::MAX, Ordering::Release);

        assert_eq!(slot.try_checkout(), None);
        assert_eq!(slot.state.load(Ordering::Acquire), SLOT_RETIRED);
        assert_eq!(slot.generation.load(Ordering::Acquire), u64::MAX);
    }

    #[test]
    fn closure_between_preflight_and_publication_rejects_the_stale_admission() {
        let slot = PoolSlot::uninit();
        slot.set_prepared(128);
        let closed = AtomicBool::new(false);
        // The submitter saw Prepared and an open pool. Closure now scans
        // past the still-unpublished slot before the submitter resumes.
        assert_eq!(slot.handoff_state(), BufferHandoffState::Prepared);
        closed.store(true, Ordering::SeqCst);
        assert!(matches!(
            slot.publish_prepared(&closed),
            Err(DmaAccessError::Quarantined)
        ));
        assert_eq!(slot.handoff_state(), BufferHandoffState::Prepared);
    }

    #[test]
    fn fixed_index_ring_never_overflows_or_loses_tokens() {
        let mut ring = FixedIndexRing::try_new(2).unwrap();
        assert!(ring.push(0));
        assert!(ring.push(1));
        assert!(!ring.push(2));
        assert_eq!(ring.pop(), Some(0));
        assert!(ring.push(2));
        assert_eq!(ring.pop(), Some(1));
        assert_eq!(ring.pop(), Some(2));
        assert_eq!(ring.pop(), None);
    }
}
