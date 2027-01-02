#[macro_use]
mod _macros;
mod console;

#[cfg(feature = "hv")]
#[path = "el2/mod.rs"]
mod elx;

#[cfg(not(feature = "hv"))]
#[path = "el1/mod.rs"]
mod elx;

mod addrspace;
#[cfg(efi)]
mod efi;
mod entry;
mod head;
pub(crate) mod irq;
pub mod paging;
mod power;
pub(crate) use power::prepare as prepare_power;
pub mod relocate;
mod systimer;
mod trap;

use aarch64_cpu::registers::*;
use elx::*;
pub(crate) use entry::_secondary_entry;
#[cfg(efi)]
pub(crate) use entry::primary_info;
pub use paging::Entry;
pub(crate) use paging::visit_boot_mappings;

use crate::{
    ArchTrait, SystimerArch,
    arch::{addrspace::PAGE_OFFSET, trap::trap_addr},
    mem::PageTableInfo,
    power::{CpuOffArch, CpuOffError, CpuPowerState},
    timer::{self, ArchTimerMode},
};

#[cfg(efi)]
pub(crate) const SUPPORTS_UNCACHED_RAM: bool = true;

pub struct Arch;

impl ArchTrait for Arch {
    type P = paging::Generic;
    type Console = console::Console;

    fn _va(paddr: usize) -> *mut u8 {
        paddr
            .checked_add(PAGE_OFFSET)
            .expect("AArch64 direct-map address overflow") as *mut u8
    }

    fn cpu_area_phys_to_virt(paddr: usize) -> *mut u8 {
        (Self::_va(paddr) as usize)
            .checked_add(0xFF00_0000_0000)
            .expect("AArch64 CPU-area alias overflow") as *mut u8
    }

    fn per_cpu_trap_init(_is_primary: bool) {
        // The empty lower root installed by the EL1 high entry stays in
        // `TTBR0_EL1` until the runtime installs a user address space. This
        // hook used to rewrite it with physical address zero, which would put
        // firmware memory back behind every unmapped low address.
        trap::setup();
    }

    fn systimer_tick() -> usize {
        match timer::aarch64_timer_mode() {
            ArchTimerMode::El1Virt => ax_cpu::timer::virtual_counter() as _,
            ArchTimerMode::El1Phys | ArchTimerMode::El2HypPhys => {
                ax_cpu::timer::physical_counter() as _
            }
        }
    }

    fn shutdown() -> ! {
        power::shutdown()
    }

    fn reset() -> ! {
        power::reset()
    }

    fn secondary_entry_fn_address() -> *const () {
        _secondary_entry as *const ()
    }

    fn secondary_kernel_entry_fn_address() -> *const () {
        entry::secondary_kernel_entry as *const ()
    }

    fn secondary_boot_table_paddr(boot_table: usize, final_table: usize) -> Option<usize> {
        paging::secondary::secondary_boot_root(boot_table, final_table)
    }

    fn kernel_page_table() -> PageTableInfo {
        elx::get_kernal_table()
    }

    fn set_kernel_page_table(val: PageTableInfo) {
        elx::set_kernal_table(val);
        elx::flush_tlb(None);
    }

    #[cfg(uspace)]
    fn user_page_table() -> PageTableInfo {
        elx::get_user_table()
    }

    #[cfg(uspace)]
    fn set_user_page_table(val: PageTableInfo) {
        elx::set_user_table(val);
        elx::flush_tlb(None);
    }

    fn user_aspace_needs_kernel_mappings() -> bool {
        false
    }

    fn trap_addr() -> usize {
        trap_addr()
    }

    fn jump_to(entry: usize, sp: usize) -> ! {
        // SAFETY: the boot owner has prepared the entry mapping and aligned,
        // exclusive stack; this terminal transfer abandons the bootstrap frame.
        unsafe { ax_cpu::boot::jump_to(entry.into(), sp.into()) }
    }

    fn cpu_current_hartid() -> usize {
        const ATTR0: usize = 0xFF;
        const ATTR1: usize = 0xFF << 8;
        const ATTR2: usize = 0xFF << 16;
        const ATTR3: usize = 0xFF << 32;

        const MASK: usize = ATTR0 | ATTR1 | ATTR2 | ATTR3;

        MPIDR_EL1.get() as usize & MASK
    }

    fn virtual_address_space()
    -> Result<crate::mem::VirtualAddressSpaceLayout, crate::mem::VirtualAddressSpaceError> {
        // Non-VHE EL2 uses TTBR0 for the kernel, including addresses with bit 47 set.
        let ttbr0_end = 1usize << 48;
        let kernel_end = if cfg!(feature = "hv") {
            ttbr0_end
        } else {
            usize::MAX
        };
        crate::mem::VirtualAddressSpaceLayout::try_new(
            crate::mem::configured_user_space(ttbr0_end),
            PAGE_OFFSET..kernel_end,
        )
    }

    fn is_mmu_enabled() -> bool {
        elx::is_mmu_enabled()
    }

