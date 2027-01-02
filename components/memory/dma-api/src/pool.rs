mod counters;
mod storage;

use alloc::{sync::Arc, vec::Vec};
use core::{alloc::Layout, cell::Cell, marker::PhantomData, num::NonZeroUsize};

use storage::PoolShared;

use crate::{DeviceDma, DmaAccessError, DmaDirection, DmaError};

/// Ownership and cache-synchronization phase of a pooled DMA buffer token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferHandoffState {
    /// CPU exclusively owns the buffer and may read or modify its bytes.
    CpuOwned,
    /// A byte prefix has been prepared for device access but not yet published.
    Prepared,
    /// Hardware may access this buffer; ordinary drop must quarantine it.
    InFlight,
    /// Terminally isolated and excluded from reuse or deallocation.
    Quarantined,
}

#[derive(Clone, Debug)]
pub(crate) struct ContiguousBufferConfig {
    pub size: usize,
    pub align: usize,
    pub direction: DmaDirection,
}

/// Growth policy for a [`ContiguousBufferPool`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolGrowthPolicy {
    /// Preallocate at creation and reject exhaustion with backpressure instead
    /// of allocating additional DMA memory.
    Fixed,
    /// Explicitly allow growing on demand up to `max_capacity` slots.
    Growable {
        /// Hard upper bound on total allocated slots.
        max_capacity: usize,
    },
}

/// Diagnostic snapshot read from a pool's authoritative slot state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BufferPoolStats {
    /// Maximum number of slots this pool may ever own.
    pub max_capacity: usize,
    /// Slots currently backed by allocated DMA memory.
    pub allocated_slots: usize,
    /// Slots currently idle in the pool's free/return rings.
    pub available_slots: usize,
    /// Slots currently checked out as live [`ContiguousBuffer`] tokens.
    pub checked_out_slots: usize,
    /// Slots permanently quarantined after publish failure or unconfirmed stop.
    pub quarantined_slots: usize,
    /// Slots retired after exhausting their monotonic generation counter.
    pub retired_slots: usize,
    /// Total bytes of DMA backing currently allocated by this pool.
    pub reserved_bytes: usize,
    /// Backing allocations performed during pool initialization.
    pub init_allocs: u64,
    /// Backing allocations performed after initialization (always 0 in `Fixed` mode).
    pub grow_allocs: u64,
    /// Successful token checkouts.
    pub checkouts: u64,
    /// Checkout rejections caused by exhaustion (backpressure).
    pub backpressure_events: u64,
    /// Checkout rejections caused by pool quarantine.
    pub rejected_quarantined: u64,
    /// Tokens returned through a queue-local fast path.
    pub local_returns: u64,
    /// Tokens returned through the bounded cross-core return ring.
    pub remote_returns: u64,
    /// Backend `sync_alloc_for_device` calls executed.
    pub sync_to_device_count: u64,
    /// Redundant `prepare_prefix_for_device` calls skipped while already prepared.
    pub sync_to_device_skipped: u64,
    /// Backend `sync_alloc_for_cpu` calls executed.
    pub sync_to_cpu_count: u64,
    /// Skipped CPU completion syncs (pure `ToDevice`, already `CpuOwned`, or CPU-copy path).
    pub sync_to_cpu_skipped: u64,
    /// Tokens quarantined because they were dropped while still in flight.
    pub leaked_in_flight_drops: u64,
}

/// Cloneable handle to a preallocated pool of contiguous byte DMA buffers.
///
/// Storage is owned by fixed pool slots so live [`ContiguousBuffer`] tokens are
/// small handles with no per-packet heap boxing. Returned tokens recycle
/// through a queue-local cache or the pool's bounded cross-core return ring
/// without dropping tokens under pressure.
#[derive(Clone)]
pub struct ContiguousBufferPool {
    shared: Arc<PoolShared>,
}

impl ContiguousBufferPool {
    /// Creates a fixed-capacity pool, rolling back all allocations if any slot fails.
    pub fn new_fixed(
        dev: DeviceDma,
        layout: Layout,
        direction: DmaDirection,
        cap: usize,
    ) -> Result<Self, DmaError> {
        Self::new_with_growth(dev, layout, direction, cap, PoolGrowthPolicy::Fixed)
    }

