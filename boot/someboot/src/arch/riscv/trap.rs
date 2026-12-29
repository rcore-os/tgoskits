use crate::{SystimerArch, arch::Arch};

pub fn setup() {
    // SAFETY: someboot owns the supervisor stack and boot trap policy with IRQs masked.
    unsafe { ax_cpu::boot::install_boot_vector() };
}

pub fn trap_addr() -> usize {
    ax_cpu::boot::boot_vector()
}

const BOOT_TIMER_INTERRUPT_SYNDROME: u64 = (1u64 << (usize::BITS - 1)) | 5;

struct BootTrap;
#[trait_ffi::impl_extern_trait]
impl ax_cpu::trap::boot::BootTrapHandler for BootTrap {
    fn handle(exception: &ax_cpu::trap::boot::BootException) {
        if exception.syndrome == BOOT_TIMER_INTERRUPT_SYNDROME {
            Arch::systimer_ack();
            return;
        }
        crate::entry::fatal_boot_exception(format_args!(
            "Unhandled RISC-V boot trap: {exception:?}"
        ));
    }
}
