use alloc::{sync::Arc, vec::Vec};
use core::{
    num::NonZeroUsize,
    ptr::{self, NonNull},
};

use ax_alloc::{OwnedPages, PageRequest, PageSegment, UsageKind, global_allocator};
use ax_cpu::{
    PhysAddr,
    paging::{EptEntry, EptFlags, EptMemoryType},
    virtualization::{ControlMemory, StateMemory},
};
use ax_memory_addr::{PAGE_SIZE_4K, PhysAddrRange};
use ax_plat::mem::phys_to_virt;
use page_table_generic as ptg;

use crate::{StarryError, StarryResult, mm::PinnedUserPage};

/// Physically contiguous control page allocation compatible with `ax_cpu` VMX.
pub(super) struct KernelControlPage {
    _pages: OwnedPages,
    paddr: PhysAddr,
    vaddr: NonNull<u8>,
    size: usize,
}

// SAFETY: Ownership of `OwnedPages` is exclusive to this handle and moved
// safely between threads when serialized by a mutex.
unsafe impl Send for KernelControlPage {}
unsafe impl Sync for KernelControlPage {}

impl KernelControlPage {
    pub(super) fn alloc(min_bytes: usize) -> StarryResult<Self> {
        let size = min_bytes.max(PAGE_SIZE_4K).next_multiple_of(PAGE_SIZE_4K);
        let page_count = NonZeroUsize::new(size / PAGE_SIZE_4K).ok_or(StarryError::InvalidInput)?;
        let mut pages = global_allocator()
            .allocate_pages(
                PageRequest::contiguous(page_count, UsageKind::VirtMem)
                    .with_physical_alignment(PAGE_SIZE_4K)
                    .with_virtual_alignment(PAGE_SIZE_4K),
            )
            .map_err(|_| StarryError::NoMemory)?;
        pages.zero();
        let segment = pages.contiguous_segment().ok_or(StarryError::BadState)?;
        let vaddr =
            NonNull::new(segment.virtual_start.as_mut_ptr()).ok_or(StarryError::BadState)?;
        Ok(Self {
            _pages: pages,
            paddr: segment.physical_start,
            vaddr,
            size,
        })
    }

    pub(super) fn phys_range(&self) -> PhysAddrRange {
        PhysAddrRange::from_start_size(self.paddr, self.size)
    }

    pub(super) fn byte_len(&self) -> usize {
        self.size
    }

    pub(super) fn write_bytes(&self, offset: usize, data: &[u8]) {
        assert!(
            offset
                .checked_add(data.len())
                .is_some_and(|end| end <= self.size)
        );
        // SAFETY: `self.vaddr` points to `self.size` exclusive page-backed bytes.
        unsafe {
            ptr::copy_nonoverlapping(data.as_ptr(), self.vaddr.as_ptr().add(offset), data.len());
        }
    }

    pub(super) fn read_bytes(&self, offset: usize, dst: &mut [u8]) {
        assert!(
            offset
                .checked_add(dst.len())
                .is_some_and(|end| end <= self.size)
        );
        // SAFETY: `self.vaddr` points to `self.size` page-backed bytes.
        unsafe {
            ptr::copy_nonoverlapping(self.vaddr.as_ptr().add(offset), dst.as_mut_ptr(), dst.len());
        }
    }

    pub(super) fn read_u8_volatile(&self, offset: usize) -> u8 {
        assert!(offset.checked_add(1).is_some_and(|end| end <= self.size));
        // SAFETY: `self.vaddr` points to `self.size` page-backed bytes shared with userspace.
        unsafe { ptr::read_volatile(self.vaddr.as_ptr().add(offset)) }
    }

    pub(super) fn write_u8_volatile(&self, offset: usize, val: u8) {
        assert!(offset.checked_add(1).is_some_and(|end| end <= self.size));
        // SAFETY: `self.vaddr` points to `self.size` page-backed bytes shared with userspace.
        unsafe { ptr::write_volatile(self.vaddr.as_ptr().add(offset), val) }
    }

