use core::sync::atomic::Ordering;

#[cfg(target_has_atomic = "64")]
use core::sync::atomic::AtomicU64;

#[cfg(not(target_has_atomic = "64"))]
use ax_sync::RawSpinLock;

pub(super) const POOL_COUNTER_COUNT: usize = 12;

#[derive(Clone, Copy)]
#[repr(usize)]
pub(super) enum PoolCounter {
    InitAllocs = 0,
    GrowAllocs,
    Checkouts,
    BackpressureEvents,
    RejectedQuarantined,
    LocalReturns,
    RemoteReturns,
    SyncToDevice,
    SyncToDeviceSkipped,
    SyncToCpu,
    SyncToCpuSkipped,
    LeakedInFlightDrops,
}

// Keep the 64-bit generation and statistics selection in one place: targets
// with native `AtomicU64` stay lock-free on the hot path, while targets
// without it guard the full 64-bit values with short IRQ-save `ax-sync` locks.
#[cfg(target_has_atomic = "64")]
pub(super) struct PoolCounters([AtomicU64; POOL_COUNTER_COUNT]);

#[cfg(target_has_atomic = "64")]
impl PoolCounters {
    pub(super) fn new() -> Self {
        Self(core::array::from_fn(|_| AtomicU64::new(0)))
    }

    pub(super) fn set_init_allocs(&mut self, count: u64) {
        *self.0[PoolCounter::InitAllocs as usize].get_mut() = count;
    }

    pub(super) fn inc(&self, counter: PoolCounter) {
        self.0[counter as usize].fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn snapshot(&self) -> [u64; POOL_COUNTER_COUNT] {
        core::array::from_fn(|index| self.0[index].load(Ordering::Relaxed))
    }
}

#[cfg(not(target_has_atomic = "64"))]
pub(super) struct PoolCounters(RawSpinLock<[u64; POOL_COUNTER_COUNT]>);

#[cfg(not(target_has_atomic = "64"))]
impl PoolCounters {
    pub(super) fn new() -> Self {
        Self(RawSpinLock::new_initialized([0; POOL_COUNTER_COUNT]))
    }

    pub(super) fn set_init_allocs(&mut self, count: u64) {
        self.0.get_mut()[PoolCounter::InitAllocs as usize] = count;
    }

    pub(super) fn inc(&self, counter: PoolCounter) {
        let mut values = self.0.lock_irqsave();
        let slot = &mut values[counter as usize];
        *slot = slot.wrapping_add(1);
    }

    pub(super) fn snapshot(&self) -> [u64; POOL_COUNTER_COUNT] {
        *self.0.lock_irqsave()
    }
}

#[cfg(target_has_atomic = "64")]
pub(super) struct SlotGeneration(AtomicU64);

#[cfg(target_has_atomic = "64")]
impl SlotGeneration {
    pub(super) fn new(value: u64) -> Self {
        Self(AtomicU64::new(value))
    }

    pub(super) fn load(&self, ordering: Ordering) -> u64 {
        self.0.load(ordering)
    }

    #[cfg(test)]
    pub(super) fn store(&self, value: u64, ordering: Ordering) {
        self.0.store(value, ordering);
    }

    pub(super) fn checked_inc(&self) -> Option<u64> {
        let next = self.0.load(Ordering::Relaxed).checked_add(1)?;
        self.0.store(next, Ordering::Release);
        Some(next)
    }
}

#[cfg(not(target_has_atomic = "64"))]
pub(super) struct SlotGeneration(RawSpinLock<u64>);

#[cfg(not(target_has_atomic = "64"))]
impl SlotGeneration {
    pub(super) fn new(value: u64) -> Self {
        Self(RawSpinLock::new_initialized(value))
    }

    pub(super) fn load(&self, _ordering: Ordering) -> u64 {
        *self.0.lock_irqsave()
    }

    #[cfg(test)]
    pub(super) fn store(&self, value: u64, _ordering: Ordering) {
        *self.0.lock_irqsave() = value;
    }

    pub(super) fn checked_inc(&self) -> Option<u64> {
        let mut value = self.0.lock_irqsave();
        let next = value.checked_add(1)?;
        *value = next;
        Some(next)
    }
}
