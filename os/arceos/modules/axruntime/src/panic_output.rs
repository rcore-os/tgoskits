//! Fatal output shared by the core panic handler and Rust `std` panic hook.

use core::fmt::Display;

/// Installs the Rust `std` panic hook after the global allocator is available.
///
/// Creating the boxed hook is a one-time boot allocation. Invoking the hook is
/// allocation-free and never enters the task-console or logging locks.
#[cfg(feature = "std-compat")]
pub(crate) fn install_std_hook() {
    std::panic::set_hook(std::boxed::Box::new(|info| panic_now(info)));
}

/// Emits one panic record through the emergency console and powers off.
pub(crate) fn panic_now(info: &impl Display) -> ! {
    let _oops_guard = begin_panic();
    panic_primary(info)
}

fn begin_panic() -> axpanic::OopsGuard {
    // Never acquire a task/preemption guard: a CPU fault may have interrupted
    // publication of the task anchor, or already hold that context's locks.
    ax_cpu::interrupt::disable_irqs();
    match axpanic::enter_panic(current_cpu_id()) {
        axpanic::PanicDisposition::Primary => axpanic::enter_oops(),
        axpanic::PanicDisposition::Recursive | axpanic::PanicDisposition::Concurrent => {
            panic_shutdown()
        }
    }
}

/// Raw MMIO panic diagnostics that cannot fail with formatting or locks.
///
/// Tags: V=stvec T=tp S=sscratch F=sstatus E=sepc C=scause P=sp H=ring head,
/// then per ring slot A=sepc B=scause C=sp D=sstatus.
#[cfg(target_arch = "riscv32")]
fn raw_panic_diag() {
    use core::ptr::write_volatile;

    fn put(b: u8) {
        // SAFETY: direct UART0 FIFO write on the fatal panic path.
        unsafe { write_volatile(0x7038a000 as *mut u32, b as u32) };
    }
    fn put_hex32(v: u32) {
        for i in (0..8u32).rev() {
            let nibble = ((v >> (i * 4)) & 0xf) as u8;
            put(if nibble < 10 {
                b'0' + nibble
            } else {
                b'a' + nibble - 10
            });
        }
    }
    fn line(tag: u8, v: u32) {
        put(b'@');
        put(tag);
        put(b'=');
        put_hex32(v);
        put(b'\n');
    }

    let (stvec, sscratch, sstatus, sepc, scause, tp, sp): (u32, u32, u32, u32, u32, u32, u32);
    unsafe {
        core::arch::asm!("csrr {}, stvec", out(reg) stvec);
        core::arch::asm!("csrr {}, sscratch", out(reg) sscratch);
        core::arch::asm!("csrr {}, sstatus", out(reg) sstatus);
        core::arch::asm!("csrr {}, sepc", out(reg) sepc);
        core::arch::asm!("csrr {}, scause", out(reg) scause);
        core::arch::asm!("mv {}, tp", out(reg) tp);
        core::arch::asm!("mv {}, sp", out(reg) sp);
    }
    put(b'\n');
    line(b'V', stvec);
    line(b'T', tp);
    line(b'S', sscratch);
    line(b'F', sstatus);
    line(b'E', sepc);
    line(b'C', scause);
    line(b'P', sp);

    unsafe extern "C" {
        static __axcpu_trap_ring: u32;
    }
    let base = &raw const __axcpu_trap_ring as *const u32;
    let head = unsafe { core::ptr::read_volatile(base) };
    line(b'H', head);
    let mut back = 1u32;
    while back <= 8 {
        let slot = head.wrapping_sub(back) & 63;
        let p = unsafe { base.add(1 + (slot as usize) * 4) };
        let (sepc_slot, scause_slot, sp_slot, sstatus_slot) = unsafe {
            (
                core::ptr::read_volatile(p),
                core::ptr::read_volatile(p.add(1)),
                core::ptr::read_volatile(p.add(2)),
                core::ptr::read_volatile(p.add(3)),
            )
        };
        line(b'A', sepc_slot);
        line(b'B', scause_slot);
        line(b'C', sp_slot);
        line(b'D', sstatus_slot);
        back += 1;
    }
    put(b'\n');
}

fn panic_primary(info: &impl Display) -> ! {
    #[cfg(target_arch = "riscv32")]
    raw_panic_diag();
    let _ = crate::emergency_console::write_fmt(format_args!("ARCEOS_PANIC_EMERGENCY\n{info}\n"));
    let alloc = ax_alloc::global_allocator();
    let _ = crate::emergency_console::write_fmt(format_args!(
        "ALLOC avail={:#x} used={:#x} used_pages={} avail_pages={} usages={:?}\n",
        alloc.available_bytes(),
        alloc.used_bytes(),
        alloc.used_pages(),
        alloc.available_pages(),
        alloc.usages(),
    ));
    if axbacktrace::is_enabled() && axpanic::should_emit_panic_backtrace() {
        let backtrace = axbacktrace::RawBacktrace::capture().kind("panic");
        let _ = crate::emergency_console::write_fmt(format_args!("{backtrace}"));
    }
    panic_shutdown()
}

fn panic_shutdown() -> ! {
    crate::hal::power::system_off()
}

fn current_cpu_id() -> usize {
    #[cfg(feature = "smp")]
    {
        // SAFETY: begin_panic masked IRQs and this terminal path never yields
        // or resumes scheduling, so the installed CPU area cannot migrate.
        unsafe { crate::hal::percpu::with_cpu_pin(crate::hal::percpu::this_cpu_id_pinned) }
            .unwrap_or_else(|_| panic_shutdown())
    }

    #[cfg(not(feature = "smp"))]
    {
        0
    }
}

struct RuntimeFatalTrap;

ax_cpu::trap::fatal::fatal_trap::impl_trait! {
    impl FatalTrap for RuntimeFatalTrap {
        fn terminate(record: core::fmt::Arguments<'_>) -> ! {
            let _oops_guard = begin_panic();
            let _ = crate::emergency_console::write_fmt(format_args!(
                "ARCEOS_PANIC_EMERGENCY\n{record}\n"
            ));
            // A machine fault can interrupt a guest transition with foreign
            // TLS/task registers. Do not invoke std panic hooks or unwind it.
            panic_shutdown()
        }
    }
}
