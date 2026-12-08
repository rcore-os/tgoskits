use super::context::TrapFrame;

const _: () = {
    assert!(size_of::<TrapFrame>() == 36 * 4);
    assert!(core::mem::offset_of!(TrapFrame, mepc) == 32 * 4);
};
core::arch::global_asm!(include_str!("trap.S"));

/// Installs the non-vectored machine trap entry. Board code configures each
/// CLIC source for non-vectored delivery before unmasking it.
pub fn init_clic_trap() {
    unsafe extern "C" {
        fn ax_rv32_trap_vector();
    }
    // SAFETY: The permanent, aligned vector saves the complete integer ABI
    // on the current kernel stack. ROM handoff and scheduling both retain
    // a valid stack, and the board boots a machine-mode kernel only.
    unsafe {
        core::arch::asm!("csrw mtvec, {}", in(reg) (ax_rv32_trap_vector as *const () as usize | 3), options(nostack))
    };
}
