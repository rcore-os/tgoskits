#[macro_use]
mod _macros;

mod addrspace;
mod boot;
pub(crate) mod console;
mod entry;
pub(crate) mod irq;
mod paging;
mod pte;
pub use pte::{Entry, Generic};
mod relocate;
pub(crate) mod sbi;
mod trap;

use core::ops::Range;

pub(crate) use entry::_secondary_entry;
pub use relocate::apply as relocate;

use crate::{
    ArchTrait, DCacheOp, SystimerArch,
    boot_cell::BootCell,
    mem::{MemoryDescriptor, MemoryType, PageTableInfo, add_memory_descriptor, mmu},
    power::CpuOnError,
};
#[cfg(any(uspace, hv))]
use crate::{mem::__kimage_va_to_pa, smp::cpu_area_virtual_region};

/// ESP32-S31 的机器定时器时基；加载器与 OpenSBI 都报告 320 MHz。
const DEFAULT_TIMEBASE_FREQ: usize = 320_000_000;
/// Sv32 下低 1 GiB 是用户空间，内核窗口从 0x4000_0000 起。
const USER_SPACE_SIZE: usize = 1usize << 30;

/// 内核可管理的 PSRAM。0x50E8_0000 起是固件堆，OpenSBI 装在 0x50F0_0000。
pub(crate) const BOARD_RAM: Range<usize> = 0x5000_0000..0x50E8_0000;
/// The loader copies a contiguous window. Reserve the 2172 KiB rootfs and its trailing page.
pub(crate) const BOARD_INITRAMFS: Range<usize> = 0x508e_0000..0x50B0_0000;
/// 映射设备窗口的虚拟基址：`__io(paddr) = paddr - 0x1000_0000 + 0x6000_0000`。
const _: () = assert!(addrspace::IO_VADDR_BASE == 0x6000_0000);

/// 无设备树时由 someboot 静态登记的本板设备窗口。
///
/// 与旧基线 `axconfig.toml` 的 `mmio-ranges` 一致；这些范围同时以
/// `__io` 别名映射进启动页表，somehal 的 CLIC/矩阵代码直接按别名访问。
const BOARD_MMIO: &[Range<usize>] = &[
    0x10a0_0000..0x10a2_0000, // S-mode CLIC（每中断寄存器在 +0x1000）
    0x2034_3000..0x2034_4000, // AHB GDMA
    0x2035_0000..0x2035_4000, // EMAC MAC + MDIO
    0x2035_9000..0x2035_a000, // EMAC 时钟/复位
    0x2038_7000..0x2038_8000, // I2S0
    0x2038_a000..0x2038_b000, // UART0
    0x2058_2000..0x2058_4000, // IO MUX + GPIO
    0x2058_5000..0x2058_6000, // 中断矩阵（两个 hart 各 0x800）
    0x2058_6000..0x2058_7000, // HP_SYS 核间门铃
    0x2058_7000..0x2058_8000, // HP_SYS CLKRST
    0x2058_8000..0x2058_9000, // CNNT pad 选择
    0x2058_9000..0x2058_a000, // I2S0 MCLK pad gate
    0x2070_1000..0x2070_2000, // LP_AONCLKRST
    0x2f04_0000..0x2f04_e000, // 内部 SRAM DMA 池
];

static TIMEBASE_FREQ: BootCell<usize> = BootCell::new(DEFAULT_TIMEBASE_FREQ);

/// 本板的全部 hart，启动 hart 在前。
pub(crate) fn static_cpu_ids(boot: usize) -> impl Iterator<Item = usize> {
    core::iter::once(boot).chain([0usize, 1].into_iter().filter(move |&id| id != boot))
}

/// 静态设备窗口的物理范围。
pub(crate) fn static_mmio_ranges() -> impl Iterator<Item = Range<usize>> {
    BOARD_MMIO.iter().cloned()
}

