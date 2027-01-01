//! A slot is a policy for a range of GPAs. The MM, not the slot, owns the
//! translation and decides when a user frame may be accessed again.
#![forbid(unsafe_code)]

use alloc::vec::Vec;

use ax_memory_addr::{PAGE_SIZE_4K as PAGE, VirtAddr};
use kvm_uapi::{KVM_MEM_READONLY, KvmUserspaceMemoryRegion as Region};

use crate::{
    Errno, StarryError, StarryResult,
    mm::{MmPin, check_access},
    virt::{GuestPhysAddr, UserRegion, x86::Machine},
};

pub(super) const SLOTS: usize = 32;
const MAX_WRITABLE_BYTES: u64 = 256 << 20;
// Bound extra pinned host memory while allowing firmware images from the
// 256 KiB SeaBIOS ROM through 4 MiB.
const MAX_READONLY_BYTES: u64 = 4 << 20;
const TSS_BYTES: u64 = 3 * PAGE as u64;

#[derive(Default)]
pub(super) struct Slots {
    entries: [Option<Region>; SLOTS],
    tss: Option<u64>,
}

impl Slots {
    pub(super) fn reserve_tss(&mut self, address: usize) -> StarryResult {
        let start = address as u64;
        if start > (1u64 << 32) - TSS_BYTES || !address.is_multiple_of(PAGE) {
            return Err(Errno::EINVAL.into());
        }
        if self
            .entries
            .iter()
            .flatten()
            .any(|r| overlaps(r, start, TSS_BYTES))
        {
            return Err(Errno::EEXIST.into());
        }
        self.tss = Some(start);
        Ok(())
    }

    pub(super) fn update(
        &mut self,
        machine: &Machine,
        pin: &MmPin,
        region: Region,
    ) -> StarryResult {
        let next = self.next_entries(region)?;
        // No writer or fault resolver can see the new slot before the
        // corresponding root has been accepted. The MM never takes this lock.
        Self::publish(&next, machine, pin)?;
        self.entries = next;
        Ok(())
    }

    fn next_entries(&self, region: Region) -> StarryResult<[Option<Region>; SLOTS]> {
        let mut next = self.entries;
        let slot = next.get_mut(region.slot as usize).ok_or(Errno::EINVAL)?;
        if region.flags & !KVM_MEM_READONLY != 0
            || !(region.guest_phys_addr | region.memory_size | region.userspace_addr)
                .is_multiple_of(PAGE as u64)
            || (region.userspace_addr != 0 || region.memory_size != 0)
                && check_access(region.userspace_addr as usize, region.memory_size as usize)
                    .is_err()
        {
            return Err(Errno::EINVAL.into());
        }
        if region.memory_size == 0 {
            slot.take().ok_or(Errno::EINVAL)?;
        } else {
            let guest = region.guest_phys_addr;
            let size = region.memory_size;
            if guest.checked_add(size).is_none_or(|end| end > 1 << 48)
                || slot.is_some_and(|old| {
                    old.userspace_addr != region.userspace_addr
                        || old.memory_size != size
                        || old.flags != region.flags
                })
            {
                return Err(Errno::EINVAL.into());
            }
            if self
                .tss
                .is_some_and(|addr| overlaps(&region, addr, TSS_BYTES))
            {
                return Err(Errno::EEXIST.into());
            }
            *slot = Some(region);
        }
        validate_region_budget(&next)?;
        Ok(next)
    }

    fn publish(entries: &[Option<Region>; SLOTS], machine: &Machine, pin: &MmPin) -> StarryResult {
        validate_region_budget(entries)?;
        let mut regions = Vec::new();
        regions
            .try_reserve_exact(SLOTS)
            .map_err(|_| Errno::ENOMEM)?;
        for region in entries.iter().flatten() {
            regions.push(UserRegion {
                guest: GuestPhysAddr::from(region.guest_phys_addr as usize),
                user: VirtAddr::from_usize(region.userspace_addr as usize),
                len: region.memory_size as usize,
                writable: region.flags & KVM_MEM_READONLY == 0,
            });
        }
        machine.update(pin, &regions)
    }

    pub(super) fn restore(&self, machine: &Machine, pin: &MmPin) -> StarryResult {
        if self.entries.iter().all(Option::is_none) {
            return Err(Errno::EFAULT.into());
        }
        Self::publish(&self.entries, machine, pin)
    }

