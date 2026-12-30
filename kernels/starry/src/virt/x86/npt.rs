//! Adapter for MM-authorized 4 KiB grants on AMD 4-level Nested Page Tables.
//! The NPT format and root owner come from `axaddrspace`.

use core::arch::x86_64::__cpuid;

use ax_memory_addr::{PAGE_SIZE_4K as PAGE, PhysAddr, VirtAddr};
use ax_mm::paging::PagingAllocator;
use ax_plat::mem::phys_to_virt;
use axaddrspace::{
    AddrSpaceError, AddrSpaceResult, MappingFlags, NestedPageTableOps, NptPageTableMetadata,
    PageSize,
};
use axvm_types::GuestPhysAddr;
use page_table_generic::PageTable;

use crate::{Errno, StarryError, StarryResult, virt::GuestTable};

const CPUID_EXT_MAX: u32 = 0x8000_0000;
const CPUID_ADDR_SIZES: u32 = 0x8000_0008;
const NPT_FOUR_LEVEL_BITS: u8 = 48;

/// Queries the processor's implemented physical-address width (`32..=52` bits).
pub(super) fn physical_address_bits() -> u8 {
    if __cpuid(CPUID_EXT_MAX).eax >= CPUID_ADDR_SIZES {
        let bits = (__cpuid(CPUID_ADDR_SIZES).eax & 0xff) as u8;
        if (32..=52).contains(&bits) {
            return bits;
        }
    }
    36
}

/// Exclusive upper bound on guest physical addresses representable by 4-level
/// NPT on the current processor (`min(2^MAXPHYADDR, 2^48)`).
pub(super) fn max_guest_physical_end() -> usize {
    let bits = physical_address_bits().min(NPT_FOUR_LEVEL_BITS);
    1usize << u32::from(bits)
}

/// 4-level AMD Nested Page Table implementing [`GuestTable`] for Starry's MM
/// revocation protocol.
pub(super) struct Npt {
    gpa_limit: usize,
    inner: PageTable<NptPageTableMetadata, PagingAllocator>,
}

impl Npt {
    pub(super) fn with_gpa_limit(gpa_limit: usize) -> StarryResult<Self> {
        if gpa_limit == 0 || !gpa_limit.is_multiple_of(PAGE) || gpa_limit > (1usize << 48) {
            return Err(Errno::EINVAL.into());
        }
        let inner = PageTable::new(PagingAllocator).map_err(|_| StarryError::NoMemory)?;
        Ok(Self { gpa_limit, inner })
    }

    fn check_gpa_range(&self, start: GuestPhysAddr, size: usize) -> AddrSpaceResult {
        let base = start.as_usize();
        let end = base
            .checked_add(size)
            .ok_or(AddrSpaceError::AddressOverflow { start: base, size })?;
        if size == 0 || end > self.gpa_limit {
            return Err(AddrSpaceError::OutOfRange {
                start,
                size,
                space_start: GuestPhysAddr::from(0),
                space_end: GuestPhysAddr::from(self.gpa_limit),
            });
        }
        Ok(())
    }
}

// SAFETY:
// 1. `Npt::empty` allocates a fresh, zeroed root page-table frame via
//    `PageTable::new(PagingAllocator)` that remains private until
//    `Stage2Root::prepare` finishes.
// 2. `NptPageTableMetadata` encodes exact R/W/X/U permissions (keeping `USER`
//    set for guest RAM via `axaddrspace::guest_ram_flags`) and sets
//    `STRICT_ADDRESS_WIDTH = true`; `check_gpa_range` rejects any GPA above
//    `min(2^MAXPHYADDR, 2^48)` without silent truncation.
// 3. `PageTable::drop` frees only intermediate page-table frames allocated
//    from `PagingAllocator` and never frees borrowed user RAM frames.
// 4. Only 4 KiB leaves are installed, so unmapping never splits huge leaves,
//    never allocates, never sleeps (`PagingAllocator` uses an IRQ-safe lock),
//    and never calls back into `crate::mm`.
unsafe impl GuestTable for Npt {
    fn empty() -> StarryResult<Self> {
        Self::with_gpa_limit(max_guest_physical_end())
    }
}

fn address(gpa: GuestPhysAddr) -> VirtAddr {
    VirtAddr::from_usize(gpa.as_usize())
}