    pub(super) fn write_u32_volatile(&self, offset: usize, val: u32) {
        assert!(
            offset.is_multiple_of(4) && offset.checked_add(4).is_some_and(|end| end <= self.size)
        );
        // SAFETY: `offset` is 4-byte aligned within `self.size` page-backed bytes.
        unsafe { ptr::write_volatile(self.vaddr.as_ptr().add(offset).cast::<u32>(), val) }
    }

    pub(super) fn write_u64_volatile(&self, offset: usize, val: u64) {
        assert!(
            offset.is_multiple_of(8) && offset.checked_add(8).is_some_and(|end| end <= self.size)
        );
        // SAFETY: `offset` is 8-byte aligned within `self.size` page-backed bytes.
        unsafe { ptr::write_volatile(self.vaddr.as_ptr().add(offset).cast::<u64>(), val) }
    }

    pub(super) fn write_payload_volatile(&self, offset: usize, total_len: usize, data: &[u8]) {
        assert!(
            data.len() <= total_len
                && offset
                    .checked_add(total_len)
                    .is_some_and(|end| end <= self.size)
        );
        // SAFETY: `offset..offset+total_len` lies within `self.size` page-backed bytes.
        unsafe {
            let base = self.vaddr.as_ptr().add(offset);
            ptr::write_bytes(base, 0, total_len);
            if !data.is_empty() {
                ptr::copy_nonoverlapping(data.as_ptr(), base, data.len());
            }
        }
    }
}

unsafe impl StateMemory for KernelControlPage {
    fn virtual_address(&self) -> NonNull<u8> {
        self.vaddr
    }

    fn byte_len(&self) -> usize {
        self.size
    }
}

unsafe impl ControlMemory for KernelControlPage {
    fn physical_address(&self) -> PhysAddr {
        self.paddr
    }
}

/// Shareable handle to a [`KernelControlPage`] for guest XSAVE inspection.
#[derive(Clone)]
pub(super) struct SharedControlPage(pub(super) Arc<KernelControlPage>);

unsafe impl StateMemory for SharedControlPage {
    fn virtual_address(&self) -> NonNull<u8> {
        self.0.vaddr
    }

    fn byte_len(&self) -> usize {
        self.0.size
    }
}

unsafe impl ControlMemory for SharedControlPage {
    fn physical_address(&self) -> PhysAddr {
        self.0.paddr
    }
}

#[derive(Clone, Copy)]
pub(super) struct EptPageTableMetadata;

impl ptg::TableMeta for EptPageTableMetadata {
    type P = EptEntry;

    const PAGE_SIZE: usize = PAGE_SIZE_4K;
    const LEVEL_BITS: &[usize] = &[9, 9, 9, 9];
    const MAX_BLOCK_LEVEL: usize = 3;

    fn flush(_vaddr: Option<ptg::VirtAddr>) {
        // EPT translations are invalidated via INVEPT on VM-entry, never host INVLPG/CR3.
    }
}

pub(super) fn alloc_zeroed_frame_4k() -> Option<PhysAddr> {
    let count = NonZeroUsize::new(1)?;
    let mut pages = global_allocator()
        .allocate_pages(
            PageRequest::contiguous(count, UsageKind::VirtMem)
                .with_physical_alignment(PAGE_SIZE_4K)
                .with_virtual_alignment(PAGE_SIZE_4K),
        )
        .ok()?;
    pages.zero();
    let segment = pages.into_raw_contiguous().ok()?;
    Some(segment.physical_start)
}

pub(super) fn dealloc_frame_4k(frame: PhysAddr) {
    let Some(page_count) = NonZeroUsize::new(1) else {
        return;
    };
    let segment = PageSegment {
        physical_start: frame,
        virtual_start: phys_to_virt(frame),
        page_count,
    };
    // SAFETY: `frame` was allocated by `alloc_zeroed_frame_4k` as a single 4 KiB
    // `UsageKind::VirtMem` page and has no remaining references.
    unsafe { global_allocator().release_raw_contiguous(segment, UsageKind::VirtMem) };
}

