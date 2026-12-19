//! Sparse, private EPT pages. Userspace addresses are only used by uaccess
//! while the guest is stopped. No host physical address comes from userspace.

use alloc::collections::BTreeMap;
use core::ptr::NonNull;

use ax_alloc::GlobalPage;
use ax_cpu::{
    PhysAddr,
    paging::{EptEntry, EptFlags, EptMemoryType, PageTableEntry},
    virtualization::{ControlMemory, StateMemory},
};
use ax_hal::mem::virt_to_phys;

use super::abi::Region;
use crate::{
    Errno, StarryError, StarryResult,
    mm::{check_access, vm_read_slice, vm_write_slice},
    task::UserTaskRef,
};

pub(super) const PAGE: usize = 4096;
pub(super) const SLOTS: usize = 32;
const MAX_RAM: u64 = 256 << 20;

pub(super) struct Pages(GlobalPage);

impl Pages {
    pub fn new(count: usize) -> StarryResult<Self> {
        let mut pages = GlobalPage::alloc_contiguous(count, PAGE)?;
        pages.zero();
        Ok(Self(pages))
    }

    fn set(&mut self, index: usize, entry: EptEntry) {
        let ptr = self.0.as_slice_mut().as_mut_ptr();
        // SAFETY: all indices are nine-bit EPT indices into a private,
        // page-aligned table. No vCPU is bound during table edits.
        unsafe { ptr.cast::<EptEntry>().add(index & 511).write(entry) };
    }
}

// SAFETY: the page allocator returns nonempty, aligned, contiguous, zeroed
// storage in the permanent WB mapping. The unique owner releases it on drop.
unsafe impl StateMemory for Pages {
    fn virtual_address(&self) -> NonNull<u8> {
        NonNull::new(self.0.as_ptr().cast_mut()).expect("allocated direct-map page")
    }

    fn byte_len(&self) -> usize {
        self.0.size()
    }
}

// SAFETY: GlobalPage owns the entire contiguous range. The direct mapping
// stays valid through unbind and the VMXON lease is retired after VMXOFF.
unsafe impl ControlMemory for Pages {
    fn physical_address(&self) -> PhysAddr {
        self.0.start_paddr(virt_to_phys)
    }
}

struct RamPage {
    page: Pages,
    user: usize,
    dirty: bool,
}

impl RamPage {
    fn load(&mut self, task: &UserTaskRef) -> StarryResult {
        let bytes = self.page.0.as_slice_mut();
        // SAFETY: the entire destination is initialized u8 storage and
        // exclusively held until the copy finishes. Partial copies retain
        // initialized bytes and are never exposed to a running guest.
        let dst =
            unsafe { core::slice::from_raw_parts_mut(bytes.as_mut_ptr().cast(), bytes.len()) };
        vm_read_slice(task, self.user as *const u8, dst)?;
        Ok(())
    }
}

pub(super) struct Memory {
    slots: [Option<Region>; SLOTS],
    tss: Option<usize>,
    root: Pages,
    tables: BTreeMap<(usize, usize), Pages>,
    ram: BTreeMap<usize, RamPage>,
}

impl Memory {
    pub fn new() -> StarryResult<Self> {
        Ok(Self {
            slots: [None; SLOTS],
            tss: None,
            root: Pages::new(1)?,
            tables: BTreeMap::new(),
            ram: BTreeMap::new(),
        })
    }

    pub fn root(&self) -> PhysAddr {
        self.root.physical_address()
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

    pub fn update(&mut self, slot: Region) -> StarryResult {
        let id = slot.slot as usize;
        if id >= SLOTS
            || slot.flags & !2 != 0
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
                && (old.len != slot.len || old.user != slot.user || old.flags != slot.flags)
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
        // No mappings are live between runs. Retire the old EPT atomically
        // with the slot change. ax-cpu executes INVEPT on every entry.
        self.root.0.zero();
        self.tables.clear();
        self.ram.clear();
        self.slots[id] = (slot.len != 0).then_some(slot);
        Ok(())
    }

    fn leaf(&mut self, gpa: usize) -> StarryResult<&mut Pages> {
        for shift in [39, 30, 21] {
            let index = gpa >> shift;
            if self.tables.contains_key(&(shift, index)) {
                continue;
            }
            let page = Pages::new(1)?;
            let parent = if shift == 39 {
                &mut self.root
            } else {
                self.tables
                    .get_mut(&(shift + 9, index >> 9))
                    .ok_or(StarryError::BadState)?
            };
            parent.set(index, EptEntry::new_table(page.physical_address()));
            self.tables.insert((shift, index), page);
        }
        self.tables
            .get_mut(&(21, gpa >> 21))
            .ok_or(StarryError::BadState)
    }

    pub fn fault(&mut self, task: &UserTaskRef, gpa: usize, write: bool) -> StarryResult {
        let base = gpa & !(PAGE - 1);
        let slot = self
            .slots
            .iter()
            .flatten()
            .find(|s| (s.guest..s.guest + s.len).contains(&(base as u64)))
            .ok_or(Errno::EFAULT)?;
        if write && slot.flags & 2 != 0 {
            return Err(Errno::EFAULT.into());
        }
        let user = slot.user as usize + (base - slot.guest as usize);
        let page = match self.ram.entry(base) {
            alloc::collections::btree_map::Entry::Vacant(entry) => {
                let mut page = RamPage {
                    page: Pages::new(1)?,
                    user,
                    dirty: false,
                };
                page.load(task)?;
                entry.insert(page)
            }
            alloc::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
        };
        page.dirty |= write;
        let mut flags = EptFlags::READ | EptFlags::EXECUTE;
        flags.set(EptFlags::WRITE, page.dirty);
        let entry = EptEntry::new_page(
            page.page.physical_address(),
            flags.with_memory_type(EptMemoryType::WriteBack),
            false,
        );
        self.leaf(base)?.set(base >> 12, entry);
        Ok(())
    }

    pub fn flush(&mut self, task: &UserTaskRef) -> StarryResult {
        // Invalidate leaves so the next KVM_RUN imports the VMM's current
        // contents, including edits after registration and after I/O exits.
        for ((shift, _), table) in &mut self.tables {
            if *shift == 21 {
                table.0.zero();
            }
        }
        let pages = core::mem::take(&mut self.ram);
        for page in pages.into_values().filter(|p| p.dirty) {
            vm_write_slice(task, page.user as *mut u8, page.page.0.as_slice())?;
        }
        Ok(())
    }
}

#[cfg(all(test, axtest))]
mod tests {
    use super::{Memory, PAGE, Region};
    use crate::{Errno, config::USER_SPACE_BASE};

    #[axtest::axtest]
    fn rejected_slot_move_keeps_its_guest_range_until_deleted() {
        let mut memory = Memory::new().unwrap();
        let first = Region {
            slot: 0,
            flags: 0,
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
        assert_eq!(
            memory.update(left).unwrap_err().linux_errno(),
            Errno::EEXIST
        );
        assert_eq!(
            memory.update(right).unwrap_err().linux_errno(),
            Errno::EEXIST
        );

        memory.update(Region { len: 0, ..second }).unwrap();
        memory.update(right).unwrap();
        memory.update(left).unwrap();
    }
}
