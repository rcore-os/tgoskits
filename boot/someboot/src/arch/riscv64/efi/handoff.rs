//! RISC-V hardware transitions around the last physical EFI call.

pub(crate) fn take_over_traps() {
    ax_cpu::interrupt::disable_irqs();
    // The physical vector resolves its address PC-relatively on the kernel stack.
    super::super::trap::setup();
}

pub(crate) fn retire_boot_page_tables() {
    // SAFETY: the EFI entry retained identity mappings for all current code,
    // stack and boot data, with local IRQs masked. Boot Services and the last
    // physical Runtime Services call have completed. Bare mode needs no root;
    // retiring firmware translations now lets the allocator reuse those pages.
    unsafe {
        ax_cpu::mmu::install_page_table(
            ax_cpu::mmu::SatpMode::Bare,
            ax_cpu::mmu::HardwareAddressSpace::new(0usize.into(), 0),
        );
    }
}
