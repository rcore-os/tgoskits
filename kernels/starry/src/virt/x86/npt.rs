//! AMD 4-level NPT adapter for MM-authorized 4 KiB grants.
//! The NPT format and root owner come from `axaddrspace`.

use core::arch::x86_64::__cpuid;

use axaddrspace::NptPageTableMetadata;

use super::nested::{FOUR_LEVEL_GPA_LIMIT, NestedPageTable};
use crate::{StarryResult, virt::GuestTable};

const CPUID_EXT_MAX: u32 = 0x8000_0000;
const CPUID_ADDR_SIZES: u32 = 0x8000_0008;
const NPT_FOUR_LEVEL_BITS: u8 = 48;

/// Decodes the effective 4-level NPT guest physical-address width (`32..=48`
/// bits) from `CPUID.8000_0000H:EAX` and `CPUID.8000_0008H:EAX`.
///
/// Per AMD64 APM Vol. 3 Appendix E.4.7, `EAX[7:0]` reports `PhysAddrSize` and
/// `EAX[23:16]` reports `GuestPhysAddrSize` for Nested Paging (`0` falls back
/// to `PhysAddrSize`).
const fn decode_npt_gpa_bits(ext_max_eax: u32, addr_sizes_eax: u32) -> u8 {
    if ext_max_eax < CPUID_ADDR_SIZES {
        return 36;
    }
    let phys = (addr_sizes_eax & 0xff) as u8;
    let phys_bits = if phys >= 32 && phys <= 52 { phys } else { 36 };
    let guest_phys = ((addr_sizes_eax >> 16) & 0xff) as u8;
    let guest_bits = if guest_phys >= 32 && guest_phys <= 52 {
        guest_phys
    } else {
        phys_bits
    };
    if guest_bits < NPT_FOUR_LEVEL_BITS {
        guest_bits
    } else {
        NPT_FOUR_LEVEL_BITS
    }
}

/// Exclusive upper bound on guest physical addresses representable by 4-level
/// NPT on the current processor (`min(2^GuestPhysAddrSize, 2^48)`).
pub(super) fn max_guest_physical_end() -> usize {
    let ext_max_eax = __cpuid(CPUID_EXT_MAX).eax;
    let addr_sizes_eax = if ext_max_eax >= CPUID_ADDR_SIZES {
        __cpuid(CPUID_ADDR_SIZES).eax
    } else {
        0
    };
    let bits = decode_npt_gpa_bits(ext_max_eax, addr_sizes_eax);
    (1usize << u32::from(bits)).min(FOUR_LEVEL_GPA_LIMIT)
}

pub(super) type Npt = NestedPageTable<NptPageTableMetadata>;

// SAFETY:
// 1. `Npt::empty` allocates a fresh, zeroed root page-table frame via
//    `PageTable::new(PagingAllocator)` that remains private and inactive
//    until `Stage2Root::prepare` finishes.
// 2. `NptPageTableMetadata` encodes exact R/W/X/U permissions (keeping `USER`
//    set for guest RAM via `axaddrspace::guest_ram_flags`) and sets
//    `STRICT_ADDRESS_WIDTH = true`; `NestedPageTable` rejects any GPA at or
//    above `min(2^GuestPhysAddrSize, 2^48)` (falling back to `PhysAddrSize`
//    when `GuestPhysAddrSize == 0`) without silent truncation.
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

#[cfg(all(test, axtest))]
mod tests {
    use alloc::sync::Arc;

    use ax_memory_addr::{PAGE_SIZE_4K as PAGE, PhysAddr, VirtAddr};
    use ax_mm::paging::{MappingFlags as UserFlags, PagingAllocator};
    use axaddrspace::{
        AddrSpaceError, EptPageTableMetadata, MappingFlags, NestedPageTableOps,
        NptPageTableMetadata, PageSize, guest_ram_flags,
    };
    use axvm_execution::{Backend, CpuSet, RetirementFailure, VcpuRunResult, VmExit};
    use axvm_types::GuestPhysAddr;
    use page_table_generic::{PageTableEntry, PageTableRef, TableMeta};

