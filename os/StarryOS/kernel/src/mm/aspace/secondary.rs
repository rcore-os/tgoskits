//! MM-owned references to normal user RAM for secondary page tables.

use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
};

use ax_memory_addr::MemoryAddr;

use super::{
    AddrSpace, MappingFlags, MappingSlot, MappingSlotKey, PAGE_SIZE_4K, PhysAddr, SlotState,
    TlbRequest, VirtAddr, VmEpoch, lifecycle::SecondaryExecution,
};
use crate::{Errno, StarryResult};

/// The MM owns the mapping identity, including the offset into a split huge page.
/// A frame alone cannot authorize a writable guest mapping after COW.
pub(crate) struct SecondaryPage {
    slot: Arc<MappingSlot>,
    user: VirtAddr,
    physical: PhysAddr,
    epoch: VmEpoch,
    writable: bool,
    // Embedded link: once the PTE has changed, revocation must not allocate.
    next: Option<Box<SecondaryPage>>,
}

impl SecondaryPage {
    #[cfg(all(test, axtest))]
    pub(crate) fn mapping_lease(&self) -> Weak<MappingSlot> {
        Arc::downgrade(&self.slot)
    }

    pub(crate) fn physical(&self) -> PhysAddr {
        self.physical
    }

    pub(crate) fn writable(&self) -> bool {
        self.writable
    }

    /// Retire all guest aliases of this address, independently of other
    /// mappings which happen to share the same frame.
    pub(crate) fn revoked_by(&self, change: &TlbRequest) -> bool {
        // Requests are synchronous under the same lock as page installation.
        // A delayed request for an earlier mapping must not revoke a new one.
        change.space_id == self.slot.mm_id
            && change.epoch.get() >= self.epoch.get()
            && (change.ranges.is_empty()
                || change
                    .ranges
                    .iter()
                    .any(|r| self.user.as_usize().wrapping_sub(r.start.as_usize()) < r.size))
    }
}

/// Removed translations still pin their mapping until the MM has finished
/// publishing and all CPU acknowledgements have arrived. Drained after unlock.
#[derive(Default)]
pub(crate) struct SecondaryRetired(Option<Box<SecondaryPage>>);

impl SecondaryRetired {
    pub(in crate::mm) fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    pub(crate) fn push(&mut self, mut page: Box<SecondaryPage>) {
        page.next = self.0.take();
        self.0 = Some(page);
    }
}

impl Drop for SecondaryRetired {
    fn drop(&mut self) {
        // Large guests can retire thousands of entries in a single unmap.
        while let Some(mut page) = self.0.take() {
            self.0 = page.next.take();
        }
    }
}

/// Called under the MM mapping lock, after the preceding hardware interval
/// retired on its own CPU. Never fault, reenter MM or wait for hardware here.
pub(crate) trait SecondaryMappings: Send + Sync {
    fn revoke(&self, change: &TlbRequest, retired: &mut SecondaryRetired);
}

impl AddrSpace {
    pub(crate) fn register_secondary(
        &mut self,
        owner: Weak<dyn SecondaryMappings>,
    ) -> StarryResult<Arc<SecondaryExecution>> {
        self.secondary.retain(|entry| entry.strong_count() != 0);
        self.secondary.try_reserve(1).map_err(|_| Errno::ENOMEM)?;
        let runner =
            Arc::try_new(SecondaryExecution::new(self.id, owner)).map_err(|_| Errno::ENOMEM)?;
        self.secondary.push(Arc::downgrade(&runner));
        Ok(runner)
    }

    pub(super) fn revoke_secondary(&mut self, change: &TlbRequest) {
        self.secondary.retain(|target| {
            let Some(owner) = target.upgrade().and_then(|run| run.owner.upgrade()) else {
                return false;
            };
            owner.revoke(change, &mut self.secondary_retired);
            true
        });
    }

    /// Resolve an already faulted-in page. The caller installs the reference
    /// under this same mapping lock. Only normal, write-back user RAM is eligible.
    pub(crate) fn secondary_page(
        &self,
        user: VirtAddr,
        write: bool,
    ) -> StarryResult<Box<SecondaryPage>> {
        let mut required = MappingFlags::USER | MappingFlags::READ;
        required.set(MappingFlags::WRITE, write);
        if !user.as_usize().is_multiple_of(PAGE_SIZE_4K)
            || self.mutation_gate.needs_repair()
            || !self.can_access_range(user, PAGE_SIZE_4K, required)
        {
            return Err(Errno::EFAULT.into());
        }
        let (physical, flags, size) = self.pt.query(user).map_err(|_| Errno::EFAULT)?;
        if !flags.contains(required)
            || flags.intersects(MappingFlags::DEVICE | MappingFlags::UNCACHED)
        {
            return Err(Errno::EFAULT.into());
        }
        let key = MappingSlotKey {
            space_id: self.id,
            va: user.align_down(size),
        };
        let slot = self.mapping_slots.get(&key).ok_or(Errno::EFAULT)?;
        let offset = user.as_usize() - key.va.as_usize();
        if slot.state() != SlotState::Present
            || slot.mm_id != self.id
            || slot.va != key.va
            || PAGE_SIZE_4K.checked_shl(slot.page_order.get().into()) != Some(size)
            || slot.mapped_paddr().and_then(|p| p.checked_add(offset)) != Some(physical)
            || slot.resident_kind().is_none()
        {
            return Err(Errno::EFAULT.into());
        }
        Box::try_new(SecondaryPage {
            slot: slot.clone(),
            user,
            physical,
            epoch: self.vm_epoch(),
            writable: write,
            next: None,
        })
        .map_err(|_| Errno::ENOMEM.into())
    }
}

#[cfg(all(test, axtest))]
#[axtest::axtest]
fn secondary_lease_waits_for_last_ack_and_unlock() {
    use super::{MappingOperation, MmHandle, MutationError, TlbRange};
    use crate::sync::Mutex;

    let start = VirtAddr::from_usize(0x7300_0000);
    let space = AddrSpace::new_empty(start, PAGE_SIZE_4K).unwrap();
    let handle = MmHandle::from_arc(Arc::new(Mutex::new(space))).unwrap();
    let pin = handle.pin().unwrap();
    let mut mm = pin.lock();
    mm.map(
        start,
        PAGE_SIZE_4K,
        MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER,
        true,
        MappingOperation::new_alloc(start, PAGE_SIZE_4K, "[secondary-ack]"),
    )
    .unwrap();
    let page = mm.secondary_page(start, true).unwrap();
    let lease = page.mapping_lease();
    mm.secondary_retired.push(page);
    mm.unmap(start, PAGE_SIZE_4K).unwrap();

    // Place a second shootdown behind the unmap in this same critical
    // section. The entire retired batch waits for both CPU acknowledgements.
    let id = mm.id;
    let mut mutation = mm.mutation_gate.begin(id, 0b11);
    mutation.add_tlb_range(TlbRange::new(start, PAGE_SIZE_4K).unwrap());
    assert!(matches!(
        mm.mutation_gate.commit(mutation),
        Err(MutationError::TlbPending)
    ));
    let epoch = mm.vm_epoch();
    drop(mm);
    for cpu in [0, 1] {
        let mm = pin.lock();
        mm.acknowledge_tlb(id, epoch, cpu).unwrap();
        assert!(lease.upgrade().is_some());
        drop(mm);
        assert_eq!(lease.upgrade().is_some(), cpu == 0);
    }
    drop(pin);
    handle.release_user_ref().unwrap().reclaim().unwrap();
}
