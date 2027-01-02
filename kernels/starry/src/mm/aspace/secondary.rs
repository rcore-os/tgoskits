//! MM-owned references to normal user RAM for secondary page tables.

use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
};

use ax_memory_addr::MemoryAddr;

use super::{
    AddrSpace, MappingFlags, MappingId, MappingSlot, MappingSlotKey, MappingSource, PAGE_SIZE_4K,
    PhysAddr, SlotState, TlbRange, TlbRequest, VirtAddr, VmEpoch, VmaSnapshot,
    lifecycle::SecondaryExecution,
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

/// Identity and rights only. A failed update may have broken COW, so
/// rollback must never cache or reinstall the original physical address.
pub(crate) struct SecondarySource {
    mapping: MappingId,
    user: VirtAddr,
    writable: bool,
}

impl SecondarySource {
    pub(crate) fn reauthorize(&self, mm: &AddrSpace) -> StarryResult<Box<SecondaryPage>> {
        let page = mm.secondary_page(self.user, self.writable)?;
        if page.slot.mapping != self.mapping {
            return Err(Errno::EAGAIN.into());
        }
        Ok(page)
    }
}

impl SecondaryPage {
    pub(crate) fn source(&self) -> SecondarySource {
        SecondarySource {
            mapping: self.slot.mapping,
            user: self.user,
            writable: self.writable,
        }
    }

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
        let page = TlbRange {
            start: self.user,
            size: PAGE_SIZE_4K,
            exec_related: true,
        };
        change.space_id == self.slot.mm_id
            && change.epoch >= self.epoch
            && (change.ranges.is_empty() || change.ranges.iter().any(|range| range.overlaps(page)))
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

    /// Last-user exit may precede final MM reclaim when a kernel pin survives.
    /// Admission is already closed and the mapping lock has drained any runner.
    pub(super) fn retire_secondary(&mut self) {
        self.revoke_secondary(&TlbRequest::new(self.id, self.vm_epoch(), 0));
        self.secondary.clear();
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

    /// Bound a prefault step by the current leaf and VMA. This does not
    /// authorize any guest mapping and must not survive an MM unlock.
    pub(crate) fn secondary_prefault_end(
        &self,
        user: VirtAddr,
        required: MappingFlags,
    ) -> Option<VirtAddr> {
        let end = self.materialized_leaf_end(user, required)?;
        if end - user <= PAGE_SIZE_4K {
            return Some(end);
        }
        Some(end.min(self.vma_root.lookup_entry(user)?.end()))
    }

    /// Resolve an already faulted-in page. The caller installs the reference
    /// under this same mapping lock. Only normal, write-back user RAM is eligible.
    pub(crate) fn secondary_page(
        &self,
        user: VirtAddr,
        write: bool,
    ) -> StarryResult<Box<SecondaryPage>> {
        let area = self.find_area_snapshot(user).ok_or(Errno::EFAULT)?;
        self.secondary_page_in_area(user, write, &area)
    }

    /// Resolve pages of a single region while the caller holds the final MM
    /// guard. Cache only VMA metadata. Each page still needs a fresh PTE,
    /// mapping identity check and lease, even when it shares a huge leaf.
    pub(crate) fn secondary_page_resolver(
        &self,
        write: bool,
    ) -> impl FnMut(VirtAddr) -> StarryResult<Box<SecondaryPage>> + '_ {
        let mut current: Option<Arc<VmaSnapshot>> = None;
        move |user| {
            if current.as_ref().is_none_or(|area| !area.contains(user)) {
                current = self.find_area_snapshot(user);
            }
            let area = current.as_deref().ok_or(Errno::EFAULT)?;
            self.secondary_page_in_area(user, write, area)
        }
    }

    fn secondary_page_in_area(
        &self,
        user: VirtAddr,
        write: bool,
        area: &VmaSnapshot,
    ) -> StarryResult<Box<SecondaryPage>> {
        let mut required = MappingFlags::USER | MappingFlags::READ;
        required.set(MappingFlags::WRITE, write);
        // A borrowed page set can be charged as shared memory without owning
        // the frames. Check the provider as well as the VMA and actual PTE.
        if !user.as_usize().is_multiple_of(PAGE_SIZE_4K)
            || !self.secondary_ready()
            || !area.rights.contains(required)
            || user
                .checked_add(PAGE_SIZE_4K)
                .is_none_or(|end| end > area.range.end)
            || !matches!(
                *area.group.source,
                MappingSource::Anonymous(_) | MappingSource::File(_)
            )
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
        // A read fault on anonymous RAM may have installed the immutable
        // zero page. It has no RSS charge and must fault again for a write.
        let zero_read = !write
            && !flags.contains(MappingFlags::WRITE)
            && matches!(*area.group.source, MappingSource::Anonymous(_));
        if slot.state() != SlotState::Present
            || slot.mapping != area.group.id
            || slot.mm_id != self.id
            || slot.va != key.va
            || PAGE_SIZE_4K.checked_shl(slot.page_order.get().into()) != Some(size)
            || slot.mapped_paddr().and_then(|p| p.checked_add(offset)) != Some(physical)
            || (slot.resident_kind().is_none() && !zero_read)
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
    use super::{MappingOperation, MmHandle, MutationError};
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

#[cfg(all(test, axtest))]
#[axtest::axtest]
fn secondary_access_follows_the_backing_and_cow_permission() {
    use super::{MappingOperation, SharedMemoryObject};

    let start = VirtAddr::from_usize(0x7400_0000);
    let external = start + PAGE_SIZE_4K;
    let mut mm = AddrSpace::new_empty(start, 2 * PAGE_SIZE_4K).unwrap();
    let read = MappingFlags::READ | MappingFlags::USER;
    mm.map(
        start,
        PAGE_SIZE_4K,
        read | MappingFlags::WRITE,
        false,
        MappingOperation::new_alloc(start, PAGE_SIZE_4K, "[secondary-cow]"),
    )
    .unwrap();
    mm.populate_area(start, PAGE_SIZE_4K, MappingFlags::READ)
        .unwrap();
    let zero = mm.secondary_page(start, false).unwrap();
    assert!(!zero.writable());
    assert!(mm.secondary_page(start, true).is_err());
    mm.write(start, &[0x5a]).unwrap();
    let private = mm.secondary_page(start, true).unwrap();
    assert_ne!(private.physical(), zero.physical());
    let change =
        TlbRequest::new(mm.id, zero.epoch, 0).with_range(TlbRange::new(start + 17, 1).unwrap());
    assert!(zero.revoked_by(&change));
    assert!(!private.revoked_by(&change));

    // The very same frame under a different, external provider must not
    // acquire a guest lease merely because the provider reports shared RSS.
    let borrowed = SharedMemoryObject::borrowed(
        alloc::vec![private.physical()],
        PAGE_SIZE_4K,
        Some(private.slot.page.clone()),
    )
    .unwrap();
    mm.map(
        external,
        PAGE_SIZE_4K,
        read,
        true,
        MappingOperation::new_shared(external, Arc::new(borrowed)),
    )
    .unwrap();
    assert!(mm.query_mapping(external).is_some());
    assert!(mm.secondary_page(external, false).is_err());
    drop(private);
    drop(zero);
    mm.reset_uninstalled_for_loader().unwrap();
}
