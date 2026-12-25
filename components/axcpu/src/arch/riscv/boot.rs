//! Helper functions to initialize the CPU states on systems bootstrapping.

#[cfg(target_arch = "riscv32")]
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Per-input control stride inside the CLIC S-mode window.
#[cfg(target_arch = "riscv32")]
const CLIC_INPUT_STRIDE: usize = 4;
/// Inputs described by one mapped window.
#[cfg(target_arch = "riscv32")]
const CLIC_INPUTS: usize = 0x1000 / CLIC_INPUT_STRIDE;
/// Byte offset of the enable register inside one input's control word.
#[cfg(target_arch = "riscv32")]
const CLIC_INPUT_IE: usize = 1;

/// CLIC input that carries the S-mode software interrupt.
pub const CLIC_SOFT_INPUT: usize = 1;
/// CLIC input that carries the S-mode timer interrupt.
pub const CLIC_TIMER_INPUT: usize = 5;

#[cfg(target_arch = "riscv32")]
static CLIC_TRAP_MODE: AtomicBool = AtomicBool::new(false);
#[cfg(target_arch = "riscv32")]
static CLIC_ONLY: AtomicBool = AtomicBool::new(false);
#[cfg(target_arch = "riscv32")]
static CLIC_BASE: AtomicUsize = AtomicUsize::new(0);
/// Last requested timer-input enable, valid before the window is mapped.
#[cfg(target_arch = "riscv32")]
static CLIC_TIMER_IE: AtomicBool = AtomicBool::new(true);

/// Records that supervisor interrupt CSRs do not exist on this hart.
///
/// Call as soon as the firmware FDT reports a CLIC-only CPU and before any
/// timer interrupt control runs; the window itself may still be unmapped.
///
/// # Safety
///
/// The hart must implement the CLIC trap-cause encoding and no `sie`/`sip`
/// CSRs.
#[cfg(target_arch = "riscv32")]
pub unsafe fn mark_clic_only() {
    CLIC_ONLY.store(true, Ordering::Release);
}

/// Adopts the mapped CLIC S-mode window and switches `stvec` into CLIC mode.
///
/// # Safety
///
/// `base` must map the whole CLIC S-mode per-input window, and the installed
/// trap vector must be 64-byte aligned.
#[cfg(target_arch = "riscv32")]
pub unsafe fn init_clic(base: usize) {
    let current: usize;
    unsafe { core::arch::asm!("csrr {}, stvec", out(reg) current) };
    let vector = current & !0b11;
    assert!(
        vector & 0x3f == 0,
        "CLIC trap vector must be 64-byte aligned"
    );
    CLIC_BASE.store(base, Ordering::Relaxed);
    set_clic_input_enabled(CLIC_TIMER_INPUT, CLIC_TIMER_IE.load(Ordering::Relaxed));
    unsafe { core::arch::asm!("csrw stvec, {}", in(reg) vector | 0b11) };
    // Publish the mapped window only after it is usable and `stvec` carries
    // the CLIC mode selector.
    CLIC_TRAP_MODE.store(true, Ordering::Release);
}

/// Returns whether traps take the CLIC cause encoding on this CPU.
///
/// This is true as soon as the hart is marked CLIC-only, before its window is
/// mapped; use [`clic_initialized`] to test whether [`init_clic`] has adopted
/// the window.
pub fn clic_active() -> bool {
    #[cfg(target_arch = "riscv32")]
    {
        CLIC_ONLY.load(Ordering::Acquire) || CLIC_TRAP_MODE.load(Ordering::Acquire)
    }
    #[cfg(target_arch = "riscv64")]
    {
        false
    }
}

/// Returns whether the CLIC S-mode window has been mapped and adopted.
#[cfg(target_arch = "riscv32")]
pub fn clic_initialized() -> bool {
    CLIC_TRAP_MODE.load(Ordering::Acquire)
}

