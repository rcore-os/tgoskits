//! ARMv7-A processor provider for the single-core, MMU-disabled board example.

use core::{
    alloc::Layout,
    arch::{asm, naked_asm},
    mem::{offset_of, size_of},
    num::NonZeroUsize,
    ptr::NonNull,
};

use arceos::platform::{
    arch::{
        context::{KernelTlsBase, TaskAnchor, TaskContextStorage},
        local::{CpuLocalRegisterError, CurrentContextSource},
        trap::{self, TrapOrigin},
    },
    mem::VirtAddr,
};

struct ArmV7;

arceos::platform::arch::interrupt::local_interrupts::impl_trait! {
    impl LocalInterrupts for ArmV7 {
        fn enable_irqs() {
            // SAFETY: the example executes entirely in privileged SVC mode.
            unsafe { asm!("cpsie i", options(nostack)) };
        }

        fn disable_irqs() {
            // SAFETY: the example executes entirely in privileged SVC mode.
            unsafe { asm!("cpsid i", options(nostack)) };
        }

        fn irqs_enabled() -> bool {
            cpsr() & (1 << 7) == 0
        }

        fn wait_for_irqs() {
            // SAFETY: WFI affects only the current core.
            unsafe { asm!("dsb sy", "wfi", options(nostack)) };
        }

        fn wait_for_irqs_disabled() {
            // SAFETY: the generic timer and GIC can wake WFI while IRQs are masked.
            unsafe { asm!("dsb sy", "wfi", "cpsie i", options(nostack)) };
        }

        fn halt() {
            // SAFETY: interrupt masking and WFI operate only on this core.
            unsafe { asm!("cpsid if", "dsb sy", "wfi", options(nostack)) };
        }
    }
}

arceos::platform::arch::barrier::processor_barriers::impl_trait! {
    impl ProcessorBarriers for ArmV7 {
        fn synchronize_page_table_writes() {
            // SAFETY: the shareable store barrier only orders memory.
            unsafe { asm!("dsb ishst", options(nostack)) };
        }

        fn data_fence() {
            // SAFETY: the system-scope data barrier only orders memory.
            unsafe { asm!("dsb sy", options(nostack)) };
        }
    }
}

// SAFETY: TPIDRPRW binds the CPU area for its entire lifetime. TPIDRURW names
// the current pinned header and `switch_context` publishes it with the new SP.
arceos::platform::arch::local::cpu_local_registers::impl_trait! {
    unsafe impl CpuLocalRegisters for ArmV7 {
        fn current_context_source() -> CurrentContextSource {
            CurrentContextSource::ArchitectureRegister
        }

        unsafe fn install_cpu_base(
            area_base: NonZeroUsize,
            boot_context: NonNull<()>,
        ) -> Result<(), CpuLocalRegisterError> {
            let mode = cpsr() & 31;
            if mode != 0x13 {
                return Err(CpuLocalRegisterError::UnsupportedHostLevel { level: mode });
            }
            // SAFETY: the caller owns the initial SVC context and its live CPU area.
            unsafe {
                asm!(
                    "mcr p15, 0, {area}, c13, c0, 4",
                    "mcr p15, 0, {current}, c13, c0, 2",
                    "isb",
                    area = in(reg) area_base.get(),
                    current = in(reg) boot_context.as_ptr(),
                    options(nostack),
                );
            }
            Ok(())
        }

        unsafe fn read_cpu_base() -> Result<usize, CpuLocalRegisterError> {
            let base: usize;
            // SAFETY: this instruction reads the SVC-owned CPU area register.
            unsafe { asm!("mrc p15, 0, {0}, c13, c0, 4", out(reg) base, options(nostack)) };
            Ok(base)
        }

        unsafe fn read_current_context() -> usize {
            let current: usize;
            // SAFETY: user mode is unavailable, reserving TPIDRURW for current.
            unsafe { asm!("mrc p15, 0, {0}, c13, c0, 2", out(reg) current, options(nostack)) };
            current
        }

        unsafe fn write_current_context(context: NonNull<()>) {
            // SAFETY: the boot CPU or switch owner uniquely controls TPIDRURW.
            unsafe {
                asm!("mcr p15, 0, {0}, c13, c0, 2", "isb", in(reg) context.as_ptr(), options(nostack));
            }
        }

        unsafe fn read_cpu_index() -> Option<u32> {
            // The single admitted processor is CPU zero.
            Some(0)
        }
    }
}

