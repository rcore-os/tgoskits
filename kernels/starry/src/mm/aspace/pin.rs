use alloc::{sync::Arc, vec::Vec};

use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, VirtAddr, is_aligned_4k};
use ax_mm::paging::MappingFlags;
use ax_plat::arch::trap::PageFaultFlags;

use super::{AddrSpace, MappingSlotKey, PageObject};
use crate::{StarryError, StarryResult, mm::check_access, task::UserTaskRef};

/// A host physical page pinned by a VM memory slot while mapped in EPT.
///
/// Retaining the underlying [`PageObject`] keeps both the frame lease alive
/// and `Arc::strong_count > 1`, preventing frame reclamation and swap-out.
pub struct PinnedUserPage {
    paddr: PhysAddr,
    _page: Arc<PageObject>,
}

impl PinnedUserPage {
    /// Returns the pinned host physical address of this 4 KiB page.
    pub const fn paddr(&self) -> PhysAddr {
        self.paddr
    }
}

impl AddrSpace {
    fn pin_resident_pages(
        &self,
        start: VirtAddr,
        byte_len: usize,
        req_flags: MappingFlags,
    ) -> StarryResult<Vec<PinnedUserPage>> {
        if !self.can_access_range(start, byte_len, req_flags) {
            return Err(StarryError::BadAddress);
        }

        let mut pinned = Vec::with_capacity(byte_len / PAGE_SIZE_4K);
        let end = start.as_usize() + byte_len;
        for page_va in (start.as_usize()..end).step_by(PAGE_SIZE_4K) {
            let va = VirtAddr::from_usize(page_va);
            let slot = self
                .mapping_slots
                .range(
                    ..=MappingSlotKey {
                        space_id: self.id,
                        va,
                    },
                )
                .next_back()
                .and_then(|(key, slot)| {
                    if key.space_id != self.id {
                        return None;
                    }
                    let slot_size = PAGE_SIZE_4K.checked_shl(slot.page_order.get().into())?;
                    let slot_end = slot.va.as_usize().checked_add(slot_size)?;
                    (va.as_usize() >= slot.va.as_usize() && va.as_usize() < slot_end)
                        .then_some(slot)
                })
                .ok_or(StarryError::BadAddress)?;

            let offset_in_slot = va.as_usize() - slot.va.as_usize();
            let slot_paddr = slot.mapped_paddr().ok_or(StarryError::BadAddress)?;
            let paddr = PhysAddr::from_usize(slot_paddr.as_usize() + offset_in_slot);
            if self.translate(va)? != paddr {
                return Err(StarryError::BadState);
            }
            pinned.push(PinnedUserPage {
                paddr,
                _page: slot.page.clone(),
            });
        }
        Ok(pinned)
    }
}

/// Faults in and pins the physical pages backing a userspace memory range.
pub fn pin_user_pages(
    task: &UserTaskRef,
    user_addr: usize,
    byte_len: usize,
    writable: bool,
) -> StarryResult<Vec<PinnedUserPage>> {
    if byte_len == 0 || !is_aligned_4k(user_addr) || !is_aligned_4k(byte_len) {
        return Err(StarryError::InvalidInput);
    }
    let Some(end) = user_addr.checked_add(byte_len) else {
        return Err(StarryError::BadAddress);
    };
    let start = VirtAddr::from_usize(user_addr);
    if check_access(start.as_usize(), byte_len).is_err() {
        return Err(StarryError::BadAddress);
    }

    let aspace_pin = task
        .as_thread()
        .proc_data
        .pin_aspace()
        .map_err(|_| StarryError::BadAddress)?;
    if aspace_pin.is_owned_by_current() {
        return Err(StarryError::BadState);
    }

    let mut req_flags = MappingFlags::READ;
    let mut fault_flags = PageFaultFlags::USER | PageFaultFlags::READ;
    if writable {
        req_flags |= MappingFlags::WRITE;
        fault_flags |= PageFaultFlags::WRITE;
    }

    let vma_writable = {
        let guard = aspace_pin.lock();
        if !guard.can_access_range(start, byte_len, req_flags) {
            return Err(StarryError::BadAddress);
        }
        writable || guard.can_access_range(start, byte_len, MappingFlags::READ | MappingFlags::WRITE)
    };

    if vma_writable {
        fault_flags |= PageFaultFlags::WRITE;
    }

    for page_va in (user_addr..end).step_by(PAGE_SIZE_4K) {
        let va = VirtAddr::from_usize(page_va);
        let page_fault_flags = if vma_writable
            || aspace_pin
                .lock()
                .can_access_range(va, PAGE_SIZE_4K, MappingFlags::READ | MappingFlags::WRITE)
        {
            fault_flags | PageFaultFlags::WRITE
        } else {
            fault_flags
        };
        if !aspace_pin.handle_page_fault(va, page_fault_flags) {
            return Err(StarryError::BadAddress);
        }
    }

    let guard = aspace_pin.lock();
    guard.pin_resident_pages(start, byte_len, req_flags)
}