    /// Creates a pool with an explicit growth policy and strict preallocation of `initial_cap`.
    pub fn new_with_growth(
        dev: DeviceDma,
        layout: Layout,
        direction: DmaDirection,
        initial_cap: usize,
        growth: PoolGrowthPolicy,
    ) -> Result<Self, DmaError> {
        let config = ContiguousBufferConfig {
            size: layout.size(),
            align: layout.align(),
            direction,
        };
        let shared = PoolShared::create_strict(dev, config, initial_cap, growth)?;
        Ok(Self {
            shared: Arc::new(shared),
        })
    }

    /// Returns a queue-local handle backed by a preallocated free list.
    pub fn local(&self) -> ContiguousBufferLocal {
        let mut free = Vec::with_capacity(self.shared.max_capacity());
        let _ = self.shared.drain_into_local(&mut free);
        ContiguousBufferLocal {
            shared: Arc::clone(&self.shared),
            free,
        }
    }

    /// Returns a recycled token matching the pool's configuration, or
    /// [`DmaError::NoMemory`] when exhausted in `Fixed` mode or quarantined.
    /// In `Growable` mode, backing allocation errors are propagated directly.
    pub fn alloc(&self) -> Result<ContiguousBuffer, DmaError> {
        let (slot, generation) = self.shared.checkout_shared()?;
        Ok(ContiguousBuffer::from_slot(
            Arc::clone(&self.shared),
            slot,
            generation,
        ))
    }

    /// Explicitly allocates one additional slot when configured as `Growable`.
    pub fn try_grow_one(&self) -> Result<(), DmaError> {
        self.shared.try_grow_one()
    }

    /// Permanently closes this pool to new checkouts and quarantines any slot
    /// currently in flight.
    pub fn quarantine(&self) {
        self.shared.quarantine();
    }

    /// Returns whether this pool has been quarantined.
    pub fn is_quarantined(&self) -> bool {
        self.shared.is_quarantined()
    }

    /// Returns this pool's unique monotonic identifier.
    pub fn pool_id(&self) -> NonZeroUsize {
        self.shared.pool_id()
    }

    /// Returns the growth policy configured for this pool.
    pub fn growth_policy(&self) -> PoolGrowthPolicy {
        self.shared.growth_policy()
    }

    /// Returns the device capability bound to this pool.
    pub fn device_dma(&self) -> &DeviceDma {
        self.shared.device_dma()
    }

    /// Returns the maximum number of slots this pool may allocate.
    pub fn max_capacity(&self) -> usize {
        self.shared.max_capacity()
    }

    /// Returns an authoritative diagnostic snapshot of pool state and counters.
    pub fn stats(&self) -> BufferPoolStats {
        self.shared.stats()
    }
}

/// Queue-local fast-path handle with a preallocated free list.
///
/// Checking out and recycling tokens on the owning queue avoids touching the
/// shared cross-core return ring until the local cache runs empty.
pub struct ContiguousBufferLocal {
    shared: Arc<PoolShared>,
    free: Vec<usize>,
}

impl ContiguousBufferLocal {
    /// Checks out a token from the local free list, draining the shared rings
    /// only when empty.
    pub fn alloc(&mut self) -> Result<ContiguousBuffer, DmaError> {
        if self.shared.is_quarantined() {
            self.shared.record_rejected_quarantined();
            return Err(DmaError::NoMemory);
        }
        loop {
            if let Some(slot) = self.free.pop() {
                match self.shared.checkout_prepared_index(slot) {
                    Ok(Some(generation)) => {
                        return Ok(ContiguousBuffer::from_slot(
                            Arc::clone(&self.shared),
                            slot,
                            generation,
                        ));
                    }
                    Ok(None) => continue,
                    Err(err) => {
                        self.free.push(slot);
                        return Err(err);
                    }
                }
            }
            if self.shared.drain_into_local(&mut self.free) > 0 {
                continue;
            }
            let (slot, generation) = self.shared.checkout_shared()?;
            return Ok(ContiguousBuffer::from_slot(
                Arc::clone(&self.shared),
                slot,
                generation,
            ));
        }
    }

