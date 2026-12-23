//! MM-backed guest RAM. Only the MM can grant a user page to the EPT.
//! Hardware never sees a GPA-indexed copy of a user page.

use alloc::{boxed::Box, collections::BTreeMap};
use core::{num::NonZeroUsize, ptr::NonNull};

use ax_alloc::{OwnedPages, PageRequest, PageSegment, UsageKind, global_allocator};
use ax_cpu::{
    PhysAddr,
    virtualization::{ControlMemory, StateMemory},
};
use ax_hal::{paging::PagingAllocator, trap::PageFaultFlags};
use ax_memory_addr::VirtAddr;
use axaddrspace::{EptPageTableMetadata, MappingFlags};
use page_table_generic::PageTable;

use crate::{
    Errno, StarryError, StarryResult,
    mm::{MmPin, SecondaryMappings, SecondaryPage, SecondaryRetired, TlbRequest, check_access},
    sync::Mutex,
};

/// A validated access policy and its host and guest address ranges.
#[derive(Clone, Copy)]
pub(crate) struct Region {
    pub slot: u32,
    pub read_only: bool,
    pub guest: u64,
    pub len: u64,
    pub user: u64,
}

pub(crate) const PAGE: usize = 4096;
pub(crate) const SLOTS: usize = 32;
const MAX_RAM: u64 = 256 << 20;

pub(crate) struct Pages(OwnedPages);

impl Pages {
    pub fn new(count: usize) -> StarryResult<Self> {
        let count = NonZeroUsize::new(count).ok_or(StarryError::InvalidInput)?;
        let mut pages = global_allocator()
            .allocate_pages(PageRequest::contiguous(count, UsageKind::Global))
            .map_err(|_| StarryError::NoMemory)?;
        pages.zero();
        Ok(Self(pages))
    }

    fn segment(&self) -> PageSegment {
        self.0
            .contiguous_segment()
            .expect("contiguous page request")
    }

    pub(crate) fn base(&self) -> PhysAddr {
        self.segment().physical_start
    }

    pub fn as_ptr(&self) -> *const u8 {
        self.segment().virtual_start.as_ptr()
    }
}

// SAFETY: the page allocator returns nonempty, aligned, contiguous, zeroed
// storage in the permanent WB mapping. The unique owner releases it on drop.
unsafe impl StateMemory for Pages {
    fn virtual_address(&self) -> NonNull<u8> {
        NonNull::new(self.as_ptr().cast_mut()).expect("allocated direct-map page")
    }

    fn byte_len(&self) -> usize {
        self.0.requested_pages() * PAGE
    }
}

// SAFETY: OwnedPages owns the entire contiguous range. The direct mapping
// stays valid through unbind and the VMXON lease is retired after VMXOFF.
unsafe impl ControlMemory for Pages {
    fn physical_address(&self) -> PhysAddr {
        self.base()
    }
}

// Return the displaced tree and its leases together. Drop the table first,
// outside the mutation locks. No old root may remain in hardware at this point.
pub(super) struct ReplacedTree {
    _table: PageTable<EptPageTableMetadata, PagingAllocator>,
    _ram: BTreeMap<usize, Box<SecondaryPage>>,
}

pub(super) struct Memory {
    slots: [Option<Region>; SLOTS],
    tss: Option<usize>,
    table: PageTable<EptPageTableMetadata, PagingAllocator>,
    ram: BTreeMap<usize, Box<SecondaryPage>>,
    poisoned: bool,
}

impl Memory {
    pub fn new() -> StarryResult<Self> {
        Ok(Self {
            slots: [None; SLOTS],
            tss: None,
            table: PageTable::new(PagingAllocator).map_err(|_| StarryError::NoMemory)?,
            poisoned: false,
            ram: BTreeMap::new(),
        })
    }

    pub fn root(&self) -> StarryResult<PhysAddr> {
        if self.poisoned {
            return Err(StarryError::BadState);
        }
        Ok(self.table.root_paddr())
    }

    // Unrestricted guest mode needs no emulated real-mode TSS, but the
    // three-page compatibility range remains reserved in the guest map.
    pub fn reserve_tss(&mut self, addr: usize) -> StarryResult {
        if addr > u32::MAX as usize - 3 * PAGE || !addr.is_multiple_of(PAGE) {
            return Err(StarryError::InvalidInput);
        }
        if self
            .slots
            .iter()
            .flatten()
            .any(|r| r.guest < (addr + 3 * PAGE) as u64 && r.guest + r.len > addr as u64)
        {
            return Err(Errno::EEXIST.into());
        }
        self.tss = Some(addr);
        Ok(())
    }