/// Returns whether the CLIC S-mode window has been mapped and adopted.
#[cfg(not(target_arch = "riscv32"))]
pub fn clic_initialized() -> bool {
    false
}

/// Clears the pending bit of one CLIC input.
#[cfg(target_arch = "riscv32")]
pub fn clic_ack(input: usize) {
    if input >= CLIC_INPUTS {
        return;
    }
    let base = CLIC_BASE.load(Ordering::Relaxed);
    if base == 0 {
        return;
    }
    // SAFETY: `init_clic` mapped the full per-input window at `base`.
    unsafe { core::ptr::write_volatile((base + CLIC_INPUT_STRIDE * input) as *mut u8, 0) }
}

/// Returns whether the given CLIC input is enabled for this privilege level.
#[cfg(target_arch = "riscv32")]
pub fn clic_input_enabled(input: usize) -> bool {
    let base = CLIC_BASE.load(Ordering::Relaxed);
    if base == 0 {
        return input == CLIC_TIMER_INPUT && CLIC_TIMER_IE.load(Ordering::Relaxed);
    }
    if input >= CLIC_INPUTS {
        return false;
    }
    // SAFETY: `init_clic` mapped the full per-input window at `base`.
    unsafe {
        core::ptr::read_volatile((base + CLIC_INPUT_STRIDE * input + CLIC_INPUT_IE) as *const u8)
            & 1
            != 0
    }
}

/// Enables or disables one CLIC input for this privilege level.
#[cfg(target_arch = "riscv32")]
pub fn set_clic_input_enabled(input: usize, enabled: bool) {
    if input == CLIC_TIMER_INPUT {
        CLIC_TIMER_IE.store(enabled, Ordering::Relaxed);
    }
    let base = CLIC_BASE.load(Ordering::Relaxed);
    if base == 0 || input >= CLIC_INPUTS {
        return;
    }
    // SAFETY: `init_clic` mapped the full per-input window at `base`.
    unsafe {
        core::ptr::write_volatile(
            (base + CLIC_INPUT_STRIDE * input + CLIC_INPUT_IE) as *mut u8,
            u8::from(enabled),
        )
    }
}

/// Initializes trap handling on the current CPU.
///
/// In detail, it initializes the trap vector on RISC-V platforms.
pub fn init_trap() {
    unsafe extern "C" {
        fn trap_vector_base();
    }
    unsafe {
        #[cfg(feature = "uspace")]
        riscv::register::sstatus::set_sum();
        crate::asm::write_trap_vector_base(trap_vector_base as *const () as usize);
    }
}

/// Returns the current running address of the supervisor boot vector.
pub fn boot_vector() -> usize {
    super::current::entry::boot::vector()
}

/// Installs the supervisor boot vector in direct mode.
///
/// # Safety
/// Execute at S mode with IRQs masked and a valid supervisor stack and boot
/// handler. No user may enter through this vector; all handler code must remain
/// mapped until the owner installs runtime vectors.
pub unsafe fn install_boot_vector() {
    if clic_active() {
        let vector = boot_vector() & !0b11;
        // SAFETY: the owner retains the CPU vector and the supervisor stack contract.
        unsafe { core::arch::asm!("csrw stvec, {}", in(reg) vector | 0b11, options(nostack)) };
        return;
    }
    // SAFETY: the owner retains the CPU vector and the supervisor stack contract.
    unsafe {
        core::arch::asm!("csrw stvec, {}", in(reg) boot_vector(), options(nostack));
    }
}

/// Transfers to a boot entry on a fresh stack with one argument in a0.
///
/// # Safety
/// Entry and the aligned exclusive stack must be valid in the active address
/// space; the argument must satisfy the entry contract. Abandoned stack values
/// must not require destruction, and CPU state must satisfy the destination.
#[unsafe(naked)]
pub unsafe extern "C" fn jump_to(
    _argument: usize,
    _stack: crate::VirtAddr,
    _entry: crate::VirtAddr,
) -> ! {
    core::arch::naked_asm!("mv sp, a1", "jr a2");
}