    /// Returns a CPU-owned or unpublished token directly to the local free list
    /// without touching the cross-core return ring.
    ///
    /// Rejects cross-pool, in-flight, or quarantined tokens by returning them
    /// unchanged.
    pub fn recycle(&mut self, mut buffer: ContiguousBuffer) -> Result<(), ContiguousBuffer> {
        let Some(shared) = buffer.shared.as_ref() else {
            return Err(buffer);
        };
        if !Arc::ptr_eq(shared, &self.shared) {
            return Err(buffer);
        }
        if self
            .shared
            .mark_local_return(buffer.slot, buffer.generation)
            .is_err()
        {
            return Err(buffer);
        }
        let slot = buffer.slot;
        buffer.shared = None;
        self.free.push(slot);
        Ok(())
    }

    /// Returns the number of slots currently cached locally.
    pub fn local_free_len(&self) -> usize {
        self.free.len()
    }

    /// Returns an authoritative diagnostic snapshot of the underlying pool.
    pub fn stats(&self) -> BufferPoolStats {
        self.shared.stats()
    }
}

impl Drop for ContiguousBufferLocal {
    fn drop(&mut self) {
        self.shared.flush_local_indices(&mut self.free);
    }
}

/// Move-only handle to one preallocated contiguous DMA buffer slot.
///
/// The token returns its slot to
/// the originating pool on drop unless it was marked in flight or quarantined.
pub struct ContiguousBuffer {
    shared: Option<Arc<PoolShared>>,
    slot: usize,
    generation: u64,
    _not_sync: PhantomData<Cell<()>>,
}

// SAFETY: each `ContiguousBuffer` holds exclusive ownership of `(slot, generation)`
// and is `!Sync`, so moving it to another thread transfers sole access.
unsafe impl Send for ContiguousBuffer {}

impl core::fmt::Debug for ContiguousBuffer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ContiguousBuffer")
            .field("pool_id", &self.pool_id())
            .field("slot", &self.slot)
            .field("generation", &self.generation)
            .field("state", &self.handoff_state())
            .finish()
    }
}

impl ContiguousBuffer {
    fn from_slot(shared: Arc<PoolShared>, slot: usize, generation: u64) -> Self {
        Self {
            shared: Some(shared),
            slot,
            generation,
            _not_sync: PhantomData,
        }
    }

    fn shared(&self) -> &PoolShared {
        self.shared
            .as_deref()
            .expect("live ContiguousBuffer must retain its pool")
    }

    /// Returns the monotonic checkout generation of this token.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Returns the owning pool's unique identifier.
    pub fn pool_id(&self) -> NonZeroUsize {
        self.shared().pool_id()
    }

    /// Reports whether this token belongs to `pool`.
    pub fn is_same_pool(&self, pool: &ContiguousBufferPool) -> bool {
        self.shared
            .as_ref()
            .is_some_and(|shared| Arc::ptr_eq(shared, &pool.shared))
    }

    /// Returns the current ownership and synchronization phase of this token.
    pub fn handoff_state(&self) -> BufferHandoffState {
        let shared = self.shared();
        if shared.is_quarantined() {
            return BufferHandoffState::Quarantined;
        }
        shared.slot(self.slot).handoff_state()
    }

    /// Reports whether this token or its pool has been quarantined.
    pub fn is_quarantined(&self) -> bool {
        let shared = self.shared();
        shared.is_quarantined() || shared.slot(self.slot).is_quarantined()
    }

    /// Reports whether this token is currently owned by hardware.
    pub fn is_in_flight(&self) -> bool {
        self.handoff_state() == BufferHandoffState::InFlight
    }

    /// Returns the CPU virtual address of the backing allocation.
    pub fn as_ptr(&self) -> core::ptr::NonNull<u8> {
        // SAFETY: `self` uniquely owns this checked-out slot.
        unsafe { self.shared().slot(self.slot).backing_ref() }.as_ptr()
    }

    /// Returns the device-visible DMA address of the backing allocation.
    pub fn dma_addr(&self) -> crate::DmaAddr {
        // SAFETY: `self` uniquely owns this checked-out slot.
        unsafe { self.shared().slot(self.slot).backing_ref() }.dma_addr()
    }