    pub fn update(&mut self, slot: Region) -> StarryResult<ReplacedTree> {
        let id = slot.slot as usize;
        if id >= SLOTS
            || (slot.guest | slot.user | slot.len) & 4095 != 0
            || slot
                .guest
                .checked_add(slot.len)
                .is_none_or(|end| end > 1 << 48)
            || check_access(slot.user as usize, slot.len as usize).is_err() && slot.len != 0
        {
            return Err(StarryError::InvalidInput);
        }
        if slot.len == 0 {
            if self.slots[id].is_none() {
                return Err(StarryError::InvalidInput);
            }
        } else {
            if let Some(addr) = self.tss
                && slot.guest < (addr + 3 * PAGE) as u64
                && slot.guest + slot.len > addr as u64
            {
                return Err(Errno::EEXIST.into());
            }
            if let Some(old) = self.slots[id]
                && (old.len != slot.len || old.user != slot.user || old.read_only != slot.read_only)
            {
                return Err(StarryError::InvalidInput);
            }
            let mut remaining = MAX_RAM.checked_sub(slot.len).ok_or(Errno::ENOMEM)?;
            for (i, region) in self.slots.iter().enumerate() {
                let Some(region) = region else { continue };
                if i == id {
                    continue;
                }
                if slot.guest < region.guest + region.len && region.guest < slot.guest + slot.len {
                    return Err(Errno::EEXIST.into());
                }
                remaining = remaining.checked_sub(region.len).ok_or(Errno::ENOMEM)?;
            }
        }
        // Prepare the replacement first. Failed validation or allocation
        // leaves both the old slot and the old translation tree intact.
        let next = PageTable::new(PagingAllocator).map_err(|_| StarryError::NoMemory)?;
        let old = ReplacedTree {
            _table: core::mem::replace(&mut self.table, next),
            _ram: core::mem::take(&mut self.ram),
        };
        self.poisoned = false;
        self.slots[id] = (slot.len != 0).then_some(slot);
        Ok(old)
    }

    // All callers are serialized with guest entry by the MM. Every hardware
    // interval completed a local INVEPT before surrendering its admission.
    fn revoke(&mut self, change: &TlbRequest, retired: &mut SecondaryRetired) {
        let mut failed = false;
        let removed = self.ram.extract_if(.., |&base, page| {
            if !page.revoked_by(change) {
                return false;
            }
            if self.table.unmap_page(VirtAddr::from_usize(base)).is_err() {
                failed = true;
                return false;
            }
            true
        });
        for (_, page) in removed {
            retired.push(page);
        }
        // Fail closed on a walker inconsistency. Only a complete table
        // replacement can discharge the still-owned mapping references.
        self.poisoned |= failed;
    }

    fn resolve(&self, base: usize, write: bool) -> StarryResult<VirtAddr> {
        let slot = self
            .slots
            .iter()
            .flatten()
            .find(|s| (s.guest..s.guest + s.len).contains(&(base as u64)))
            .ok_or(Errno::EFAULT)?;
        if write && slot.read_only {
            return Err(Errno::EFAULT.into());
        }
        Ok(VirtAddr::from_usize(
            slot.user as usize + (base - slot.guest as usize),
        ))
    }

    fn install(&mut self, base: usize, page: Box<SecondaryPage>) -> StarryResult {
        let address = VirtAddr::from_usize(base);
        let mut flags = MappingFlags::READ | MappingFlags::EXECUTE;
        flags.set(MappingFlags::WRITE, page.writable());
        if self.ram.contains_key(&base) {
            self.table
                .remap_page(address, page.physical(), flags)
                .map_err(|_| StarryError::BadState)?;
        } else {
            self.table
                .map_page(address, page.physical(), PAGE, flags)
                .map_err(|_| StarryError::NoMemory)?;
        }
        self.ram.insert(base, page);
        Ok(())
    }
}

impl SecondaryMappings for Mutex<Memory> {
    fn revoke(&self, change: &TlbRequest, retired: &mut SecondaryRetired) {
        self.lock().revoke(change, retired);
    }
}

/// A fault may sleep and perform COW. Keep neither MM nor EPT locked then,
/// and repeat slot translation and permission checks before publishing.
pub(super) fn fault(memory: &Mutex<Memory>, pin: &MmPin, gpa: usize, write: bool) -> StarryResult {
    let base = gpa & !(PAGE - 1);
    let user = {
        let mm = pin.lock();
        // Slot updates require this same MM lock. Release EPT before
        // walking host PTEs, and reacquire it only for publication.
        let user = memory.lock().resolve(base, write)?;
        match mm.secondary_page(user, write) {
            Ok(page) => return memory.lock().install(base, page),
            Err(error) if error.linux_errno() == Errno::EFAULT => user,
            Err(error) => return Err(error),
        }
    };
    let access = if write {
        PageFaultFlags::WRITE
    } else {
        PageFaultFlags::READ
    };
    if !pin.handle_page_fault(user, PageFaultFlags::USER | access) {
        return Err(Errno::EFAULT.into());
    }
    let mm = pin.lock();
    let page = mm.secondary_page(user, write)?;
    let mut ept = memory.lock();
    if ept.resolve(base, write)? != user {
        return Err(Errno::EAGAIN.into());
    }
    ept.install(base, page)
}