    pub(super) fn lookup(&self, gpa: u64) -> Option<(usize, bool)> {
        let region = self
            .entries
            .iter()
            .flatten()
            .find(|r| overlaps(r, gpa, 1))?;
        Some((
            (region.userspace_addr + (gpa - region.guest_phys_addr)) as usize,
            region.flags & KVM_MEM_READONLY == 0,
        ))
    }
}

fn validate_region_budget(entries: &[Option<Region>]) -> StarryResult {
    let mut writable = MAX_WRITABLE_BYTES;
    let mut readonly = MAX_READONLY_BYTES;
    for region in entries.iter().flatten() {
        let budget = if region.flags & KVM_MEM_READONLY == 0 {
            &mut writable
        } else {
            &mut readonly
        };
        *budget = budget
            .checked_sub(region.memory_size)
            .ok_or(StarryError::NoMemory)?;
    }
    Ok(())
}

// Both ranges were checked before publication. Avoid computing the end of
// the queried byte so that even a malformed hardware address cannot wrap.
fn overlaps(region: &Region, start: u64, len: u64) -> bool {
    start < region.guest_phys_addr + region.memory_size
        && region.guest_phys_addr.saturating_sub(start) < len
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::{Errno, KVM_MEM_READONLY, PAGE, Region, Slots, StarryError};

    fn region(slot: u32, memory_size: u64, flags: u32) -> Region {
        let guest_phys_addr = u64::from(slot) << 28;
        Region {
            slot,
            flags,
            memory_size,
            guest_phys_addr,
            userspace_addr: 0x4000_0000 + guest_phys_addr,
        }
    }

    fn assert_over_budget(slots: &Slots, region: Region) {
        let before = slots.entries;
        assert!(matches!(
            slots.next_entries(region),
            Err(StarryError::NoMemory)
        ));
        for (current, previous) in slots.entries.iter().zip(&before) {
            assert_eq!(
                current.as_ref().map(bytemuck::bytes_of),
                previous.as_ref().map(bytemuck::bytes_of),
            );
        }
    }

    #[test]
    fn accepts_full_writable_ram_with_readonly_rom() {
        let mut slots = Slots::default();
        slots.entries = slots.next_entries(region(0, 256 << 20, 0)).unwrap();
        let rom = Region {
            guest_phys_addr: 0xfffc_0000,
            ..region(1, 256 << 10, KVM_MEM_READONLY)
        };
        slots
            .next_entries(rom)
            .expect("RAM and ROM fit their budgets");
    }

    #[test]
    fn rejects_writable_slots_over_budget() {
        let mut slots = Slots::default();
        slots.entries = slots.next_entries(region(0, 256 << 20, 0)).unwrap();
        assert_over_budget(&slots, region(1, PAGE as u64, 0));
    }

    #[test]
    fn rejects_readonly_slots_over_budget() {
        let mut slots = Slots::default();
        slots.entries = slots
            .next_entries(region(0, 4 << 20, KVM_MEM_READONLY))
            .unwrap();
        assert_over_budget(&slots, region(1, PAGE as u64, KVM_MEM_READONLY));
    }

    #[test]
    fn replacement_and_deletion_charge_only_the_candidate_slots() {
        let ram = region(0, 256 << 20, 0);
        let rom = Region {
            guest_phys_addr: 0xfffc_0000,
            ..region(1, 256 << 10, KVM_MEM_READONLY)
        };
        let delete = Region {
            slot: 1,
            ..Region::default()
        };
        let writable = Region { flags: 0, ..rom };
        let mut slots = Slots::default();
        slots.entries = slots.next_entries(ram).unwrap();
        slots.entries = slots.next_entries(rom).unwrap();

        let moved = Region {
            guest_phys_addr: 0xfff8_0000,
            ..rom
        };
        let next = slots.next_entries(moved).unwrap();
        assert_eq!(next[1].unwrap().guest_phys_addr, moved.guest_phys_addr);
        assert_eq!(
            slots.entries[1].unwrap().guest_phys_addr,
            rom.guest_phys_addr
        );

        assert_eq!(
            slots.next_entries(writable).err().unwrap().linux_errno(),
            Errno::EINVAL
        );
        slots.entries = slots.next_entries(delete).unwrap();
        assert!(slots.entries[1].is_none());
        assert_over_budget(&slots, writable);

        slots.entries = slots.next_entries(Region::default()).unwrap();
        slots.entries = slots.next_entries(writable).unwrap();
        assert_eq!(
            slots.next_entries(rom).err().unwrap().linux_errno(),
            Errno::EINVAL
        );
        slots.entries = slots.next_entries(delete).unwrap();
        slots.next_entries(rom).unwrap();
    }
}