    /// Returns the backing allocation length in bytes.
    pub fn len(&self) -> usize {
        // SAFETY: `self` uniquely owns this checked-out slot.
        unsafe { self.shared().slot(self.slot).backing_ref() }.len()
    }

    /// Returns whether the backing allocation has zero length.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the backing allocation length in bytes.
    pub fn bytes_len(&self) -> usize {
        // SAFETY: `self` uniquely owns this checked-out slot.
        unsafe { self.shared().slot(self.slot).backing_ref() }.bytes_len()
    }

    /// Returns the DMA direction configured for the owning pool.
    pub fn direction(&self) -> DmaDirection {
        // SAFETY: `self` uniquely owns this checked-out slot.
        unsafe { self.shared().slot(self.slot).backing_ref() }.direction()
    }

    /// Returns the cache coherency model of the backing allocation.
    pub fn coherency(&self) -> crate::DmaCoherency {
        // SAFETY: `self` uniquely owns this checked-out slot.
        unsafe { self.shared().slot(self.slot).backing_ref() }.coherency()
    }

    /// Reports whether the backing allocation belongs to `device`'s scope.
    pub fn belongs_to(&self, device: &DeviceDma) -> bool {
        // SAFETY: `self` uniquely owns this checked-out slot.
        unsafe { self.shared().slot(self.slot).backing_ref() }.belongs_to(device)
    }

    /// Returns a read-only CPU slice view while the token is not in flight or quarantined.
    ///
    /// # Panics
    ///
    /// Panics if the token or its pool is quarantined, or while owned by hardware.
    pub fn as_slice_cpu(&self) -> &[u8] {
        let shared = self.shared();
        let slot = shared.slot(self.slot);
        assert!(
            !shared.is_quarantined() && !slot.is_quarantined(),
            "cannot read a quarantined DMA buffer"
        );
        assert!(
            slot.handoff_state() != BufferHandoffState::InFlight,
            "cannot read an in-flight DMA buffer"
        );
        // SAFETY: `self` uniquely owns this checked-out slot, it is `!Sync`, and
        // the checks above prove the device does not currently own it.
        unsafe { slot.backing_ref() }.as_slice_cpu()
    }

    /// Returns a mutable CPU slice view after verifying CPU ownership and
    /// clearing any prior prepared state.
    ///
    /// # Safety
    ///
    /// The caller must ensure no concurrent device access or unreferenced raw
    /// pointer alias overlaps the returned slice.
    ///
    /// # Panics
    ///
    /// Panics if the token or its pool is quarantined, or while owned by hardware.
    pub unsafe fn as_mut_slice_cpu(&mut self) -> &mut [u8] {
        let shared = self.shared();
        let slot = shared.slot(self.slot);
        assert!(
            !shared.is_quarantined() && !slot.is_quarantined(),
            "cannot mutably access a quarantined DMA buffer"
        );
        assert!(
            slot.handoff_state() != BufferHandoffState::InFlight,
            "cannot mutably access an in-flight DMA buffer"
        );
        if slot.handoff_state() == BufferHandoffState::Prepared {
            slot.set_cpu_owned();
        }
        // SAFETY: `&mut self` proves exclusive ownership, state checks reject
        // in-flight and quarantined tokens, and the caller upholds the aliasing
        // and device-quiescence contract.
        unsafe { (&mut *slot.backing_ptr()).as_mut_slice_cpu() }
    }

    /// Runs a CPU read closure over the leading `len` bytes while CPU-owned or prepared.
    ///
    /// # Panics
    ///
    /// Panics if the token or its pool is quarantined, or while owned by hardware.
    pub fn read_with_cpu<R>(&self, len: usize, f: impl FnOnce(&[u8]) -> R) -> R {
        let shared = self.shared();
        let slot = shared.slot(self.slot);
        assert!(
            !shared.is_quarantined() && !slot.is_quarantined(),
            "cannot read a quarantined DMA buffer"
        );
        assert!(
            slot.handoff_state() != BufferHandoffState::InFlight,
            "cannot read an in-flight DMA buffer"
        );
        // SAFETY: `self` uniquely owns this checked-out slot, it is `!Sync`, and
        // the checks above prove the device does not currently own it.
        unsafe { slot.backing_ref() }.read_with_cpu(len, f)
    }