/// 无设备树时登记整块板级资源。
pub(crate) fn add_static_memory_map() {
    add_memory_descriptor(MemoryDescriptor::new_with_range(
        BOARD_RAM.clone(),
        MemoryType::Free,
    ))
    .expect("static board RAM must fit the boot memory map");
    // 预留给加载器放在 PSRAM 中的 ext2 根盘，启动分配器与内核堆都不得覆盖它。
    add_memory_descriptor(MemoryDescriptor::new_with_range(
        BOARD_INITRAMFS.clone(),
        MemoryType::Reserved,
    ))
    .expect("static root filesystem reservation must fit into board RAM");
    for range in BOARD_MMIO {
        add_memory_descriptor(MemoryDescriptor::new_with_range(
            range.clone(),
            MemoryType::Mmio,
        ))
        .expect("static MMIO window must fit the boot memory map");
    }
}

fn initialize_timebase() {
    let frequency = sbi::detect_timebase_frequency()
        .filter(|&value| value != 0)
        .unwrap_or(DEFAULT_TIMEBASE_FREQ);
    // SAFETY: the primary reads the final FDT before starting any secondary.
    unsafe { TIMEBASE_FREQ.update(|saved| *saved = frequency) };
}

pub struct Arch;

impl ArchTrait for Arch {
    type P = Generic;
    type Console = console::Console;

    fn _va(paddr: usize) -> *mut u8 {
        (paddr + addrspace::PAGE_OFFSET) as *mut u8
    }

    fn _io(paddr: usize) -> *mut u8 {
        // 设备别名窗口：物理 0x1000_0000..0x3000_0000 搬到 0x6000_0000 起。
        if (addrspace::IO_PADDR_BASE..addrspace::IO_PADDR_END).contains(&paddr) {
            (paddr - addrspace::IO_PADDR_BASE + addrspace::IO_VADDR_BASE) as *mut u8
        } else {
            (paddr + addrspace::PAGE_OFFSET) as *mut u8
        }
    }

    fn ioremap_device(addr: usize, size: usize) -> Option<*mut u8> {
        let end = addr.checked_add(size)?;
        BOARD_MMIO
            .iter()
            .any(|range| addr >= range.start && end <= range.end)
            .then(|| Self::_io(addr))
    }

    fn cpu_area_phys_to_virt(paddr: usize) -> *mut u8 {
        (paddr + addrspace::PERCPU_BASE) as *mut u8
    }

    fn cpu_current_hartid() -> usize {
        boot::current().hart_id()
    }

    fn jump_to(entry: usize, sp: usize) -> ! {
        // SAFETY: the boot owner retains the mapped entry and exclusive stack.
        unsafe { ax_cpu::boot::jump_to(0, sp.into(), entry.into()) }
    }

    fn per_cpu_trap_init(_is_primary: bool) {
        trap::setup();
    }

    fn trap_addr() -> usize {
        trap::trap_addr()
    }

    fn virt_to_phys(vaddr: *const u8) -> usize {
        let vaddr = vaddr as usize;
        // 设备别名窗口先还原成物理地址。
        if (addrspace::IO_VADDR_BASE
            ..addrspace::IO_VADDR_BASE + (addrspace::IO_PADDR_END - addrspace::IO_PADDR_BASE))
            .contains(&vaddr)
        {
            return vaddr - addrspace::IO_VADDR_BASE + addrspace::IO_PADDR_BASE;
        }
        #[cfg(any(uspace, hv))]
        {
            if mmu::is_kernel_relocated() {
                if cpu_area_virtual_region().contains(&vaddr) {
                    return vaddr - addrspace::PERCPU_BASE;
                }
                if vaddr >= crate::consts::VM_LOAD_ADDRESS {
                    return __kimage_va_to_pa(vaddr as *const u8);
                }
                if vaddr >= addrspace::PAGE_OFFSET {
                    return vaddr - addrspace::PAGE_OFFSET;
                }
            }
        }
        vaddr
    }

