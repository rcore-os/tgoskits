//! Stable delivery locks indexed by virtual CPU.

use alloc::boxed::Box;
use core::{
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicU64, Ordering},
};

use ax_sync::{RawSpinLock, RawSpinLockIrqSaveGuard};

use crate::{GicAffinity, GicVcpuId, VcpuInterruptState};

const DETACHED: u64 = u64::MAX;

pub(super) struct VcpuInterrupts {
    slots: Box<[VcpuSlot]>,
}

struct VcpuSlot {
    affinity: AtomicU64,
    state: RawSpinLock<Option<VcpuInterruptState>>,
}

pub(super) struct VcpuInterruptGuard<'a>(RawSpinLockIrqSaveGuard<'a, Option<VcpuInterruptState>>);

impl Deref for VcpuInterruptGuard<'_> {
    type Target = VcpuInterruptState;

    fn deref(&self) -> &Self::Target {
        self.0
            .as_ref()
            .expect("delivery guard owns an attached slot")
    }
}

impl DerefMut for VcpuInterruptGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0
            .as_mut()
            .expect("delivery guard owns an attached slot")
    }
}

impl VcpuInterrupts {
    pub(super) fn new(count: usize) -> Self {
        let slots = (0..count)
            .map(|_| VcpuSlot {
                affinity: AtomicU64::new(DETACHED),
                state: RawSpinLock::new_initialized(None),
            })
            .collect();
        Self { slots }
    }

    pub(super) fn get(&self, vcpu: GicVcpuId) -> Option<VcpuInterruptGuard<'_>> {
        let state = self.slots.get(vcpu.raw())?.state.lock_irqsave();
        if state.is_some() {
            Some(VcpuInterruptGuard(state))
        } else {
            None
        }
    }

    /// Publishes a prepared slot under the controller's attachment gate.
    pub(super) fn insert(&self, vcpu: GicVcpuId, state: VcpuInterruptState) {
        let slot = &self.slots[vcpu.raw()];
        let mut guard = slot.state.lock_irqsave();
        assert!(guard.is_none());
        let affinity = state.affinity().mpidr();
        *guard = Some(state);
        slot.affinity.store(affinity, Ordering::Release);
    }

    /// Transfers the detached state for destruction outside the source lock.
    pub(super) fn remove(&self, vcpu: GicVcpuId) -> Option<VcpuInterruptState> {
        let slot = self.slots.get(vcpu.raw())?;
        let mut state = slot.state.lock_irqsave();
        slot.affinity.store(DETACHED, Ordering::Release);
        state.take()
    }

    /// A topology snapshot. Dereference through `get` to validate liveness
    /// when the caller does not hold the attachment gate.
    pub(super) fn affinity(&self, vcpu: GicVcpuId) -> Option<GicAffinity> {
        let raw = self.slots.get(vcpu.raw())?.affinity.load(Ordering::Acquire);
        (raw != DETACHED).then(|| GicAffinity::from_mpidr(raw))
    }

    pub(super) fn contains(&self, vcpu: GicVcpuId) -> bool {
        self.affinity(vcpu).is_some()
    }

    pub(super) fn ids(&self) -> impl Iterator<Item = GicVcpuId> + '_ {
        (0..self.slots.len())
            .map(GicVcpuId::new)
            .filter(|&vcpu| self.contains(vcpu))
    }

    /// Consume and drop each guard before advancing to the next vCPU.
    pub(super) fn iter(&self) -> impl Iterator<Item = (GicVcpuId, VcpuInterruptGuard<'_>)> + '_ {
        self.ids().filter_map(|vcpu| Some((vcpu, self.get(vcpu)?)))
    }
}
