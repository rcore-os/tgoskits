#[macro_use]
mod _macros;

mod addrspace;
mod console;
#[cfg(efi)]
pub(crate) mod efi;
pub(crate) mod entry;
mod head;
pub(crate) mod irq;
mod paging;
mod power;
pub(crate) mod pte;
mod register;
mod relocate;
mod trap;
mod virtual_address;

use core::{hint::spin_loop, ptr::null};

pub(crate) use addrspace::dmw_contains;
pub(crate) use entry::_secondary_entry;
use loongArch64::register::*;
pub use paging::Entry as Pte;
pub(crate) use paging::{
    BootMappingInputs, boot_mapping_inputs, reserve_fixed_resources, visit_boot_mappings,
};
pub use relocate::relocate;

use crate::{ArchTrait, DCacheOp, SystimerArch, irq::IrqId, power::CpuOnError};

#[cfg(kernel_tls)]
const BOOT_TLS_SIZE: usize = 64 * 1024;

#[cfg(kernel_tls)]
#[repr(C, align(16))]
struct BootTls {
    bytes: [u8; BOOT_TLS_SIZE],
}

#[cfg(kernel_tls)]
static mut BOOT_TLS: BootTls = BootTls {
    bytes: [0; BOOT_TLS_SIZE],
};

#[cfg(efi)]
pub(crate) const SUPPORTS_UNCACHED_RAM: bool = false;

pub struct Arch;

impl ArchTrait for Arch {
    type P = paging::Generic;
    type Console = console::Console;

    fn _va(paddr: usize) -> *mut u8 {
        paddr
            .checked_add(addrspace::PAGE_OFFSET)
            .expect("LoongArch cached DMW address overflow") as *mut u8
    }

    fn _io(paddr: usize) -> *mut u8 {
        paddr
            .checked_add(addrspace::IO_BASE)
            .expect("LoongArch I/O DMW address overflow") as *mut u8
    }

    fn ioremap_device(addr: usize, size: usize) -> Option<*mut u8> {
        addrspace::physical_alias(addr, size).map(Self::_io)
    }

    fn init_boot_tls() {
        #[cfg(kernel_tls)]
        {
            unsafe extern "C" {
                fn _stdata();
                fn _etdata();
                fn _etbss();
            }

            let stdata = _stdata as *const () as usize;
            let etdata = _etdata as *const () as usize;
            let etbss = _etbss as *const () as usize;
            if etdata < stdata || etbss < etdata {
                boot_tls_layout_fatal();
            }

            let tls_size = align_up(etbss - stdata, 16);
            if tls_size > BOOT_TLS_SIZE {
                boot_tls_layout_fatal();
            }

            unsafe {
                let boot_tls = core::ptr::addr_of_mut!(BOOT_TLS).cast::<u8>();
                core::ptr::write_bytes(boot_tls, 0, tls_size);
                core::ptr::copy_nonoverlapping(stdata as *const u8, boot_tls, etdata - stdata);
                core::arch::asm!("move $tp, {}", in(reg) boot_tls as usize, options(nostack));
            }
        }
    }

    fn per_cpu_trap_init(is_primary: bool) {
        trap::per_cpu_trap_init(is_primary);
    }

    fn systimer_tick() -> usize {
        ax_cpu::timer::read_counter() as usize
    }

    fn shutdown() -> ! {
        if crate::source::efi::system_table().is_some() {
            efi::reset(efi::ResetType::SHUTDOWN, uefi::Status::SUCCESS, None);
        }

        loop {
            spin_loop();
        }
    }

    fn reset() -> ! {
        if crate::source::efi::system_table().is_some() {
            efi::reset(efi::ResetType::COLD, uefi::Status::SUCCESS, None);
        }

        loop {
            spin_loop();
        }
    }

    fn secondary_entry_fn_address() -> *const () {
        _secondary_entry as *const ()
    }

    fn kernel_page_table() -> crate::mem::PageTableInfo {
        use crate::mem::PageTableInfo;

        PageTableInfo {
            addr: pgdh::read().base(),
            asid: asid::read().asid(),
        }
    }

    fn set_kernel_page_table(val: crate::mem::PageTableInfo) {
        // 设置内核页表基地址到 PGDH (高地址空间)
        pgdh::set_base(val.addr);
        // 设置 ASID
        asid::set_asid(val.asid);
        // 刷新 TLB
        paging::local_flush_tlb_all();
        // 添加指令同步屏障,确保 TLB 刷新生效
        unsafe {
            core::arch::asm!("dbar 0", options(nomem, nostack));
            core::arch::asm!("ibar 0", options(nomem, nostack));
        }
    }

