//! Guest physical memory slots (`KVM_SET_USER_MEMORY_REGION`), user-page pinning,
//! and 4-level AMD NPT / Intel EPT nested page table synchronization.

use alloc::collections::BTreeMap;

use ax_cpu::{
    paging::{EptEntry, EptFlags, EptMemoryType, MappingFlags as CpuMappingFlags, Pte as NptPte},
    virtualization::Backend,
};
use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, VirtAddr, VirtAddrRange};
use ax_runtime::hal::mem::phys_to_virt;
use kvm_uapi::{KVM_MEM_LOG_DIRTY_PAGES, KVM_MEM_READONLY, KvmUserspaceMemoryRegion};
use page_table_generic::{PageTable, TableMeta};

use super::control_mem::KvmNestedFrameAllocator;
use crate::{StarryError, StarryResult, mm::KvmPinnedUserPages, task::UserTaskRef};

/// Maximum user memory slots per VM (`KVM_CAP_NR_MEMSLOTS`).
pub(crate) const MAX_MEMSLOTS: u32 = 64;
const VALID_MEM_FLAGS: u32 = KVM_MEM_LOG_DIRTY_PAGES | KVM_MEM_READONLY;

#[derive(Clone, Copy)]
struct NptTableMeta;

impl TableMeta for NptTableMeta {
    type P = NptPte;

    const PAGE_SIZE: usize = PAGE_SIZE_4K;
    const LEVEL_BITS: &'static [usize] = &[9, 9, 9, 9];
    const MAX_BLOCK_LEVEL: usize = 3;
    const STRICT_ADDRESS_WIDTH: bool = true;

    fn flush(_vaddr: Option<page_table_generic::VirtAddr>) {
        // Nested TLB invalidation is driven by `KvmVm::tlb_generation` on `VMRUN`.
    }
}

#[derive(Clone, Copy)]
struct EptTableMeta;

impl TableMeta for EptTableMeta {
    type P = EptEntry;

    const PAGE_SIZE: usize = PAGE_SIZE_4K;
    const LEVEL_BITS: &'static [usize] = &[9, 9, 9, 9];
    const MAX_BLOCK_LEVEL: usize = 3;
    const STRICT_ADDRESS_WIDTH: bool = true;

    fn flush(_vaddr: Option<page_table_generic::VirtAddr>) {
        // Nested EPT invalidation is executed by `Vcpu::run` (`INVEPT`) on entry.
    }
}

enum NestedPageTable {
    Npt(PageTable<NptTableMeta, KvmNestedFrameAllocator>),
    Ept(PageTable<EptTableMeta, KvmNestedFrameAllocator>),
}

impl NestedPageTable {
    fn new(backend: Backend) -> StarryResult<Self> {
        match backend {
            Backend::Svm => PageTable::new(KvmNestedFrameAllocator)
                .map(Self::Npt)
                .map_err(|_| StarryError::NoMemory),
            Backend::Vmx => PageTable::new(KvmNestedFrameAllocator)
                .map(Self::Ept)
                .map_err(|_| StarryError::NoMemory),
        }
    }

    fn root_paddr(&self) -> PhysAddr {
        match self {
            Self::Npt(pt) => pt.root_paddr(),
            Self::Ept(pt) => pt.root_paddr(),
        }
    }

    fn map_4k(&mut self, gpa: u64, hpa: PhysAddr, writable: bool) -> StarryResult {
        let gv = page_table_generic::VirtAddr::from_usize(gpa as usize);
        match self {
            Self::Npt(pt) => {
                // AMD NPT classifies all guest memory accesses (ring 0 and ring 3)
                // as User accesses in the nested page table.
                let mut flags =
                    CpuMappingFlags::READ | CpuMappingFlags::USER | CpuMappingFlags::EXECUTE;
                if writable {
                    flags |= CpuMappingFlags::WRITE;
                }
                pt.map_page(gv, hpa, PAGE_SIZE_4K, flags)
                    .map_err(|_| StarryError::NoMemory)
            }
            Self::Ept(pt) => {
                let mut flags = EptFlags::READ | EptFlags::EXECUTE;
                if writable {
                    flags |= EptFlags::WRITE;
                }
                let flags = flags.with_memory_type(EptMemoryType::WriteBack);
                pt.map_page(gv, hpa, PAGE_SIZE_4K, flags)
                    .map_err(|_| StarryError::NoMemory)
            }
        }
    }