impl NestedPageTableOps for Npt {
    fn root_paddr(&self) -> PhysAddr {
        self.inner.root_paddr()
    }

    fn levels(&self) -> usize {
        4
    }

    // Guest frames must be borrowed from MM. Only intermediate tables
    // allocate frames, via the page table's own PagingAllocator.
    fn alloc_frame(&self) -> Option<PhysAddr> {
        None
    }

    fn dealloc_frame(&self, _: PhysAddr) {
        unreachable!("NPT never allocates guest RAM")
    }

    fn phys_to_virt(&self, paddr: PhysAddr) -> VirtAddr {
        phys_to_virt(paddr)
    }

    fn map(
        &mut self,
        guest: GuestPhysAddr,
        frame: PhysAddr,
        size: PageSize,
        flags: MappingFlags,
    ) -> AddrSpaceResult {
        if size != PageSize::Size4K {
            return Err(AddrSpaceError::MappingState);
        }
        self.check_gpa_range(guest, PAGE)?;
        self.inner
            .map_page(address(guest), frame, PAGE, flags)
            .map_err(|_| AddrSpaceError::MappingState)
    }

    fn map_linear(
        &mut self,
        guest: GuestPhysAddr,
        frame: PhysAddr,
        len: usize,
        flags: MappingFlags,
        _: bool,
    ) -> AddrSpaceResult {
        self.check_gpa_range(guest, len)?;
        self.inner
            .map_linear_pages(address(guest), frame, len, flags, false)
            .map_err(|_| AddrSpaceError::MappingState)
    }

    fn unmap(
        &mut self,
        guest: GuestPhysAddr,
    ) -> AddrSpaceResult<(PhysAddr, MappingFlags, PageSize)> {
        self.check_gpa_range(guest, PAGE)?;
        let (frame, flags, _) = self
            .inner
            .unmap_page(address(guest))
            .map_err(|_| AddrSpaceError::Unmapped { address: guest })?;
        Ok((frame, flags, PageSize::Size4K))
    }

    fn unmap_region(&mut self, guest: GuestPhysAddr, len: usize) -> AddrSpaceResult {
        self.check_gpa_range(guest, len)?;
        self.inner
            .unmap(address(guest), len)
            .map_err(|_| AddrSpaceError::MappingState)
    }

    fn remap(&mut self, guest: GuestPhysAddr, frame: PhysAddr, flags: MappingFlags) -> bool {
        self.check_gpa_range(guest, PAGE).is_ok()
            && self.inner.remap_page(address(guest), frame, flags).is_ok()
    }

    fn protect_region(&mut self, guest: GuestPhysAddr, len: usize, flags: MappingFlags) -> bool {
        let start = guest.as_usize();
        let Some(end) = start.checked_add(len) else {
            return false;
        };
        self.check_gpa_range(guest, len).is_ok()
            && (start | len).is_multiple_of(PAGE)
            && (start..end).step_by(PAGE).all(|page| {
                self.inner
                    .protect_page(VirtAddr::from_usize(page), flags)
                    .is_ok()
            })
    }

    fn query(&self, guest: GuestPhysAddr) -> AddrSpaceResult<(PhysAddr, MappingFlags, PageSize)> {
        if guest.as_usize() >= self.gpa_limit {
            return Err(AddrSpaceError::Unmapped { address: guest });
        }
        let (frame, flags, _) = self
            .inner
            .query(address(guest))
            .map_err(|_| AddrSpaceError::Unmapped { address: guest })?;
        Ok((frame, flags, PageSize::Size4K))
    }
}

#[cfg(all(test, axtest))]
mod tests {
    use alloc::sync::Arc;

    use ax_mm::paging::MappingFlags as UserFlags;
    use axvm_execution::{Backend, CpuSet, RetirementFailure, VcpuRunResult, VmExit};
    use page_table_generic::PageTableRef;

    use super::*;
    use crate::{
        MmHandle,
        mm::{AddrSpace, MappingOperation},
        sync::Mutex,
        virt::{HostVm, UserRegion},
    };

    #[derive(Default)]
    struct SoftCpu;

    impl Backend for SoftCpu {
        type Error = StarryError;

        fn load(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }

        fn unload(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }

        fn retirement_failed(&mut self, failure: RetirementFailure<Self::Error>) -> ! {
            panic!("unexpected soft CPU retirement failure: {failure:?}")
        }
    }