    fn canonicalize_paddr(addr: usize) -> usize {
        // Preserve invalid inputs for the caller's range check.
        addrspace::physical_alias(addr, 1).unwrap_or(addr)
    }

    fn user_aspace_needs_kernel_mappings() -> bool {
        false
    }

    #[cfg(uspace)]
    fn user_page_table() -> crate::mem::PageTableInfo {
        crate::mem::PageTableInfo {
            addr: pgdl::read().base(),
            asid: asid::read().asid(),
        }
    }

    #[cfg(uspace)]
    fn set_user_page_table(val: crate::mem::PageTableInfo) {
        // 设置用户页表基地址到 PGDL (低地址空间)
        pgdl::set_base(val.addr);
        // 设置 ASID
        asid::set_asid(val.asid);
        // 刷新 TLB
        paging::local_flush_tlb_all();
        // 添加指令同步屏障
        unsafe {
            core::arch::asm!("dbar 0", options(nomem, nostack));
            core::arch::asm!("ibar 0", options(nomem, nostack));
        }
    }

    fn trap_addr() -> usize {
        eentry::read().eentry() as usize
    }

    fn jump_to(entry: usize, sp: usize) -> ! {
        unsafe {
            core::arch::asm!(
                "move $sp, {sp}",
                "jr {entry}",
                sp = in(reg) sp,
                entry = in(reg) entry,
                options(noreturn)
            );
        }
    }

    fn cpu_current_hartid() -> usize {
        cpuid::read().core_id()
    }

    fn virtual_address_space()
    -> Result<crate::mem::VirtualAddressSpaceLayout, crate::mem::VirtualAddressSpaceError> {
        let geometry = virtual_address::LoongArchVirtualAddressLayout::from_valen(
            loongArch64::cpu::get_valen(),
        )
        .map_err(|error| {
            crate::mem::VirtualAddressSpaceError::UnsupportedAddressWidth { valen: error.valen }
        })?;
        crate::mem::VirtualAddressSpaceLayout::try_new(
            crate::mem::configured_user_space(geometry.lower_end()),
            geometry.upper_start()..usize::MAX,
        )
    }

    fn is_mmu_enabled() -> bool {
        crmd::read().pg()
    }

    unsafe fn kick_secondary_cpu(
        hartid: usize,
        entry: usize,
        arg: usize,
        _clock: (),
    ) -> Result<(), CpuOnError> {
        power::cpu_on(hartid, entry, arg)
    }

    fn dcache_range(_op: DCacheOp, _addr: usize, _size: usize) {
        unsafe {
            core::arch::asm!("dbar 0", options(nomem, nostack));
        }
    }

    // Safety: `system_table` originates from the EFI entry path and follows
    // the `ArchTrait::efi_enter_kernel` contract.
    unsafe fn efi_enter_kernel(system_table: *const ::core::ffi::c_void) -> bool {
        // SAFETY: the inherited handoff keeps its caller-owned direct mappings.
        unsafe { crate::arch::entry::kernel_entry(1, null(), system_table, 0) }
    }
}

impl SystimerArch for Arch {
    fn systimer_freq() -> usize {
        ax_cpu::timer::counter_frequency() as usize
    }

    fn systimer_stability() -> crate::timer::CounterStability {
        // The constant timer reads the architecture's stable counter shared
        // across logical CPUs rather than a CPU-local cycle counter.
        crate::timer::CounterStability::Stable
    }

    fn systimer_irq_id() -> IrqId {
        irq::systimer_irq()
    }

    fn systimer_enable() {
        Self::systimer_cancel_oneshot();
    }

    fn systimer_irq_enable() {
        tcfg::set_en(true);
    }

    fn systimer_irq_disable() {
        tcfg::set_en(false);
    }

    fn systimer_irq_is_enabled() -> bool {
        tcfg::read().en()
    }

    fn systimer_set_deadline(deadline_ticks: u64) {
        let current_ticks = Self::systimer_tick() as u64;
        let interval_ticks = deadline_ticks.saturating_sub(current_ticks).max(1);
        let ticks = crate::timer::loongarch64_interval::aligned_ticks(
            usize::try_from(interval_ticks).unwrap_or(usize::MAX),
        );

        // 先禁用定时器
        tcfg::set_en(false);
        // 设置单次模式
        tcfg::set_periodic(false);
        // 设置初始值
        tcfg::set_init_val(ticks);
        // 清除可能存在的中断
        ticlr::clear_timer_interrupt();
        // Arm the one-shot event. Linux and the static LoongArch platform both
        // program the next event with TCFG.EN set; leaving it disabled stalls
        // timer-based sleeps after the first reprogram.
        tcfg::set_en(true);
    }

