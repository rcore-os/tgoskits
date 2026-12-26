//! Fixed single-CPU QEMU virt board contracts.

use core::{
    arch::asm,
    sync::atomic::{AtomicUsize, Ordering},
};

use arceos::platform::{
    self,
    boot::BootIf,
    cpu::CpuTopologyIf,
    init::InitIf,
    mem::{
        CpuSharedMemoryModel, DCacheOp, IomapAttrs, IomapDecision, IomapError, MemIf,
        MemRegionFlags, PhysAddr, PhysMemRegion, StageOneTlbDomain, VirtAddr, VirtAddrRange,
        VirtualAddressSpaceError, VirtualAddressSpaceLayout,
    },
    platform::PlatformInfoIf,
    power::PowerIf,
};

pub(super) use crate::interrupts::GIC_DOMAIN;

pub(super) const RAM_START: usize = 0x4000_0000;
pub(super) const HEAP_START: usize = 0x4100_0000;
pub(super) const TEXT_START: usize = 0x4020_0000;
pub(super) const TEXT_END: usize = 0x4040_0000;
pub(super) const RAM_END: usize = 0x4800_0000;
pub(super) const GIC_START: usize = 0x0800_0000;
const MMIO_LENGTH: usize = 0x0001_0000;
pub(super) const UART_START: usize = 0x0900_0000;

static REGIONS: [PhysMemRegion; 7] = [
    PhysMemRegion::new_mmio(GIC_START, MMIO_LENGTH, "GICv2 distributor"),
    PhysMemRegion::new_mmio(GIC_START + MMIO_LENGTH, MMIO_LENGTH, "GICv2 CPU interface"),
    PhysMemRegion::new_mmio(UART_START, MMIO_LENGTH, "PL011 UART"),
    PhysMemRegion::new_reserved(RAM_START, TEXT_START - RAM_START, "Boot data"),
    PhysMemRegion {
        paddr: PhysAddr::from_usize(TEXT_START),
        size: TEXT_END - TEXT_START,
        flags: MemRegionFlags::READ
            .union(MemRegionFlags::EXECUTE)
            .union(MemRegionFlags::RESERVED),
        name: "Kernel text",
    },
    PhysMemRegion::new_reserved(TEXT_END, HEAP_START - TEXT_END, "Kernel data and stack"),
    PhysMemRegion::new_ram(HEAP_START, RAM_END - HEAP_START, "RAM"),
];

static BOOT_ARG: AtomicUsize = AtomicUsize::new(0);
struct VirtBoard;

pub(super) fn initialize(arg: usize) {
    crate::uart::initialize();
    assert_eq!(
        translation_control() & 5,
        0,
        "virt requires MMU and D-cache disabled"
    );
    unsafe extern "C" {
        static _ekernel: u8;
    }
    assert!(
        (&raw const _ekernel as usize) <= HEAP_START,
        "kernel overlaps the heap"
    );
    BOOT_ARG.store(arg, Ordering::Release);
}

#[platform::impl_plat_interface]
impl BootIf for VirtBoard {
    fn try_get_bootarg() -> Option<usize> {
        let address = BOOT_ARG.load(Ordering::Acquire);
        (address != 0).then_some(address)
    }
}

#[platform::impl_plat_interface]
impl PlatformInfoIf for VirtBoard {
    fn platform_name() -> &'static str {
        "QEMU virt static"
    }
}

#[platform::impl_plat_interface]
impl CpuTopologyIf for VirtBoard {
    fn resolve_cpu_index(hardware_id: usize) -> Option<usize> {
        (hardware_id == 0).then_some(0)
    }

    fn cpu_capacity(cpu_index: usize) -> Option<u16> {
        (cpu_index == 0).then_some(1024)
    }
}

#[platform::impl_plat_interface]
impl InitIf for VirtBoard {
    fn init_early(cpu_id: usize, _arg: usize) {
        // SAFETY: board entry installed this CPU's area and IRQs remain masked.
        unsafe { arceos::time::init_scheduler_clock(cpu_id) }.expect("initialize local clock");
    }

    fn init_later(cpu_id: usize, _arg: usize) {
        assert_eq!(cpu_id, 0, "static virt admits one CPU");
    }
}

#[platform::impl_plat_interface]
impl PowerIf for VirtBoard {
    fn cpu_num() -> usize {
        1
    }

