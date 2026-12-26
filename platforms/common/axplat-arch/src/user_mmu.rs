use ax_cpu::{PhysAddr, mmu};
use ax_plat::arch::paging::HardwareAddressSpace;

struct OfficialUserMmu;

ax_plat::arch::paging::user_mmu::impl_trait! {
    impl UserMmu for OfficialUserMmu {
        fn offline_root() -> PhysAddr {
            #[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
            {
                mmu::read_kernel_page_table()
            }
            #[cfg(not(any(target_arch = "x86_64", target_arch = "riscv64")))]
            {
                // The separate kernel root remains active with a zero user root.
                PhysAddr::from_usize(0)
            }
        }

        fn read_user_page_table() -> PhysAddr {
            mmu::read_user_page_table()
        }

        unsafe fn install_address_space(
            next: HardwareAddressSpace,
            current_root: PhysAddr,
            same_space: bool,
        ) {
            #[cfg(target_arch = "aarch64")]
            {
                // SAFETY: the caller retains the active-mm lease and IRQ exclusion.
                unsafe { install_aarch64_space(next, current_root, same_space) };
            }
            #[cfg(not(target_arch = "aarch64"))]
            {
                let _ = (current_root, same_space);
                // SAFETY: the caller owns the IRQ-masked root switch and lease.
                unsafe { mmu::install_user_address_space(native_space(next)) };
            }
        }

        unsafe fn install_untagged_root(root: PhysAddr) {
            // SAFETY: the caller retains the mappings through the IRQ-masked transfer.
            unsafe { install_untagged_root(root) };
        }

        unsafe fn enter_lazy_kernel_address_space(has_active_mm: bool) -> bool {
            #[cfg(target_arch = "aarch64")]
            {
                // SAFETY: the caller retains the local active-mm lease, if any.
                unsafe { enter_aarch64_lazy_root(has_active_mm) }
            }
            #[cfg(not(target_arch = "aarch64"))]
            {
                // Kernel execution retains the loaded root on these architectures.
                let _ = has_active_mm;
                false
            }
        }

        fn flush_user_tlb() {
            mmu::flush_tlb(None);
        }
    }
}

fn native_space(next: HardwareAddressSpace) -> mmu::HardwareAddressSpace {
    mmu::HardwareAddressSpace::new(next.root(), next.hardware_tag())
}

unsafe fn install_untagged_root(root: PhysAddr) {
    // SAFETY: the IRQ-masked caller retains the new root and old mappings.
    unsafe { mmu::write_user_page_table(root) };
    // Reloading a non-PCID CR3 invalidates the translations itself.
    #[cfg(not(target_arch = "x86_64"))]
    mmu::flush_tlb(None);
}

#[cfg(target_arch = "aarch64")]
unsafe fn install_aarch64_space(
    next: HardwareAddressSpace,
    current_root: PhysAddr,
    same_space: bool,
) {
    let restore_lazy = same_space
        && current_root.as_usize() == 0
        && next.hardware_tag() != 0
        && u32::from(next.hardware_tag()) < mmu::address_space_tag_capacity();
    if restore_lazy {
        // The same active-mm lease kept this CPU in the shootdown target mask.
        // Its non-global entries under the original tag still belong to that mm.
        ax_cpu::barrier::synchronize_page_table_writes();
        unsafe { mmu::El1::write_user_address_space(native_space(next)) };
        ax_cpu::barrier::instruction_sync();
        return;
    }
    if current_root.as_usize() != 0
        && next.hardware_tag() != 0
        && mmu::El1::read_user_address_space().hardware_tag() == 0
    {
        // A tagged install alone cannot retire entries under the reserved tag.
        mmu::flush_tlb(None);
    }
    unsafe { mmu::install_user_address_space(native_space(next)) };
}

#[cfg(target_arch = "aarch64")]
unsafe fn enter_aarch64_lazy_root(has_active_mm: bool) -> bool {
    let current = mmu::El1::read_user_address_space();
    if has_active_mm {
        if current.root().as_usize() == 0 && current.hardware_tag() == 0 {
            return false;
        }
        if current.hardware_tag() != 0 {
            // Tagged user leaves cannot be used after switching to reserved
            // ASID zero. The active lease remains a shootdown recipient.
            unsafe { mmu::write_user_page_table(PhysAddr::from_usize(0)) };
            ax_cpu::barrier::instruction_sync();
            return true;
        }
    }
    // An untagged root can still have live translations under ASID zero.
    unsafe { install_untagged_root(PhysAddr::from_usize(0)) };
    true
}