    fn systimer_requires_irq_quiesce() -> bool {
        false
    }

    fn systimer_cancel_oneshot() {
        tcfg::set_en(false);
        tcfg::set_periodic(false);
        tcfg::set_init_val(crate::timer::loongarch64_interval::stopped_ticks());
        ticlr::clear_timer_interrupt();
    }

    fn systimer_resume_oneshot(deadline_ticks: u64) {
        // Programming TCFG also enables the one-shot after clearing stale TI.
        Self::systimer_set_deadline(deadline_ticks);
    }

    /// The pending timer interrupt latches in TICLR and must be cleared
    /// explicitly, overriding the re-arm-clears default.
    fn systimer_ack() {
        ticlr::clear_timer_interrupt();
    }

    /// LoongArch masks every CPU-local line through ECFG.LIE, so the per-line
    /// pair covers all private lines (timer, IPI, cascaded controllers), not
    /// just the system-timer line the default knows.
    fn irq_is_enabled(irq: IrqId) -> bool {
        use loongArch64::register::ecfg::{self, LineBasedInterrupt};

        match irq.kind() {
            trap::IrqKind::Private(hwirq) => {
                // 对于 CPU 本地中断，检查 ECFG.LIE 对应位
                // ECFG.LIE 位 0-12 对应中断 0-12 (SWI0-1, HWI0-7, PCOV, TI, IPI)
                let lie = ecfg::read().lie();
                let mask = LineBasedInterrupt::from_bits_retain(1 << hwirq);
                lie.contains(mask)
            }
            trap::IrqKind::External(_hwirq) => {
                // 外部中断需要通过级联中断控制器来检查
                // 目前暂不支持，返回 false
                false
            }
        }
    }

    fn irq_set_enable(irq: IrqId, enable: bool) {
        use loongArch64::register::ecfg::{self, LineBasedInterrupt};

        match irq.kind() {
            trap::IrqKind::Private(hwirq) => {
                // 对于 CPU 本地中断，设置 ECFG.LIE 对应位
                // 参考 Linux: set_csr_ecfg(ECFGF(d->hwirq)) / clear_csr_ecfg(ECFGF(d->hwirq))
                let current_lie = ecfg::read().lie();
                let mask = LineBasedInterrupt::from_bits_retain(1 << hwirq);
                let new_lie = if enable {
                    current_lie | mask
                } else {
                    current_lie - mask
                };
                ecfg::set_lie(new_lie);
            }
            trap::IrqKind::External(_hwirq) => {
                // 外部中断需要通过级联中断控制器来设置
                // 目前暂不支持
            }
        }
    }
}

#[cfg(kernel_tls)]
#[cold]
fn boot_tls_layout_fatal() -> ! {
    panic!("invalid or oversized LoongArch bootstrap TLS image")
}

#[cfg(kernel_tls)]
const fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}

#[cfg(test)]
mod tests {
    use super::{Arch, ArchTrait};

    #[test]
    fn dmw_device_mapping_accepts_only_complete_physical_ranges_and_known_aliases() {
        let palen = loongArch64::cpu::get_palen();
        let limit = 1usize << palen.min(48);
        let last = limit - 1;
        for segment in [0usize, 2, 8, 9, 10] {
            let alias = (segment << 60) | last;
            assert_eq!(Arch::canonicalize_paddr(alias), last);
            assert_eq!(Arch::ioremap_device(alias, 1), Some(Arch::_io(last)));
            assert_eq!(Arch::ioremap_device(alias, 2), None, "PALEN={palen}");
        }
        assert_eq!(Arch::ioremap_device(0, 0), None);
        assert_eq!(Arch::ioremap_device(1, usize::MAX), None);
        for addr in [limit, 0x9001_0000_0000_1000, 0xb000_0000_0000_1000] {
            let normalized = Arch::canonicalize_paddr(addr);
            assert_eq!(Arch::ioremap_device(addr, 1), None, "addr={addr:#x}");
            assert_eq!(Arch::ioremap_device(normalized, 1), None, "addr={addr:#x}");
        }
    }
}