    use super::*;
    use crate::{
        Errno, MmHandle, StarryError,
        mm::{AddrSpace, MappingOperation},
        sync::Mutex,
        virt::{
            HostVm, UserRegion,
            x86::{ept::Ept, nested::address},
        },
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

    fn verify_common_nested_table_contracts<M>(expected_ro: MappingFlags)
    where
        M: TableMeta,
        M::P: PageTableEntry<PteConfig = MappingFlags>,
    {
        for bad_limit in [0, PAGE + 1, FOUR_LEVEL_GPA_LIMIT + PAGE] {
            assert!(matches!(
                NestedPageTable::<M>::with_gpa_limit(bad_limit),
                Err(e) if e.linux_errno() == Errno::EINVAL
            ));
        }

        let mut bounded = NestedPageTable::<M>::with_gpa_limit(4 * PAGE).unwrap();
        let sample_frame = PhysAddr::from_usize(0x1000);
        let alt_frame = PhysAddr::from_usize(0x5000);
        let ro_input = guest_ram_flags(false);
        let rw_input = guest_ram_flags(true);
        let expected_rw = expected_ro | MappingFlags::WRITE;

        assert!(matches!(
            bounded.map(
                GuestPhysAddr::from(0),
                sample_frame,
                PageSize::Size2M,
                ro_input
            ),
            Err(AddrSpaceError::MappingState)
        ));

        bounded
            .map(
                GuestPhysAddr::from(3 * PAGE),
                sample_frame,
                PageSize::Size4K,
                ro_input,
            )
            .unwrap();
        assert_eq!(
            bounded
                .query(GuestPhysAddr::from(3 * PAGE + 0x123))
                .unwrap(),
            (sample_frame + 0x123, expected_ro, PageSize::Size4K)
        );
        assert!(matches!(
            bounded.map(
                GuestPhysAddr::from(4 * PAGE),
                sample_frame,
                PageSize::Size4K,
                ro_input
            ),
            Err(AddrSpaceError::OutOfRange { .. })
        ));
        assert!(matches!(
            bounded.map_linear(
                GuestPhysAddr::from(usize::MAX - PAGE + 1),
                sample_frame,
                2 * PAGE,
                ro_input,
                false
            ),
            Err(AddrSpaceError::AddressOverflow { .. })
        ));
        assert!(matches!(
            bounded.query(GuestPhysAddr::from(0)),
            Err(AddrSpaceError::Unmapped { .. })
        ));
        assert!(matches!(
            bounded.query(GuestPhysAddr::from(4 * PAGE)),
            Err(AddrSpaceError::Unmapped { .. })
        ));

        // `map_linear` ignores `allow_huge = true` and installs 4 KiB leaves.
        bounded
            .map_linear(
                GuestPhysAddr::from(0),
                sample_frame,
                2 * PAGE,
                rw_input,
                true,
            )
            .unwrap();
        assert_eq!(
            bounded.query(GuestPhysAddr::from(0)).unwrap(),
            (sample_frame, expected_rw, PageSize::Size4K)
        );
        assert_eq!(
            bounded.query(GuestPhysAddr::from(PAGE)).unwrap(),
            (sample_frame + PAGE, expected_rw, PageSize::Size4K)
        );

        assert!(!bounded.protect_region(GuestPhysAddr::from(1), PAGE, ro_input));
        assert!(!bounded.protect_region(GuestPhysAddr::from(3 * PAGE), 2 * PAGE, ro_input));
        assert!(!bounded.protect_region(
            GuestPhysAddr::from(usize::MAX - PAGE + 1),
            2 * PAGE,
            ro_input
        ));
        assert_eq!(
            bounded.query(GuestPhysAddr::from(3 * PAGE)).unwrap().1,
            expected_ro
        );
        assert!(bounded.protect_region(GuestPhysAddr::from(0), 2 * PAGE, ro_input));
        assert_eq!(
            bounded.query(GuestPhysAddr::from(0)).unwrap().1,
            expected_ro
        );
        assert_eq!(
            bounded.query(GuestPhysAddr::from(PAGE)).unwrap().1,
            expected_ro
        );

        assert!(!bounded.remap(GuestPhysAddr::from(4 * PAGE), alt_frame, rw_input));
        assert!(bounded.remap(GuestPhysAddr::from(PAGE), alt_frame, rw_input));
        assert_eq!(
            bounded.query(GuestPhysAddr::from(PAGE)).unwrap(),
            (alt_frame, expected_rw, PageSize::Size4K)
        );

        assert_eq!(
            bounded.unmap(GuestPhysAddr::from(3 * PAGE)).unwrap(),
            (sample_frame, expected_ro, PageSize::Size4K)
        );
        assert!(matches!(
            bounded.query(GuestPhysAddr::from(3 * PAGE)),
            Err(AddrSpaceError::Unmapped { .. })
        ));
        bounded
            .unmap_region(GuestPhysAddr::from(0), 2 * PAGE)
            .unwrap();
        assert!(matches!(
            bounded.query(GuestPhysAddr::from(0)),
            Err(AddrSpaceError::Unmapped { .. })
        ));
        assert!(matches!(
            bounded.query(GuestPhysAddr::from(PAGE)),
            Err(AddrSpaceError::Unmapped { .. })
        ));
    }

    fn verify_host_vm_aliases_and_mm_revocation<T, M>(expected_ro: MappingFlags)
    where
        T: GuestTable,
        M: TableMeta,
        M::P: PageTableEntry<PteConfig = MappingFlags>,
    {
        let user = VirtAddr::from_usize(0x7300_0000);
        let mut mm = AddrSpace::new_empty(user, PAGE).unwrap();
        mm.map(
            user,
            PAGE,
            UserFlags::USER | UserFlags::READ | UserFlags::WRITE,
            true,
            MappingOperation::new_alloc(user, PAGE, "[nested-alias-ram]"),
        )
        .unwrap();
        let host_frame = mm.secondary_page(user, true).unwrap().physical();
        let handle = MmHandle::from_arc(Arc::new(Mutex::new(mm))).unwrap();
        let pin = handle.pin().unwrap();

        let cpus = Arc::new(CpuSet::new());
        for id in 0..ax_percpu::cpu_num() {
            cpus.mark_enabled(id);
        }
        let vm = HostVm::<T>::new(&pin, cpus, 4 * PAGE).unwrap();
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
                // SAFETY: `root` is the live 4-level stage-2 root retained by
                // `Runner::run_once`'s `SecondaryInterval` until unload.
                let walker = unsafe {
                    PageTableRef::<M, PagingAllocator>::from_paddr(root, PagingAllocator)
                };
                let (pa_rw, flags_rw, sz_rw) = walker.query(address(writable_alias.guest)).unwrap();
                let (pa_ro, flags_ro, sz_ro) = walker.query(address(readonly_alias.guest)).unwrap();
                assert_eq!(pa_rw, host_frame);
                assert_eq!(pa_ro, host_frame);
                assert_eq!(sz_rw, PAGE);
                assert_eq!(sz_ro, PAGE);
                assert_eq!(flags_rw, expected_ro | MappingFlags::WRITE);
                assert_eq!(flags_ro, expected_ro);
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

    #[axtest::axtest]
    fn npt_enforces_user_aliases_gpa_bounds_and_mm_revocation() {
        assert_eq!(decode_npt_gpa_bits(CPUID_ADDR_SIZES - 1, 0x0000_3030), 36);
        assert_eq!(decode_npt_gpa_bits(CPUID_ADDR_SIZES, 0x0000_3028), 40);
        assert_eq!(decode_npt_gpa_bits(CPUID_ADDR_SIZES, 0x0028_3030), 40);
        assert_eq!(decode_npt_gpa_bits(CPUID_ADDR_SIZES, 0x0030_3028), 48);
        assert_eq!(decode_npt_gpa_bits(CPUID_ADDR_SIZES, 0x0034_3934), 48);

        let ept_ro = MappingFlags::READ | MappingFlags::EXECUTE;
        // AMD64 APM Vol. 2 §15.25.4 checks U/S on every guest access.
        let npt_ro = ept_ro | MappingFlags::USER;

        verify_common_nested_table_contracts::<EptPageTableMetadata>(ept_ro);
        verify_common_nested_table_contracts::<NptPageTableMetadata>(npt_ro);

        verify_host_vm_aliases_and_mm_revocation::<Ept, EptPageTableMetadata>(ept_ro);
        verify_host_vm_aliases_and_mm_revocation::<Npt, NptPageTableMetadata>(npt_ro);
    }
}