    fn unmap_4k(&mut self, gpa: u64) {
        let gv = page_table_generic::VirtAddr::from_usize(gpa as usize);
        match self {
            Self::Npt(pt) => {
                let _ = pt.unmap_page(gv);
            }
            Self::Ept(pt) => {
                let _ = pt.unmap_page(gv);
            }
        }
    }
}

struct KvmMemorySlot {
    guest_phys_addr: u64,
    memory_size: u64,
    userspace_addr: u64,
    flags: u32,
    pinned: KvmPinnedUserPages,
}

impl KvmMemorySlot {
    fn guest_end(&self) -> u64 {
        self.guest_phys_addr + self.memory_size
    }

    fn is_readonly(&self) -> bool {
        self.flags & KVM_MEM_READONLY != 0
    }
}

/// Authoritative owner of a VM's pinned userspace memory slots and nested page table.
pub(crate) struct KvmMemorySlots {
    slots: BTreeMap<u32, KvmMemorySlot>,
    npt: NestedPageTable,
}

impl KvmMemorySlots {
    pub(crate) fn new(backend: Backend) -> StarryResult<Self> {
        Ok(Self {
            slots: BTreeMap::new(),
            npt: NestedPageTable::new(backend)?,
        })
    }

    /// Physical root address programmed into VMCB `nested_cr3` or VMCS `EPTP`.
    pub(crate) fn root_paddr(&self) -> PhysAddr {
        self.npt.root_paddr()
    }

    /// Validates a `KvmUserspaceMemoryRegion` and prefaults/pins its backing pages
    /// outside the VM memory write lock so sleeping faults never hold `memory_lock`.
    pub(crate) fn prepare_region(
        current: &UserTaskRef,
        region: &KvmUserspaceMemoryRegion,
    ) -> StarryResult<Option<KvmPinnedUserPages>> {
        if region.slot >= MAX_MEMSLOTS || region.flags & !VALID_MEM_FLAGS != 0 {
            return Err(StarryError::InvalidInput);
        }
        if region.memory_size == 0 {
            return Ok(None);
        }
        let mask = (PAGE_SIZE_4K as u64) - 1;
        if region.guest_phys_addr & mask != 0
            || region.memory_size & mask != 0
            || region.userspace_addr & mask != 0
        {
            return Err(StarryError::InvalidInput);
        }
        let _gpa_end = region
            .guest_phys_addr
            .checked_add(region.memory_size)
            .ok_or(StarryError::InvalidInput)?;
        let size = usize::try_from(region.memory_size).map_err(|_| StarryError::InvalidInput)?;
        let ustart =
            usize::try_from(region.userspace_addr).map_err(|_| StarryError::InvalidInput)?;
        let _uend = ustart.checked_add(size).ok_or(StarryError::InvalidInput)?;
        let urange = VirtAddrRange::from_start_size(VirtAddr::from_usize(ustart), size);

        let writable = region.flags & KVM_MEM_READONLY == 0;
        let mm_pin = current.as_thread().proc_data.pin_aspace()?;
        let pinned = mm_pin.pin_user_pages_for_kvm(urange, writable, || current.interrupted())?;
        Ok(Some(pinned))
    }

    /// Commits a prepared memory slot addition, flag update, or deletion into the NPT/EPT.
    pub(crate) fn commit_region(
        &mut self,
        region: &KvmUserspaceMemoryRegion,
        prepared: Option<KvmPinnedUserPages>,
    ) -> StarryResult {
        if region.memory_size == 0 {
            if let Some(removed) = self.slots.remove(&region.slot) {
                self.unmap_slot(&removed);
            }
            return Ok(());
        }

        let pinned = prepared.ok_or(StarryError::InvalidInput)?;
        let new_end = region
            .guest_phys_addr
            .checked_add(region.memory_size)
            .ok_or(StarryError::InvalidInput)?;

        // Reject GPA overlap with any other active slot; moving an existing slot's
        // GPA while non-empty is rejected by Linux KVM with EINVAL.
        if let Some(existing) = self.slots.get(&region.slot)
            && (existing.guest_phys_addr != region.guest_phys_addr
                || existing.memory_size != region.memory_size
                || existing.userspace_addr != region.userspace_addr)
        {
            return Err(StarryError::InvalidInput);
        }
        for (&other_id, other) in &self.slots {
            if other_id != region.slot
                && region.guest_phys_addr < other.guest_end()
                && new_end > other.guest_phys_addr
            {
                return Err(StarryError::InvalidInput);
            }
        }

        if let Some(old) = self.slots.remove(&region.slot) {
            self.unmap_slot(&old);
        }

        let writable = region.flags & KVM_MEM_READONLY == 0;
        for (idx, &hpa) in pinned.frames.iter().enumerate() {
            let page_gpa = region.guest_phys_addr + (idx as u64) * (PAGE_SIZE_4K as u64);
            if let Err(err) = self.npt.map_4k(page_gpa, hpa, writable) {
                for undo in 0..idx {
                    let undo_gpa = region.guest_phys_addr + (undo as u64) * (PAGE_SIZE_4K as u64);
                    self.npt.unmap_4k(undo_gpa);
                }
                return Err(err);
            }
        }

        self.slots.insert(
            region.slot,
            KvmMemorySlot {
                guest_phys_addr: region.guest_phys_addr,
                memory_size: region.memory_size,
                userspace_addr: region.userspace_addr,
                flags: region.flags,
                pinned,
            },
        );
        Ok(())
    }