arceos::platform::arch::trap::trap_vectors::impl_trait! {
    impl TrapVectors for ArmV7 {
        unsafe fn init_cpu_traps() {
            unsafe extern "C" {
                static static_virt_vectors: u8;
            }
            let vector = &raw const static_virt_vectors;
            let mut control: usize;
            // SAFETY: the linker aligns the ARM vector table, and the caller
            // owns the offline SVC CPU with local interrupts masked.
            unsafe {
                asm!("mrc p15, 0, {0}, c1, c0, 0", out(reg) control, options(nostack));
                asm!(
                    "mcr p15, 0, {control}, c1, c0, 0",
                    "mcr p15, 0, {vector}, c12, c0, 0",
                    "isb",
                    control = in(reg) control & !(1 << 13),
                    vector = in(reg) vector,
                    options(nostack),
                );
            }
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn static_virt_handle_irq() {
    trap::dispatch_irq(0, TrapOrigin::Kernel, None);
}

#[unsafe(no_mangle)]
extern "C" fn static_virt_unexpected_trap() -> ! {
    trap::fatal_trap::terminate(format_args!("unexpected ARMv7-A exception"));
}

#[repr(C)]
struct SavedContext {
    sp: usize,
    anchor: Option<TaskAnchor>,
}

#[repr(C)]
struct SwitchFrame {
    callee_saved: [usize; 8],
    continuation: usize,
}

// SAFETY: the Rust layout is shared with the assembly offsets below. Each
// allocation stays fixed and owns its initialized state for the task lifetime.
arceos::platform::arch::context::task_context_backend::impl_trait! {
    unsafe impl TaskContextBackend for ArmV7 {
        fn layout() -> Layout {
            Layout::new::<SavedContext>()
        }

        fn initial_stack_size() -> usize {
            size_of::<SwitchFrame>()
        }

        unsafe fn initialize(storage: NonNull<TaskContextStorage>) {
            // SAFETY: the provided storage matches the layout and is uninitialized.
            unsafe { storage.cast::<SavedContext>().write(SavedContext { sp: 0, anchor: None }) };
        }

        unsafe fn destroy(storage: NonNull<TaskContextStorage>) {
            // SAFETY: the caller owns the saved context and has withdrawn it from execution.
            unsafe { storage.cast::<SavedContext>().drop_in_place() };
        }

        unsafe fn init(
            storage: NonNull<TaskContextStorage>,
            entry: unsafe extern "C" fn() -> !,
            stack_top: VirtAddr,
            tls: KernelTlsBase,
        ) {
            assert_eq!(tls.as_usize(), 0, "this provider reserves TPIDRURW for current");
            // SAFETY: the caller owns the writable stack, including the initial frame.
            let frame = unsafe { stack_top.as_mut_ptr().cast::<SwitchFrame>().sub(1) };
            unsafe {
                frame.write(SwitchFrame {
                    callee_saved: [0; 8],
                    continuation: entry as usize,
                });
                storage.cast::<SavedContext>().as_mut().sp = frame as usize;
            }
        }

        unsafe fn set_task_anchor(storage: NonNull<TaskContextStorage>, anchor: TaskAnchor) {
            // SAFETY: the caller has exclusive access to the initialized context.
            unsafe { storage.cast::<SavedContext>().as_mut().anchor = Some(anchor) };
        }

        unsafe fn task_anchor(storage: NonNull<TaskContextStorage>) -> Option<TaskAnchor> {
            // SAFETY: the caller retains a live initialized context.
            unsafe { storage.cast::<SavedContext>().as_ref().anchor }
        }

        unsafe fn prepare_switch(
            _previous: NonNull<TaskContextStorage>,
            next: NonNull<TaskContextStorage>,
        ) {
            // SAFETY: the scheduler retains both initialized allocations.
            let next = unsafe { next.cast::<SavedContext>().as_ref() };
            assert!(next.sp != 0 && next.anchor.is_some(), "incoming context is incomplete");
        }

        unsafe fn switch(previous: NonNull<TaskContextStorage>, next: NonNull<TaskContextStorage>) {
            // SAFETY: the scheduler retains both contexts and has masked IRQs.
            unsafe { switch_context(previous.cast().as_ptr(), next.cast().as_ptr()) };
        }
    }
}

#[unsafe(naked)]
unsafe extern "C" fn switch_context(_previous: *mut SavedContext, _next: *const SavedContext) {
    naked_asm!(
        "stmdb sp!, {{r4-r11, lr}}",
        "str sp, [r0, #{stack}]",
        "ldr r2, [r1, #{anchor}]",
        "mcr p15, 0, r2, c13, c0, 2",
        "isb",
        "ldr sp, [r1, #{stack}]",
        "ldmia sp!, {{r4-r11, pc}}",
        stack = const offset_of!(SavedContext, sp),
        anchor = const offset_of!(SavedContext, anchor),
    )
}

fn cpsr() -> usize {
    let status: usize;
    // SAFETY: this only reads the current processor status register.
    unsafe { asm!("mrs {0}, cpsr", out(reg) status, options(nostack, preserves_flags)) };
    status
}