    #[axtest::axtest]
    fn npt_enforces_user_aliases_gpa_bounds_and_mm_revocation() {
        let mut bounded = Npt::with_gpa_limit(4 * PAGE).unwrap();
        let sample_frame = PhysAddr::from_usize(0x1000);
        let user_ram = MappingFlags::READ | MappingFlags::EXECUTE | MappingFlags::USER;
        bounded
            .map(
                GuestPhysAddr::from(3 * PAGE),
                sample_frame,
                PageSize::Size4K,
                user_ram,
            )
            .unwrap();
        assert!(matches!(
            bounded.map(
                GuestPhysAddr::from(4 * PAGE),
                sample_frame,
                PageSize::Size4K,
                user_ram
            ),
            Err(AddrSpaceError::OutOfRange { .. })
        ));
        assert!(matches!(
            bounded.query(GuestPhysAddr::from(4 * PAGE)),
            Err(AddrSpaceError::Unmapped { .. })
        ));
        drop(bounded);

        let user = VirtAddr::from_usize(0x7300_0000);
        let mut mm = AddrSpace::new_empty(user, PAGE).unwrap();
        mm.map(
            user,
            PAGE,
            UserFlags::USER | UserFlags::READ | UserFlags::WRITE,
            true,
            MappingOperation::new_alloc(user, PAGE, "[npt-alias-ram]"),
        )
        .unwrap();
        let host_frame = mm.secondary_page(user, true).unwrap().physical();
        let handle = MmHandle::from_arc(Arc::new(Mutex::new(mm))).unwrap();
        let pin = handle.pin().unwrap();

        let cpus = Arc::new(CpuSet::new());
        for id in 0..ax_percpu::cpu_num() {
            cpus.mark_enabled(id);
        }
        let vm = HostVm::<Npt>::new(&pin, cpus, 4 * PAGE).unwrap();
        let writable_alias = UserRegion {
            guest: GuestPhysAddr::from(0),
            user,
            len: PAGE,
            writable: true,
        };
        let readonly_alias = UserRegion {
            guest: GuestPhysAddr::from(PAGE),
            user,
            len: PAGE,
            writable: false,
        };
        vm.replace_memory(&pin, &[writable_alias, readonly_alias])
            .unwrap();

        let mut runner = vm.begin_run(&pin).unwrap();
        let mut soft_cpu = SoftCpu;
        let exit = runner
            .run_once(&mut soft_cpu, |_, root, _| {
                // SAFETY: `root` is the live 4-level NPT root retained by
                // `Runner::run_once`'s `SecondaryInterval` until unload.
                let walker = unsafe {
                    PageTableRef::<NptPageTableMetadata, PagingAllocator>::from_paddr(
                        root,
                        PagingAllocator,
                    )
                };
                let (pa_rw, flags_rw, sz_rw) = walker.query(address(writable_alias.guest)).unwrap();
                let (pa_ro, flags_ro, sz_ro) = walker.query(address(readonly_alias.guest)).unwrap();
                assert_eq!(pa_rw, host_frame);
                assert_eq!(pa_ro, host_frame);
                assert_eq!(sz_rw, PAGE);
                assert_eq!(sz_ro, PAGE);
                // AMD64 APM Vol. 2 §15.25.4 checks U/S on every guest access.
                assert_eq!(flags_rw, user_ram | MappingFlags::WRITE);
                assert_eq!(flags_ro, user_ram);
                Ok(VmExit::<()>::Halt)
            })
            .unwrap();
        assert!(matches!(exit, VcpuRunResult::VmExit(VmExit::Halt)));

        let lease = pin
            .lock()
            .secondary_page(user, true)
            .unwrap()
            .mapping_lease();
        {
            let mut mm = pin.lock();
            mm.protect(user, PAGE, UserFlags::USER | UserFlags::READ)
                .unwrap();
            assert!(vm.memory.lock().root().is_err());
            assert!(lease.upgrade().is_some());
        }
        assert!(matches!(
            runner.run_once::<_, ()>(&mut soft_cpu, |_, _, _| unreachable!()),
            Err(e) if e.linux_errno() == Errno::EAGAIN
        ));

        drop(runner);
        drop(vm);
        drop(pin);
        handle.release_user_ref().unwrap().reclaim().unwrap();
        assert_eq!(handle.state(), crate::MmState::Freed);
        assert!(lease.upgrade().is_none());
    }
}
