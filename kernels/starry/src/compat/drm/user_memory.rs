//! Fault-checked copies using the Starry process MM, shared by the ioctl
//! envelope and the legacy handlers that still use DRM usercopy.

use ax_memory_addr::{PAGE_SIZE_4K, VirtAddr};
use ax_mm::paging::MappingFlags;
use ax_plat::arch::trap::PageFaultFlags;

use crate::{
    compat::drm::runtime::config::EFAULT,
    mm::{MmPin, MmState},
    task::UserTaskRef,
};

/// Sequential user output. Each successful write is visible even if a
/// subsequent field faults. A single process MM is pinned for the array.
pub(super) struct Output {
    mm: MmPin,
    cursor: usize,
}

impl Output {
    pub(super) fn new(current: &UserTaskRef, address: u64) -> Result<Self, i32> {
        let mm = current
            .as_thread()
            .proc_data
            .pin_aspace()
            .map_err(|_| -EFAULT)?;
        Ok(Self {
            mm,
            cursor: address as usize,
        })
    }

    pub(super) fn push<T: bytemuck::Pod>(&mut self, value: &T) -> Result<(), i32> {
        let end = self.cursor.checked_add(size_of::<T>()).ok_or(-EFAULT)?;
        if !write(&self.mm, self.cursor, bytemuck::bytes_of(value)) {
            return Err(-EFAULT);
        }
        self.cursor = end;
        Ok(())
    }
}

pub(crate) fn read(mm: &MmPin, addr: usize, dst: &mut [u8]) -> bool {
    if dst.is_empty() {
        return true;
    }
    if !prepare_range(
        mm,
        addr,
        dst.len(),
        MappingFlags::READ,
        PageFaultFlags::READ,
    ) {
        return false;
    }
    let mm = mm.lock();
    let address = VirtAddr::from(addr);
    // Faulting may have dropped and reacquired the address-space lock.
    // Recheck current policy and copy under one guard so concurrent
    // mprotect cannot revoke access between validation and usercopy.
    mm.can_access_range(address, dst.len(), MappingFlags::READ) && mm.read(address, dst).is_ok()
}

pub(crate) fn write(mm: &MmPin, addr: usize, src: &[u8]) -> bool {
    if src.is_empty() {
        return true;
    }
    if !prepare_range(
        mm,
        addr,
        src.len(),
        MappingFlags::WRITE,
        PageFaultFlags::WRITE,
    ) {
        return false;
    }
    let mut mm = mm.lock();
    let address = VirtAddr::from(addr);
    // Keep the WRITE check, any COW performed by `write`, and the actual
    // copy under the same address-space guard.
    mm.can_access_range(address, src.len(), MappingFlags::WRITE) && mm.write(address, src).is_ok()
}

fn prepare_range(
    mm: &MmPin,
    addr: usize,
    size: usize,
    access: MappingFlags,
    fault_access: PageFaultFlags,
) -> bool {
    debug_assert!(size != 0);
    if mm.state() != MmState::Live {
        return false;
    }
    {
        let aspace = mm.lock();
        let address = VirtAddr::from(addr);
        if !aspace.contains_range(address, size) || !aspace.can_access_range(address, size, access)
        {
            return false;
        }
    }
    let Some(end) = addr.checked_add(size) else {
        return false;
    };
    let first = addr & !(PAGE_SIZE_4K - 1);
    let last = (end - 1) & !(PAGE_SIZE_4K - 1);
    let fault_flags = PageFaultFlags::USER | fault_access;
    let mut page = first;
    loop {
        if !mm.handle_page_fault(VirtAddr::from(page), fault_flags) {
            return false;
        }
        if page == last {
            return true;
        }
        let Some(next) = page.checked_add(PAGE_SIZE_4K) else {
            return false;
        };
        page = next;
    }
}