    unsafe fn kick_secondary_cpu(
        hartid: usize,
        entry: usize,
        arg: usize,
        _clock: (),
    ) -> Result<(), crate::power::CpuOnError> {
        power::cpu_on(hartid as _, entry as _, arg as _).map_err(|e| match e {
            smccc::psci::error::Error::NotSupported => crate::power::CpuOnError::NotSupported,
            smccc::psci::error::Error::InvalidParameters => {
                crate::power::CpuOnError::InvalidParameters
            }
            smccc::psci::error::Error::AlreadyOn => crate::power::CpuOnError::AlreadyOn,
            e => crate::power::CpuOnError::Other(anyhow::anyhow!("cpu_on failed: {e:?}")),
        })
    }

    fn dcache_range(op: crate::DCacheOp, addr: usize, size: usize) {
        let range = ax_cpu::cache::CacheRange::new(addr.into(), size)
            .expect("boot cache range must not wrap");
        // SAFETY: the boot/DMA owner retains the mapped range and excludes
        // conflicting CPU or device access for the requested transfer phase.
        unsafe { ax_cpu::cache::maintain_dcache_to_poc(op.into(), range) };
    }

    // Safety: the EFI stub guarantees the same contract as the trait docs.
    unsafe fn efi_enter_kernel(system_table: *const ::core::ffi::c_void) -> bool {
        #[cfg(efi)]
        {
            let _ = system_table;
            ax_cpu::interrupt::disable_irqs();
            unsafe { crate::arch::entry::enter_with_boot_state() }
        }
        #[cfg(not(efi))]
        {
            let _ = system_table;
            false
        }
    }
}

impl SystimerArch for Arch {
    fn systimer_freq() -> usize {
        ax_cpu::timer::counter_frequency() as _
    }

    fn systimer_stability() -> crate::timer::CounterStability {
        // The Arm generic timer exposes the system counter shared by all PEs;
        // a virtual counter uses the platform-provided VM-wide offset.
        crate::timer::CounterStability::Stable
    }

    fn systimer_irq_id() -> crate::irq::IrqId {
        // Arm architectural timer INTIDs (GIC PPI range): 30 = EL1 physical,
        // 27 = EL1 virtual, 26 = EL2 hypervisor physical.
        let intid = match timer::aarch64_timer_mode() {
            ArchTimerMode::El1Phys => 30,
            ArchTimerMode::El1Virt => 27,
            ArchTimerMode::El2HypPhys => 26,
        };
        crate::irq::IrqId::new(intid)
    }

    fn systimer_enable() {
        systimer::stop_oneshot();
        systimer::enable();
    }

    fn systimer_irq_disable() {
        systimer::mask();
    }

    fn systimer_irq_enable() {
        systimer::unmask();
    }

    fn systimer_irq_is_enabled() -> bool {
        systimer::irq_enabled()
    }

    fn systimer_set_deadline(deadline_ticks: u64) {
        systimer::set_deadline(deadline_ticks);
    }

    fn systimer_requires_irq_quiesce() -> bool {
        true
    }

    fn systimer_cancel_oneshot() {
        systimer::stop_oneshot();
    }

    fn systimer_resume_oneshot(deadline_ticks: u64) {
        // The Arm timer is level-triggered. Replace the expired compare value
        // before unmasking it so controller EOI cannot expose a stale level.
        timer::resume_masked_level_oneshot(
            || systimer::set_deadline(deadline_ticks),
            systimer::unmask,
        );
    }
}

impl CpuOffArch for Arch {
    unsafe fn cpu_off_current() -> CpuOffError {
        // SAFETY: caller upholds the CpuOffArch precondition that local
        // interrupts are masked and runtime participation has ended.
        map_psci_cpu_off_error(unsafe { power::cpu_off() })
    }

    fn cpu_power_state(hartid: usize) -> Result<CpuPowerState, CpuOffError> {
        match power::affinity_info(hartid as u64) {
            Ok(smccc::psci::AffinityState::Off) => Ok(CpuPowerState::Stopped),
            Ok(smccc::psci::AffinityState::On) => Ok(CpuPowerState::On),
            Ok(smccc::psci::AffinityState::OnPending) => Ok(CpuPowerState::Transitioning),
            Err(error) => Err(map_psci_cpu_off_error(error)),
        }
    }
}

fn map_psci_cpu_off_error(error: smccc::psci::error::Error) -> CpuOffError {
    match error {
        smccc::psci::error::Error::NotSupported => CpuOffError::NotSupported,
        smccc::psci::error::Error::InvalidParameters => CpuOffError::InvalidParameters,
        smccc::psci::error::Error::Denied => CpuOffError::Denied,
        other => CpuOffError::FirmwareError(i64::from(other) as isize),
    }
}

impl From<crate::DCacheOp> for ax_cpu::cache::DataCacheOperation {
    fn from(value: crate::DCacheOp) -> Self {
        match value {
            crate::DCacheOp::Clean => Self::Clean,
            crate::DCacheOp::Invalidate => Self::Invalidate,
            crate::DCacheOp::CleanInvalidate => Self::CleanInvalidate,
        }
    }
}