    /// Returns the number of pages in `slot` for `KVM_GET_DIRTY_LOG`.
    pub(crate) fn slot_page_count(&self, slot: u32) -> Option<usize> {
        self.slots
            .get(&slot)
            .map(|s| (s.memory_size as usize) / PAGE_SIZE_4K)
    }

    /// Copies bytes from guest physical RAM into `dst` (used for guest page-table walks
    /// and MMIO instruction fetching). Returns `false` if any byte lies outside RAM slots.
    pub(crate) fn read_gpa(&self, gpa: u64, dst: &mut [u8]) -> bool {
        let mut offset = 0usize;
        while offset < dst.len() {
            let cur_gpa = match gpa.checked_add(offset as u64) {
                Some(a) => a,
                None => return false,
            };
            let Some(slot) = self.find_slot(cur_gpa) else {
                return false;
            };
            let rel = (cur_gpa - slot.guest_phys_addr) as usize;
            let page_idx = rel / PAGE_SIZE_4K;
            let page_off = rel % PAGE_SIZE_4K;
            let Some(&hpa) = slot.pinned.frames.get(page_idx) else {
                return false;
            };
            let chunk = (PAGE_SIZE_4K - page_off).min(dst.len() - offset);
            // SAFETY: `hpa` is pinned by `slot.pinned` for the lifetime of `&self`,
            // and `[page_off, page_off + chunk)` lies within that 4 KiB frame.
            unsafe {
                let src = phys_to_virt(hpa).as_ptr().add(page_off);
                for i in 0..chunk {
                    dst[offset + i] = src.add(i).read_volatile();
                }
            }
            offset += chunk;
        }
        true
    }

    /// Writes `src` into writable guest physical RAM (used for string `INS` emulation).
    pub(crate) fn write_gpa(&self, gpa: u64, src: &[u8]) -> bool {
        let mut offset = 0usize;
        while offset < src.len() {
            let cur_gpa = match gpa.checked_add(offset as u64) {
                Some(a) => a,
                None => return false,
            };
            let Some(slot) = self.find_slot(cur_gpa) else {
                return false;
            };
            if slot.is_readonly() {
                return false;
            }
            let rel = (cur_gpa - slot.guest_phys_addr) as usize;
            let page_idx = rel / PAGE_SIZE_4K;
            let page_off = rel % PAGE_SIZE_4K;
            let Some(&hpa) = slot.pinned.frames.get(page_idx) else {
                return false;
            };
            let chunk = (PAGE_SIZE_4K - page_off).min(src.len() - offset);
            // SAFETY: `hpa` is a writable frame pinned by `slot.pinned`.
            unsafe {
                let dst = phys_to_virt(hpa).as_mut_ptr().add(page_off);
                for i in 0..chunk {
                    dst.add(i).write_volatile(src[offset + i]);
                }
            }
            offset += chunk;
        }
        true
    }

    fn find_slot(&self, gpa: u64) -> Option<&KvmMemorySlot> {
        self.slots
            .values()
            .find(|slot| gpa >= slot.guest_phys_addr && gpa < slot.guest_end())
    }

    fn unmap_slot(&mut self, slot: &KvmMemorySlot) {
        let count = slot.pinned.frames.len();
        for idx in 0..count {
            let page_gpa = slot.guest_phys_addr + (idx as u64) * (PAGE_SIZE_4K as u64);
            self.npt.unmap_4k(page_gpa);
        }
    }
}

impl Drop for KvmMemorySlots {
    fn drop(&mut self) {
        let keys: alloc::vec::Vec<u32> = self.slots.keys().copied().collect();
        for key in keys {
            if let Some(slot) = self.slots.remove(&key) {
                self.unmap_slot(&slot);
            }
        }
    }
}