#[cfg(all(test, axtest))]
mod tests {
    use super::{Memory, PAGE, Region};
    use crate::{Errno, config::USER_SPACE_BASE};

    #[axtest::axtest]
    fn mm_revokes_all_aliases_and_releases_the_ept_observer() {
        use alloc::sync::Arc;

        use ax_memory_addr::VirtAddr;
        use ax_runtime::hal::paging::MappingFlags;

        use crate::{
            mm::{AddrSpace, MappingOperation, MmHandle, SecondaryMappings},
            sync::Mutex,
        };

        let start = VirtAddr::from_usize(0x7200_0000);
        let space = AddrSpace::new_empty(start, 2 * PAGE).unwrap();
        let handle = MmHandle::from_arc(Arc::new(Mutex::new(space))).unwrap();
        let pin = handle.pin().unwrap();
        let mut mm = pin.lock();
        let read = MappingFlags::READ | MappingFlags::USER;
        mm.map(
            start,
            2 * PAGE,
            read | MappingFlags::WRITE,
            true,
            MappingOperation::new_alloc(start, PAGE, "[kvm-alias]"),
        )
        .unwrap();

        let ept = Arc::new(Mutex::new(Memory::new().unwrap()));
        let observer: Arc<dyn SecondaryMappings> = ept.clone();
        let weak = Arc::downgrade(&observer);
        let _registration = mm.register_secondary(weak.clone()).unwrap();
        drop(observer);
        let other = Arc::new(Mutex::new(Memory::new().unwrap()));
        let observer: Arc<dyn SecondaryMappings> = other.clone();
        let _other_registration = mm.register_secondary(Arc::downgrade(&observer)).unwrap();
        drop(observer);
        let shared = mm.secondary_page(start + PAGE, true).unwrap();
        other.lock().install(0x4000, shared).unwrap();
        for (gpa, user) in [(0x1000, start), (0x2000, start), (0x3000, start + PAGE)] {
            let page = mm.secondary_page(user, true).unwrap();
            ept.lock().install(gpa, page).unwrap();
        }
        mm.protect(start, PAGE, read).unwrap();
        assert!(mm.secondary_page(start, true).is_err());
        {
            let memory = ept.lock();
            assert!(!memory.poisoned);
            assert_eq!(memory.ram.len(), 1);
            for gpa in [0x1000, 0x2000] {
                assert!(memory.table.query(VirtAddr::from_usize(gpa)).is_err());
            }
            assert!(memory.table.query(VirtAddr::from_usize(0x3000)).is_ok());
        }
        let lease = ept.lock().ram[&0x3000].mapping_lease();
        mm.unmap(start + PAGE, PAGE).unwrap();
        assert!(ept.lock().ram.is_empty());
        assert!(other.lock().ram.is_empty());
        // Removal and release are separate. The EPT observer must not be
        // the last owner to drop an old mapping under the MM or EPT lock.
        assert!(lease.upgrade().is_some(), "released inside the MM lock");
        drop(mm);
        assert!(
            lease.upgrade().is_none(),
            "retired page leaked after unlock"
        );
        drop(ept);
        assert!(weak.upgrade().is_none());
        // Retiring the MM must prune the dead observer and revoke the live
        // one without a preparatory munmap from userspace.
        let mm = pin.lock();
        let last = mm.secondary_page(start, false).unwrap();
        let lease = last.mapping_lease();
        other.lock().install(0x4000, last).unwrap();
        drop(mm);
        drop(pin);
        handle.release_user_ref().unwrap().reclaim().unwrap();
        assert!(other.lock().ram.is_empty());
        assert!(lease.upgrade().is_none());
    }

    #[axtest::axtest]
    fn rejected_slot_move_keeps_its_guest_range_until_deleted() {
        let mut memory = Memory::new().unwrap();
        let first = Region {
            slot: 0,
            read_only: false,
            guest: 0,
            len: 2 * PAGE as u64,
            user: USER_SPACE_BASE as u64,
        };
        let second = Region {
            slot: 1,
            guest: first.len,
            len: PAGE as u64,
            user: first.user + first.len,
            ..first
        };
        memory.update(first).unwrap();
        memory.update(second).unwrap();

        // Move the second slot onto the last page of the first. Its old
        // address must still block relocation of the first slot.
        let left = Region {
            guest: PAGE as u64,
            ..second
        };
        let right = Region {
            guest: second.guest,
            ..first
        };
        for region in [left, right] {
            assert!(matches!(memory.update(region), Err(e) if e.linux_errno() == Errno::EEXIST));
        }

        memory.update(Region { len: 0, ..second }).unwrap();
        memory.update(right).unwrap();
        memory.update(left).unwrap();
    }
}
