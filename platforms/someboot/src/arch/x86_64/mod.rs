#[macro_use]
mod _macros;

mod addrspace;
pub(crate) mod console;
#[cfg(efi)]
mod efi;
pub(crate) mod entry;
mod head;
pub(crate) mod irq;
mod paging;

pub(crate) const CANONICAL_HALF_BITS: usize = 47;
pub(crate) mod power;
pub(crate) mod relocate;
pub(crate) mod trap;

use core::num::NonZeroU64;

pub(crate) use entry::_secondary_entry;
pub use paging::Entry;
pub(crate) use paging::{LOW_RAM, lapic_address, reserve_fixed_resources, visit_boot_mappings};
pub use relocate::relocate;

use crate::{ArchTrait, DCacheOp, mem::PageTableInfo, power::CpuOnError};

#[cfg(efi)]
pub(crate) const SUPPORTS_UNCACHED_RAM: bool = true;

pub struct Arch;

impl ArchTrait for Arch {
    type P = paging::Generic;
    type Console = console::Console;

    fn _va(paddr: usize) -> *mut u8 {
        // EFI computes its final virtual map before CR3 is replaced.
        // phys_to_virt() selects the live identity mapping during that phase.
        paddr.wrapping_add(addrspace::PHYS_VIRT_OFFSET) as *mut u8
    }

    fn _io(paddr: usize) -> *mut u8 {
        Self::_va(paddr)
    }

    /// Maps one reserved per-CPU byte through the kernel direct map.
    ///
    /// The boot table maps every RAM region at `PHYS_VIRT_OFFSET + PA`, so a
    /// separate fixed per-CPU window would only duplicate an existing mapping
    /// and add a second reverse-conversion rule.
    fn cpu_area_phys_to_virt(paddr: usize) -> *mut u8 {
        paddr.wrapping_add(addrspace::PHYS_VIRT_OFFSET) as *mut u8
    }

    fn cpu_current_hartid() -> usize {
        ax_cpu::capability::CpuId::new()
            .get_feature_info()
            .map(|info| info.initial_local_apic_id() as usize)
            .unwrap_or(0)
    }

    fn jump_to(entry: usize, sp: usize) -> ! {
        // SAFETY: the boot owner supplies the final mapped stack and entry.
        unsafe { ax_cpu::boot::jump_to(entry, sp) }
    }

    fn per_cpu_trap_init(_is_primary: bool) {
        trap::setup();
        trap::init_local();
    }

    fn trap_addr() -> usize {
        trap::trap_addr()
    }

    fn virt_to_phys(vaddr: *const u8) -> usize {
        paging::virt_to_phys(vaddr)
    }

    fn virtual_address_space()
    -> Result<crate::mem::VirtualAddressSpaceLayout, crate::mem::VirtualAddressSpaceError> {
        crate::mem::VirtualAddressSpaceLayout::try_new(
            crate::mem::configured_user_space(1usize << 47),
            addrspace::KERNEL_SPACE_BASE..usize::MAX,
        )
    }

    fn is_mmu_enabled() -> bool {
        unsafe { x86::controlregs::cr0().contains(x86::controlregs::Cr0::CR0_ENABLE_PAGING) }
    }

    fn kernel_page_table() -> PageTableInfo {
        paging::current_table()
    }

    fn set_kernel_page_table(val: PageTableInfo) {
        paging::set_table(val);
    }

    #[cfg(uspace)]
    fn user_page_table() -> PageTableInfo {
        PageTableInfo { asid: 0, addr: 0 }
    }

    #[cfg(uspace)]
    fn set_user_page_table(_val: PageTableInfo) {}

    fn shutdown() -> ! {
        unsafe {
            x86::irq::disable();
            // QEMU ACPI poweroff ports (q35/i440fx).
            x86::io::outw(0x604, 0x2000);
            x86::io::outw(0xb004, 0x2000);
        }

        loop {
            ax_cpu::interrupt::halt();
        }
    }

    fn reset() -> ! {
        unsafe {
            x86::irq::disable();
            x86::io::outb(0x64, 0xfe);
        }

        loop {
            ax_cpu::interrupt::halt();
        }
    }

    fn secondary_entry_fn_address() -> *const () {
        _secondary_entry as *const ()
    }

    unsafe fn kick_secondary_cpu(
        hartid: usize,
        entry: usize,
        arg: usize,
        tsc_hz: NonZeroU64,
    ) -> Result<(), CpuOnError> {
        power::kick_secondary_cpu(hartid, entry, arg, tsc_hz)
    }

    fn systimer_tick() -> usize {
        ax_cpu::timer::read_counter() as usize
    }

    fn dcache_range(_op: DCacheOp, _addr: usize, _size: usize) {
        ax_cpu::barrier::data_fence();
    }

    // The EFI stub has already installed the boot state and exited firmware.
    unsafe fn efi_enter_kernel(_system_table: *const ::core::ffi::c_void) -> bool {
        #[cfg(efi)]
        entry::enter_with_boot_state(crate::source::efi::entry::take_primary_plan());
        #[cfg(not(efi))]
        false
    }
}