    fn virtual_address_space()
    -> Result<crate::mem::VirtualAddressSpaceLayout, crate::mem::VirtualAddressSpaceError> {
        crate::mem::VirtualAddressSpaceLayout::try_new(
            crate::mem::configured_user_space(USER_SPACE_SIZE),
            addrspace::KERNEL_BASE..addrspace::ADDRESS_SPACE_END,
        )
    }

    fn is_mmu_enabled() -> bool {
        current_satp_mode() != 0
    }

    fn kernel_page_table() -> PageTableInfo {
        current_page_table()
    }

    fn set_kernel_page_table(val: PageTableInfo) {
        if mmu::is_mmu_enabled() {
            write_satp(val.addr);
        }
    }

    #[cfg(uspace)]
    fn user_page_table() -> PageTableInfo {
        PageTableInfo { asid: 0, addr: 0 }
    }

    #[cfg(uspace)]
    fn set_user_page_table(_val: PageTableInfo) {}

    fn shutdown() -> ! {
        let _ = sbi::system_reset_shutdown();
        loop {
            ax_cpu::interrupt::wait_for_irqs();
        }
    }

    fn reset() -> ! {
        let _ = sbi::system_reset_reboot();
        loop {
            ax_cpu::interrupt::wait_for_irqs();
        }
    }

    fn secondary_entry_fn_address() -> *const () {
        _secondary_entry as *const ()
    }

    unsafe fn kick_secondary_cpu(
        hartid: usize,
        entry: usize,
        arg: usize,
        _clock: (),
    ) -> Result<(), CpuOnError> {
        match sbi::hart_start(hartid, entry, arg) {
            Ok(()) => Ok(()),
            Err(sbi::HartStartError::AlreadyAvailable | sbi::HartStartError::AlreadyStarted) => {
                Err(CpuOnError::AlreadyOn)
            }
            Err(sbi::HartStartError::InvalidParam | sbi::HartStartError::InvalidAddress) => {
                Err(CpuOnError::InvalidParameters)
            }
            Err(sbi::HartStartError::NotSupported) => Err(CpuOnError::NotSupported),
            Err(sbi::HartStartError::Failed(err)) => Err(CpuOnError::Other(anyhow::anyhow!(
                "hart_start failed: {err:?}"
            ))),
        }
    }

    fn systimer_tick() -> usize {
        Self::systimer_tick64() as usize
    }

    fn systimer_tick64() -> u64 {
        // The 320 MHz counter crosses a 32-bit word every 13.42 seconds.
        // Keep both halves for elapsed time and the SBI TIME comparator.
        ax_cpu::timer::read_counter()
    }

    fn dcache_range(op: DCacheOp, addr: usize, size: usize) {
        #[cfg(feature = "thead-mae")]
        {
            thead_dcache_range(op, addr, size);
        }
        #[cfg(not(feature = "thead-mae"))]
        {
            let _ = (op, addr, size);
            riscv_dma_fence();
        }
    }
}

/// S 模式 CLIC 的本地定时器输入号；固件已配置属性与路由。
const TIMER_CLIC_INPUT: usize = 5;

/// 开关当前 hart 的 CLIC 输入使能位（`clicintie`，每中断寄存器 +1 字节）。
///
/// 该板没有实现传统的 `sie`/`sip` CSR，访问会触发非法指令异常，因此
/// 定时器中断只能通过 CLIC 的每输入使能位控制。
fn clic_input_enable(input: usize, enabled: bool) {
    let addr = clic_input_ie_addr(input);
    // SAFETY: CLIC 的每 hart 窗口固定映射，写单字节使能位不影响其它输入。
    unsafe { core::ptr::write_volatile(addr as *mut u8, enabled as u8) }
}

fn clic_input_enabled(input: usize) -> bool {
    let addr = clic_input_ie_addr(input);
    // SAFETY: 同上，只读本 hart 的 CLIC 使能位。
    unsafe { core::ptr::read_volatile(addr as *const u8) != 0 }
}

