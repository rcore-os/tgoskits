//! RV32 machine timer backed by the FDT-described CLINT.

#[cfg(feature = "esp32p4-ram-early")]
use core::ptr::read_volatile;
use core::ptr::write_volatile;
#[cfg(not(feature = "esp32p4-ram-early"))]
use core::sync::atomic::{AtomicUsize, Ordering};

const MTIMECMP_OFFSET: usize = 0x4000;
#[cfg(feature = "esp32p4-ram-early")]
const MTIME_OFFSET: usize = 0xbff8;
#[cfg(feature = "esp32p4-ram-early")]
const MTIME_CTL_OFFSET: usize = 0x4010;
const CLINT_MIN_SIZE: u64 = 0x10000;
#[cfg(feature = "esp32p4-ram-early")]
const P4_CLINT_BASE: usize = 0x2000_0000;
#[cfg(feature = "esp32p4-ram-early")]
const P4_CLIC_TIMER_IE: usize = 0x2080_101d;

#[cfg(feature = "esp32p4-ram-early")]
pub const P4_TIMEBASE_HZ: usize = 360_000_000;

#[cfg(not(feature = "esp32p4-ram-early"))]
static CLINT_BASE: AtomicUsize = AtomicUsize::new(0);

pub fn enable() {
    // SAFETY: masking MTIE cannot deliver a machine timer interrupt.
    unsafe { ax_cpu::timer::set_irq_enabled(false) };
    #[cfg(feature = "esp32p4-ram-early")]
    {
        // Keep the CLIC timer source masked until the runtime's timer IRQ
        // handler is registered and the scheduler is online.
        unsafe {
            write_volatile(P4_CLIC_TIMER_IE as *mut u8, 0);
        }
        enable_p4_counter();
    }
    set_deadline(u64::MAX);
    #[cfg(feature = "esp32p4-ram-early")]
    unsafe {
        // Drop any pending timer IP left by the ROM loader or a prior image
        // after the comparator has been disarmed.
        write_volatile(P4_CLIC_TIMER_IE as *mut u8, 0);
        write_volatile((P4_CLIC_TIMER_IE - 1) as *mut u8, 0);
    }
}

pub fn stop() {
    // SAFETY: masking MTIE cannot deliver a machine timer interrupt.
    unsafe { ax_cpu::timer::set_irq_enabled(false) };
    set_deadline(u64::MAX);
}

pub fn set_deadline(deadline: u64) {
    let _irq_state = IrqState::disable();
    let hartid = current_hartid();
    let comparator = clint_base()
        .checked_add(MTIMECMP_OFFSET)
        .and_then(|base| base.checked_add(hartid.checked_mul(8)?))
        .expect("RV32 CLINT mtimecmp address overflows");
    assert!(
        comparator - clint_base() + 8 <= CLINT_MIN_SIZE as usize,
        "RV32 CLINT does not describe a comparator for hart {hartid}"
    );
    let comparator = comparator as *mut u32;
    // Programming the high word first prevents an expired old comparator from
    // matching while the low word is replaced.
    // SAFETY: the FDT-described CLINT range is identity-mapped and the
    // comparator is 8-byte aligned within that range.
    unsafe {
        write_volatile(comparator.add(1), u32::MAX);
        write_volatile(comparator, deadline as u32);
        write_volatile(comparator.add(1), (deadline >> 32) as u32);
    }
    ax_cpu::barrier::data_fence();
}

fn clint_base() -> usize {
    #[cfg(feature = "esp32p4-ram-early")]
    {
        return P4_CLINT_BASE;
    }
    #[cfg(not(feature = "esp32p4-ram-early"))]
    {
        let base = CLINT_BASE.load(Ordering::Acquire);
        if base != 0 {
            return base;
        }

        let fdt_ptr = crate::fdt::fdt_addr().expect("RV32 M-mode timer FDT is missing");
        // SAFETY: the boot loader supplied a readable FDT retained through boot.
        let fdt =
            unsafe { fdt_raw::Fdt::from_ptr(fdt_ptr) }.expect("RV32 M-mode timer FDT is invalid");
        for node in fdt.all_nodes() {
            if !node
                .compatibles()
                .any(|compatible| matches!(compatible, "sifive,clint0" | "riscv,clint0"))
            {
                continue;
            }
            let Some(reg) = node.reg().and_then(|mut reg| reg.next()) else {
                continue;
            };
            if reg.address > usize::MAX as u64 || reg.size.unwrap_or(0) < CLINT_MIN_SIZE {
                continue;
            }
            let base = reg.address as usize;
            CLINT_BASE.store(base, Ordering::Release);
            return base;
        }
        panic!("RV32 M-mode FDT does not describe a supported CLINT");
    }
}

#[cfg(feature = "esp32p4-ram-early")]
fn enable_p4_counter() {
    let control = (P4_CLINT_BASE + MTIME_CTL_OFFSET) as *mut u32;
    // SAFETY: the CLINT control register is identity-mapped in machine mode.
    let value = unsafe { read_volatile(control) };
    // SAFETY: preserving the other fields and setting mtime_EN starts the
    // shared counter used by both HP cores.
    unsafe { write_volatile(control, value | 1) };
    ax_cpu::barrier::data_fence();
}

pub fn read_counter() -> u64 {
    #[cfg(feature = "esp32p4-ram-early")]
    {
        let mtime = (clint_base() + MTIME_OFFSET) as *const u32;
        loop {
            // SAFETY: mtime is an aligned pair of 32-bit CLINT registers.
            let high_before = unsafe { read_volatile(mtime.add(1)) };
            // SAFETY: same CLINT range as above.
            let low = unsafe { read_volatile(mtime) };
            // SAFETY: same CLINT range as above.
            let high_after = unsafe { read_volatile(mtime.add(1)) };
            if high_before == high_after {
                return (u64::from(high_after) << 32) | u64::from(low);
            }
        }
    }
    #[cfg(not(feature = "esp32p4-ram-early"))]
    {
        ax_cpu::timer::read_counter()
    }
}

fn current_hartid() -> usize {
    let hartid;
    // SAFETY: reading mhartid has no side effects.
    unsafe {
        core::arch::asm!(
            "csrr {hartid}, mhartid",
            hartid = out(reg) hartid,
            options(nomem, nostack)
        );
    }
    hartid
}

struct IrqState(usize);

impl IrqState {
    fn disable() -> Self {
        let status;
        // SAFETY: the saved MIE bit is restored by Drop on the same hart.
        unsafe {
            core::arch::asm!(
                "csrrci {status}, mstatus, 8",
                status = out(reg) status,
                options(nomem, nostack)
            );
        }
        Self(status)
    }
}

impl Drop for IrqState {
    fn drop(&mut self) {
        if self.0 & (1 << 3) != 0 {
            // SAFETY: this restores the MIE bit saved by the matching disable.
            unsafe {
                core::arch::asm!("csrsi mstatus, 8", options(nomem, nostack));
            }
        }
    }
}