    fn system_off() -> ! {
        crate::uart::flush();
        psci(0x8400_0008);
    }

    fn system_reset() -> ! {
        psci(0x8400_0009);
    }
}

#[platform::impl_plat_interface]
impl MemIf for VirtBoard {
    fn cpu_shared_memory_model() -> CpuSharedMemoryModel {
        CpuSharedMemoryModel::Unsupported
    }

    fn stage_one_tlb_domain() -> StageOneTlbDomain {
        StageOneTlbDomain::Unavailable
    }

    fn phys_memory_regions() -> &'static [PhysMemRegion] {
        &REGIONS
    }

    fn prepare_iomap(
        addr: PhysAddr,
        size: usize,
        attrs: IomapAttrs,
    ) -> Result<IomapDecision, IomapError> {
        let start = addr.as_usize();
        let end = start.checked_add(size).ok_or(IomapError::InvalidInput)?;
        if size == 0 || !attrs.contains(IomapAttrs::DEVICE) {
            return Err(IomapError::InvalidInput);
        }
        for base in [GIC_START, GIC_START + MMIO_LENGTH, UART_START] {
            if start >= base && end <= base + MMIO_LENGTH {
                return Ok(IomapDecision::Mapped(VirtAddr::from_usize(start)));
            }
        }
        Err(IomapError::Unsupported)
    }

    fn phys_to_virt(addr: PhysAddr) -> VirtAddr {
        VirtAddr::from_usize(addr.as_usize())
    }

    fn virt_to_phys(addr: VirtAddr) -> PhysAddr {
        PhysAddr::from_usize(addr.as_usize())
    }

    fn virtual_address_space() -> Result<VirtualAddressSpaceLayout, VirtualAddressSpaceError> {
        VirtualAddressSpaceLayout::try_new(
            VirtAddrRange::new(VirtAddr::from_usize(0), VirtAddr::from_usize(0)),
            VirtAddrRange::new(
                VirtAddr::from_usize(GIC_START),
                VirtAddr::from_usize(RAM_END),
            ),
        )
    }

    fn user_aspace_needs_kernel_mappings() -> bool {
        false
    }

    fn dcache_range(_op: DCacheOp, _addr: VirtAddr, _size: usize) {
        // Startup verifies that the identity-addressed image has its D-cache
        // disabled. DMA ownership only requires completing prior accesses.
        platform::arch::barrier::data_fence();
    }

    fn boot_stack_bounds(cpu_id: usize) -> (VirtAddr, usize) {
        assert_eq!(cpu_id, 0);
        unsafe extern "C" {
            static _boot_stack: u8;
            static _boot_stack_top: u8;
        }
        let start = &raw const _boot_stack as usize;
        let end = &raw const _boot_stack_top as usize;
        (VirtAddr::from_usize(start), end - start)
    }
}

#[cfg(target_arch = "aarch64")]
fn translation_control() -> usize {
    let value: usize;
    // SAFETY: the board hands off in EL1 with system-register access.
    unsafe { asm!("mrs {value}, sctlr_el1", value = out(reg) value, options(nostack)) };
    value
}

#[cfg(target_arch = "arm")]
fn translation_control() -> usize {
    let value: usize;
    // SAFETY: SVC mode may read SCTLR.
    unsafe { asm!("mrc p15, 0, {value}, c1, c0, 0", value = out(reg) value, options(nostack)) };
    value
}

#[cfg(target_arch = "aarch64")]
fn psci(function: u32) -> ! {
    // SAFETY: the QEMU virt board advertises the PSCI HVC conduit.
    unsafe { asm!("hvc #0", inlateout("x0") function as usize => _, clobber_abi("C")) };
    power_call_returned()
}

#[cfg(target_arch = "arm")]
fn psci(function: u32) -> ! {
    // SAFETY: the PSCI HVC conduit uses integer registers. The soft-float
    // kernel does not expose VFP registers to this assembly boundary.
    unsafe {
        asm!(
            ".arch_extension virt",
            "hvc #0",
            inlateout("r0") function => _,
            lateout("r1") _,
            lateout("r2") _,
            lateout("r3") _,
            lateout("r12") _,
        );
    }
    power_call_returned()
}

fn power_call_returned() -> ! {
    platform::console::write_text_bytes(b"firmware returned from a PSCI power request\n");
    loop {
        platform::arch::interrupt::halt();
    }
}