#[derive(Clone, Copy, Default)]
pub(super) struct EptFrameAllocator;

impl ptg::FrameAllocator for EptFrameAllocator {
    fn alloc_frame(&self) -> Option<ptg::PhysAddr> {
        alloc_zeroed_frame_4k()
    }

    fn dealloc_frame(&self, frame: ptg::PhysAddr) {
        dealloc_frame_4k(frame);
    }

    fn phys_to_virt(&self, paddr: ptg::PhysAddr) -> *mut u8 {
        phys_to_virt(paddr).as_mut_ptr()
    }
}

pub(super) struct KvmMemorySlot {
    pub slot: u32,
    pub guest_phys_addr: u64,
    pub memory_size: u64,
    pub pages: Vec<PinnedUserPage>,
}

pub(super) struct KvmMemorySpace {
    table: ptg::PageTable<EptPageTableMetadata, EptFrameAllocator>,
    slots: Vec<KvmMemorySlot>,
}

impl KvmMemorySpace {
    pub(super) fn new() -> StarryResult<Self> {
        let table = ptg::PageTable::new(EptFrameAllocator).map_err(|_| StarryError::NoMemory)?;
        Ok(Self {
            table,
            slots: Vec::new(),
        })
    }

    pub(super) fn root_paddr(&self) -> PhysAddr {
        self.table.root_paddr()
    }

    pub(super) fn set_user_memory_region(
        &mut self,
        slot_id: u32,
        flags: u32,
        guest_phys_addr: u64,
        memory_size: u64,
        _userspace_addr: u64,
        pinned: Vec<PinnedUserPage>,
    ) -> StarryResult<()> {
        let existing_idx = self.slots.iter().position(|s| s.slot == slot_id);

        if memory_size == 0 {
            if let Some(idx) = existing_idx {
                let removed = self.slots.swap_remove(idx);
                let _ = self.table.unmap(
                    ptg::VirtAddr::from_usize(removed.guest_phys_addr as usize),
                    removed.memory_size as usize,
                );
            }
            return Ok(());
        }

        let new_end = guest_phys_addr
            .checked_add(memory_size)
            .ok_or(StarryError::InvalidInput)?;
        for s in &self.slots {
            if s.slot == slot_id {
                continue;
            }
            let s_end = s.guest_phys_addr + s.memory_size;
            if guest_phys_addr < s_end && new_end > s.guest_phys_addr {
                return Err(StarryError::AlreadyExists);
            }
        }

        if let Some(idx) = existing_idx {
            let old = self.slots.swap_remove(idx);
            let _ = self.table.unmap(
                ptg::VirtAddr::from_usize(old.guest_phys_addr as usize),
                old.memory_size as usize,
            );
        }

        let mut ept_flags = EptFlags::READ | EptFlags::EXECUTE | EptFlags::IGNORE_PAT;
        if flags & super::abi::KVM_MEM_READONLY == 0 {
            ept_flags |= EptFlags::WRITE;
        }
        ept_flags = ept_flags.with_memory_type(EptMemoryType::WriteBack);

        let mut mapped_bytes = 0usize;
        for (idx, page) in pinned.iter().enumerate() {
            let gpa = (guest_phys_addr as usize) + idx * PAGE_SIZE_4K;
            if self
                .table
                .map_page(
                    ptg::VirtAddr::from_usize(gpa),
                    page.paddr(),
                    PAGE_SIZE_4K,
                    ept_flags,
                )
                .is_err()
            {
                if mapped_bytes > 0 {
                    let _ = self.table.unmap(
                        ptg::VirtAddr::from_usize(guest_phys_addr as usize),
                        mapped_bytes,
                    );
                }
                return Err(StarryError::NoMemory);
            }
            mapped_bytes += PAGE_SIZE_4K;
        }

        self.slots.push(KvmMemorySlot {
            slot: slot_id,
            guest_phys_addr,
            memory_size,
            pages: pinned,
        });
        Ok(())
    }