fn clic_input_ie_addr(input: usize) -> usize {
    const CLIC_PADDR: usize = 0x10a0_0000;
    const CLIC_CTRL_OFFSET: usize = 0x1000;
    const CLIC_INT_STRIDE: usize = 4;
    const INT_IE: usize = 1;
    crate::mem::__io(CLIC_PADDR) as usize + CLIC_CTRL_OFFSET + input * CLIC_INT_STRIDE + INT_IE
}

impl SystimerArch for Arch {
    fn systimer_freq() -> usize {
        *TIMEBASE_FREQ
    }

    fn systimer_stability() -> crate::timer::CounterStability {
        // The time CSR is a hart-local view of the platform-wide real-time
        // counter advertised by the firmware timebase.
        crate::timer::CounterStability::Stable
    }

    fn systimer_irq_id() -> crate::irq::IrqId {
        irq::systimer_irq()
    }

    fn systimer_enable() {
        // Only bring the timer source into a known idle state here.
        // IRQ masking/unmasking is controlled separately by the timer core.
        Self::systimer_irq_disable();
        let _ = sbi::set_timer(u64::MAX);
    }

    fn systimer_irq_enable() {
        clic_input_enable(TIMER_CLIC_INPUT, true);
    }
    fn systimer_irq_disable() {
        clic_input_enable(TIMER_CLIC_INPUT, false);
    }
    fn systimer_irq_is_enabled() -> bool {
        clic_input_enabled(TIMER_CLIC_INPUT)
    }

    fn systimer_set_deadline(deadline_ticks: u64) {
        let now = Self::systimer_tick64();
        let next = crate::timer::next_cpu_timer_deadline(now, deadline_ticks);
        let _ = sbi::set_timer(next);
    }

    fn systimer_requires_irq_quiesce() -> bool {
        false
    }

    fn systimer_cancel_oneshot() {
        Self::systimer_irq_disable();
        let _ = sbi::set_timer(crate::timer::riscv64_interval::stopped_deadline());
    }
}

#[cfg(feature = "thead-mae")]
fn thead_dcache_range(op: DCacheOp, vaddr: usize, size: usize) {
    use ax_cpu::cache::{PhysicalCacheRange, TheadDataCacheOperation};
    let paddr = Arch::virt_to_phys(vaddr as *const u8);
    let range = PhysicalCacheRange::new(paddr.into(), size).expect("DMA physical range wraps");
    if matches!(op, DCacheOp::Clean | DCacheOp::CleanInvalidate) {
        riscv_dma_fence();
    }
    let operation = if matches!(op, DCacheOp::Clean) {
        TheadDataCacheOperation::Clean
    } else {
        TheadDataCacheOperation::CleanInvalidate
    };
    // SAFETY: the platform selected T-Head support and retains the mapped DMA
    // buffer's physical lines until the surrounding direction fences complete.
    unsafe { ax_cpu::cache::maintain_thead_dcache(operation, range) };
    if matches!(op, DCacheOp::Invalidate | DCacheOp::CleanInvalidate) {
        riscv_dma_fence();
    }
}

fn riscv_dma_fence() {
    ax_cpu::barrier::data_fence();
}

pub(crate) fn disable_local_irqs() {
    ax_cpu::interrupt::disable_irqs();
}

pub(crate) fn current_page_table() -> PageTableInfo {
    let satp = ax_cpu::mmu::read_satp();
    let addr = if satp.mode() == ax_cpu::mmu::SatpMode::Bare {
        mmu::boot_table_addr()
    } else {
        satp.ppn() << 12
    };
    PageTableInfo {
        asid: satp.asid(),
        addr,
    }
}

fn current_satp_mode() -> usize {
    ax_cpu::mmu::read_satp().mode() as usize
}

pub(crate) fn write_satp(root_paddr: usize) {
    // SAFETY: boot retains the Sv39 root and executing mappings on this hart.
    unsafe {
        ax_cpu::mmu::install_page_table(
            ax_cpu::mmu::SatpMode::Sv32,
            ax_cpu::mmu::HardwareAddressSpace::new(root_paddr.into(), 0),
        )
    };
}
