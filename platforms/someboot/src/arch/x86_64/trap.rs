use page_table_generic::PhysAddr;

pub fn setup() {
    // SAFETY: boot paths use the same code selector, masked IRQs and live stacks.
    unsafe { ax_cpu::boot::install_boot_vectors() };
}

pub fn trap_addr() -> usize {
    ax_cpu::boot::current_vector_table()
}

struct BootTrap;
#[trait_ffi::impl_extern_trait]
impl ax_cpu::trap::boot::BootTrapHandler for BootTrap {
    fn handle(exception: &ax_cpu::trap::boot::BootException) {
        if exception.vector == 3 {
            println!("x86_64 breakpoint: {exception:#x?}");
            return;
        }
        crate::entry::fatal_boot_exception(format_args!("x86_64 boot exception: {exception:#x?}"));
    }
}

pub fn init_local() {
    // The BSP and AP entry paths must install the complete CR0 state before
    // reaching this point. Check rather than repairing it late so an alternate
    // or regressed entry path cannot run with write protection or caches off.
    // SAFETY: boot runs at CPL0 before local IRQ enable or task creation.
    unsafe { ax_cpu::boot::assert_kernel_cr0_state() };
    mask_legacy_pic();
    // SAFETY: this CPU has no task-owned xstate and uses NX-capable mappings.
    unsafe {
        ax_cpu::boot::enable_execute_disable();
        ax_cpu::boot::enable_xsave_features();
    }
}

fn mask_legacy_pic() {
    unsafe {
        x86::io::outb(0x21, 0xff);
        x86::io::outb(0xa1, 0xff);
    }
}

pub fn current_cr3() -> PhysAddr {
    ax_cpu::mmu::read_kernel_page_table()
}

pub fn set_cr3(addr: PhysAddr) {
    // SAFETY: the boot mapping owner retains the root and executing mappings.
    unsafe {
        ax_cpu::mmu::write_kernel_page_table(addr);
    }
}