    pub(super) fn read_guest_bytes(&self, gpa: u64, dst: &mut [u8]) -> StarryResult<()> {
        let mut cur_gpa = gpa;
        let mut offset = 0usize;
        while offset < dst.len() {
            let paddr = self.translate_gpa(cur_gpa).ok_or(StarryError::BadAddress)?;
            let page_off = (cur_gpa as usize) & (PAGE_SIZE_4K - 1);
            let chunk = (dst.len() - offset).min(PAGE_SIZE_4K - page_off);
            let src = unsafe { phys_to_virt(paddr).as_ptr().add(page_off) };
            unsafe { ptr::copy_nonoverlapping(src, dst.as_mut_ptr().add(offset), chunk) };
            offset += chunk;
            cur_gpa += chunk as u64;
        }
        Ok(())
    }

    pub(super) fn write_guest_bytes(&self, gpa: u64, data: &[u8]) -> StarryResult<()> {
        let mut remaining = data;
        let mut cur_gpa = gpa;
        while !remaining.is_empty() {
            let paddr = self.translate_gpa(cur_gpa).ok_or(StarryError::BadAddress)?;
            let page_off = (cur_gpa as usize) & (PAGE_SIZE_4K - 1);
            let chunk = remaining.len().min(PAGE_SIZE_4K - page_off);
            let dst = unsafe { phys_to_virt(paddr).as_mut_ptr().add(page_off) };
            unsafe { ptr::copy_nonoverlapping(remaining.as_ptr(), dst, chunk) };
            remaining = &remaining[chunk..];
            cur_gpa += chunk as u64;
        }
        Ok(())
    }

    fn translate_gpa(&self, gpa: u64) -> Option<PhysAddr> {
        for slot in &self.slots {
            let start = slot.guest_phys_addr;
            let end = start + slot.memory_size;
            if gpa >= start && gpa < end {
                let page_idx = ((gpa - start) as usize) / PAGE_SIZE_4K;
                return self
                    .slots
                    .iter()
                    .find(|s| s.slot == slot.slot)
                    .and_then(|s| s.pages.get(page_idx))
                    .map(|p| p.paddr());
            }
        }
        None
    }
}

impl Drop for KvmMemorySpace {
    fn drop(&mut self) {
        for slot in self.slots.drain(..) {
            let _ = self.table.unmap(
                ptg::VirtAddr::from_usize(slot.guest_phys_addr as usize),
                slot.memory_size as usize,
            );
        }
    }
}

#[cfg(all(test, axtest))]
mod tests {
    use super::KernelControlPage;
    use crate::pseudofs::dev::kvm::abi::KvmRun;

    #[axtest::axtest]
    fn kernel_control_page_volatile_payload_zero_fills_tail() {
        let page = KernelControlPage::alloc(4096).expect("alloc control page");
        let reason: u64 = 0x1234_5678_9abc_def0;
        page.write_u8_volatile(KvmRun::IMMEDIATE_EXIT_OFFSET, 1);
        assert_eq!(page.read_u8_volatile(KvmRun::IMMEDIATE_EXIT_OFFSET), 1);

        page.write_payload_volatile(
            KvmRun::EXIT_PAYLOAD_OFFSET,
            KvmRun::EXIT_PAYLOAD_LEN,
            &[0xff; 32],
        );
        page.write_payload_volatile(
            KvmRun::EXIT_PAYLOAD_OFFSET,
            KvmRun::EXIT_PAYLOAD_LEN,
            &reason.to_le_bytes(),
        );
        let mut head = [0u8; 8];
        let mut tail = [0xffu8; 8];
        page.read_bytes(KvmRun::EXIT_PAYLOAD_OFFSET, &mut head);
        page.read_bytes(KvmRun::EXIT_PAYLOAD_OFFSET + 8, &mut tail);
        assert_eq!(u64::from_le_bytes(head), reason);
        assert_eq!(tail, [0u8; 8]);
    }
}