    /// Prepares `0..len` for device access exactly once while keeping
    /// quarantine and range checks ahead of any no-op fast path.
    pub fn prepare_prefix_for_device(&self, len: usize) -> Result<(), DmaAccessError> {
        let shared = self.shared();
        let slot = shared.slot(self.slot);
        if shared.is_quarantined() || slot.is_quarantined() {
            return Err(DmaAccessError::Quarantined);
        }
        // SAFETY: `self` uniquely owns this checked-out slot.
        let backing = unsafe { slot.backing_ref() };
        if len > backing.bytes_len() {
            return Err(DmaAccessError::InvalidArgument(
                "DMA prepare prefix exceeds buffer capacity",
            ));
        }
        match slot.handoff_state() {
            BufferHandoffState::Quarantined => return Err(DmaAccessError::Quarantined),
            BufferHandoffState::InFlight => return Err(DmaAccessError::Busy),
            BufferHandoffState::Prepared if slot.prepared_len() >= len => {
                shared.record_sync_to_device_skipped();
                return Ok(());
            }
            BufferHandoffState::CpuOwned | BufferHandoffState::Prepared => {}
        }
        backing.prepare_for_device(0..len);
        slot.set_prepared(len);
        shared.record_sync_to_device();
        Ok(())
    }

    /// Transitions a prepared token into hardware-owned state immediately before
    /// descriptor publication.
    pub fn mark_in_flight(&self) -> Result<(), DmaAccessError> {
        let shared = self.shared();
        let slot = shared.slot(self.slot);
        if shared.is_quarantined() || slot.is_quarantined() {
            return Err(DmaAccessError::Quarantined);
        }
        match slot.handoff_state() {
            BufferHandoffState::Prepared => shared.publish_prepared(slot),
            BufferHandoffState::InFlight => Err(DmaAccessError::Busy),
            BufferHandoffState::Quarantined => Err(DmaAccessError::Quarantined),
            BufferHandoffState::CpuOwned => Err(DmaAccessError::InvalidArgument(
                "DMA buffer must be prepared before entering flight",
            )),
        }
    }

    /// Rolls back an unpublished prepared token to CPU ownership without
    /// invalidating cache lines.
    pub fn rollback_to_cpu(&self) -> Result<(), DmaAccessError> {
        let shared = self.shared();
        let slot = shared.slot(self.slot);
        if shared.is_quarantined() || slot.is_quarantined() {
            return Err(DmaAccessError::Quarantined);
        }
        match slot.handoff_state() {
            BufferHandoffState::InFlight => Err(DmaAccessError::Busy),
            BufferHandoffState::Quarantined => Err(DmaAccessError::Quarantined),
            BufferHandoffState::Prepared | BufferHandoffState::CpuOwned => {
                slot.set_cpu_owned();
                Ok(())
            }
        }
    }

    /// Rolls back a token that was marked in flight immediately before a
    /// fallible submission rejected publication before hardware could observe
    /// the descriptor.
    ///
    /// # Safety
    ///
    /// The caller must prove the descriptor chain was never published to
    /// hardware and no device DMA can read or write this buffer.
    pub unsafe fn rollback_unpublished_to_cpu(&self) {
        let shared = self.shared();
        let slot = shared.slot(self.slot);
        if shared.is_quarantined() || slot.is_quarantined() {
            return;
        }
        slot.set_cpu_owned();
        shared.record_sync_to_cpu_skipped();
    }

    /// Completes a device-written prefix for CPU reads exactly once.
    ///
    /// Pure `ToDevice` completions and already CPU-owned tokens skip cache
    /// invalidation. Quarantine and range checks always run first.
    ///
    /// # Safety
    ///
    /// If the token is [`BufferHandoffState::InFlight`], the caller must prove
    /// that the device has finished accessing this buffer or that DMA has been
    /// confirmed stopped, and that any device writes are covered by `0..len`
    /// for `FromDevice` or `Bidirectional` transfers.
    pub unsafe fn complete_prefix_for_cpu(&self, len: usize) {
        let shared = self.shared();
        let slot = shared.slot(self.slot);
        // SAFETY: `self` uniquely owns this checked-out slot.
        let backing = unsafe { slot.backing_ref() };
        assert!(
            len <= backing.bytes_len(),
            "DMA completion exceeds buffer capacity"
        );
        if shared.is_quarantined() || slot.is_quarantined() {
            return;
        }
        if slot.handoff_state() == BufferHandoffState::CpuOwned {
            shared.record_sync_to_cpu_skipped();
            return;
        }
        if backing.direction() == DmaDirection::ToDevice {
            slot.set_cpu_owned();
            shared.record_sync_to_cpu_skipped();
            return;
        }
        backing.complete_for_cpu(0..len);
        slot.set_cpu_owned();
        shared.record_sync_to_cpu();
    }

    /// Marks an unpublished token CPU-owned without cache invalidation after
    /// CPU-side writes or copies.
    ///
    /// Returns [`DmaAccessError::Busy`] if the token is currently in flight and
    /// [`DmaAccessError::Quarantined`] if the token or pool is quarantined.
    pub fn complete_from_cpu(&self) -> Result<(), DmaAccessError> {
        let shared = self.shared();
        let slot = shared.slot(self.slot);
        if shared.is_quarantined() || slot.is_quarantined() {
            return Err(DmaAccessError::Quarantined);
        }
        match slot.handoff_state() {
            BufferHandoffState::InFlight => Err(DmaAccessError::Busy),
            BufferHandoffState::Quarantined => Err(DmaAccessError::Quarantined),
            BufferHandoffState::Prepared | BufferHandoffState::CpuOwned => {
                slot.set_cpu_owned();
                shared.record_sync_to_cpu_skipped();
                Ok(())
            }
        }
    }

    /// Marks an in-flight token CPU-owned without cache invalidation after the
    /// caller proves hardware will no longer access the buffer (for example,
    /// after confirmed DMA stop or a software-copied transport completion).
    ///
    /// # Safety
    ///
    /// The caller must prove that the device is no longer reading or writing
    /// this buffer and that no un-invalidated device-written bytes will be read.
    pub unsafe fn complete_from_cpu_after_stop(&self) {
        let shared = self.shared();
        let slot = shared.slot(self.slot);
        if shared.is_quarantined() || slot.is_quarantined() {
            return;
        }
        slot.set_cpu_owned();
        shared.record_sync_to_cpu_skipped();
    }

    /// Grants mutable CPU access to `0..len` and invalidates any earlier
    /// prepared state so subsequent submissions re-publish modified bytes.
    pub fn write_cpu_checked<R>(&mut self, len: usize, f: impl FnOnce(&mut [u8]) -> R) -> R {
        let shared = self.shared();
        let slot = shared.slot(self.slot);
        assert!(
            !shared.is_quarantined() && !slot.is_quarantined(),
            "cannot write to a quarantined DMA buffer"
        );
        assert!(
            slot.handoff_state() != BufferHandoffState::InFlight,
            "cannot write to an in-flight DMA buffer"
        );
        if slot.handoff_state() == BufferHandoffState::Prepared {
            slot.set_cpu_owned();
        }
        // SAFETY: `&mut self` proves exclusive ownership of this slot.
        unsafe { &mut *slot.backing_ptr() }.write_with_cpu(len, f)
    }

    /// Clears a prepared prefix if the requested logical length grew past it.
    pub fn invalidate_prepared_if_expanded(&self, new_len: usize) {
        let shared = self.shared();
        let slot = shared.slot(self.slot);
        if !shared.is_quarantined()
            && !slot.is_quarantined()
            && slot.handoff_state() == BufferHandoffState::Prepared
            && new_len > slot.prepared_len()
        {
            slot.set_cpu_owned();
        }
    }

    /// Permanently quarantines this slot so it can never be reused or freed.
    pub fn quarantine(&self) {
        self.shared().slot(self.slot).mark_quarantined();
    }
}

impl Drop for ContiguousBuffer {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.take() {
            shared.return_from_drop(self.slot, self.generation);
        }
    }
}
