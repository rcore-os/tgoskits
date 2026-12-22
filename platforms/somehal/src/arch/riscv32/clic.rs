//! ESP32-S31 监督者模式 CLIC 与中断矩阵访问。
//!
//! 该板没有 PLIC/AIA：外部中断由「中断矩阵 → CLIC 输入」两级路由，
//! 每个 hart 的矩阵块相隔 `0x800`，CLIC 的每中断寄存器从 `+0x1000` 起。
//! 所有 paddr 都经 `someboot::mem::__io` 转换，便于后续统一改 MMIO 窗口。

use someboot::mem::__io;

/// S-mode CLIC 窗口；每中断寄存器基址在 `+0x1000`。
const CLIC_PADDR: usize = 0x10a0_0000;
const CLIC_CTRL_OFFSET: usize = 0x1000;
const CLIC_INT_STRIDE: usize = 4;

const INT_IP: usize = 0;
const INT_IE: usize = 1;
const INT_ATTR: usize = 2;
const INT_CTL: usize = 3;

/// `clicintattr`：S 模式、水平触发。
const ATTR_MODE_S: u8 = 0x40;
const ATTR_TRIG_LEVEL: u8 = 0x00;
/// `clicintctl`：最高优先级（8 位中取 0xe0）。
const CTL_MAX: u8 = 0xe0;

/// CLIC 输入总数：16 个本地输入 + 32 个外部输入。
pub(super) const NR_IRQS: usize = 48;
/// 第一个外部 CLIC 输入。输入 16 固定分配给核间中断。
pub(super) const EXT_IRQ_BASE: usize = 17;

/// 中断矩阵，每个 hart 一块，hart 1 在 `0x2058_5800`、hart 0 在 `0x2058_5000`。
const INTMATRIX_PADDR: usize = 0x2058_5000;
const INTMATRIX_BLOCK_STRIDE: usize = 0x800;
const INTMATRIX_MAP_MASK: u32 = 0x3f;
/// 通道路由位；与旧基线保持一致，只置 0x100（水平透传），不置 0x200。
const INTMATRIX_PASS_LEVEL: u32 = 0x100;
/// 写路由时需清除的映射/类型位。
const INTMATRIX_CLEAR_MASK: u32 = INTMATRIX_MAP_MASK | 0x300;

/// HP_SYS 核间门铃：槽位 n 目标为物理 hart n。
const CPU_FROM_CPU_PADDR: usize = 0x2058_6010;
/// HP_SYS 核间中断在矩阵中的源号基数（槽 0/1 分别对应 hart 0/1）。
pub(super) const CPU_DOORBELL_SOURCE: usize = 65;

#[inline]
fn clic_base() -> usize {
    __io(CLIC_PADDR) as usize + CLIC_CTRL_OFFSET
}

#[inline]
fn clic_writeb(id: usize, byte_off: usize, value: u8) {
    // SAFETY: 同上，调用方负责 `id < NR_IRQS`。
    unsafe {
        core::ptr::write_volatile(
            (clic_base() + id * CLIC_INT_STRIDE + byte_off) as *mut u8,
            value,
        )
    }
}

/// 把矩阵源 `source` 路由到 `hart` 的 CLIC 输入 `id`。
pub(super) fn route(source: usize, id: usize, hart: usize) {
    let addr = INTMATRIX_PADDR + hart * INTMATRIX_BLOCK_STRIDE + source * 4;
    let reg = __io(addr) as *mut u32;
    // SAFETY: 矩阵块在该板固定映射；保留字写入不影响其它源。
    unsafe {
        let value = core::ptr::read_volatile(reg);
        let value = (value & !INTMATRIX_CLEAR_MASK)
            | (id as u32 & INTMATRIX_MAP_MASK)
            | INTMATRIX_PASS_LEVEL;
        core::ptr::write_volatile(reg, value);
    }
}

/// Slots 0/1 carry scheduler IPIs. Slots 2/3 carry timer notifications.
pub(super) fn set_doorbell(slot: usize, pending: bool) {
    assert!(slot < 4);
    let reg = __io(CPU_FROM_CPU_PADDR + slot * 4) as *mut u32;
    // SAFETY: HP_SYS has four aligned, permanently mapped 32-bit doorbells.
    // Order memory publication before MMIO and ack before consuming work.
    unsafe {
        if pending {
            core::arch::asm!("fence iorw, iorw", options(nostack));
        }
        core::ptr::write_volatile(reg, pending as u32);
        if !pending {
            core::arch::asm!("fence iorw, iorw", options(nostack));
        }
    }
}

pub(super) fn set_enabled(id: usize, enabled: bool) {
    if id < NR_IRQS {
        clic_writeb(id, INT_IE, enabled as u8);
    }
}

/// 打开一个外部输入：S 模式、水平触发、最高优先级。
pub(super) fn configure_external(id: usize) {
    clic_writeb(id, INT_IP, 0);
    clic_writeb(id, INT_ATTR, ATTR_MODE_S | ATTR_TRIG_LEVEL);
    clic_writeb(id, INT_CTL, CTL_MAX);
}

/// 初始化当前 hart 的本地 CLIC：门限、屏蔽位、IPI 路由。
///
/// 输入 5（S 定时器）由固件配置，这里只补开中断使能位；输入 16 用作
/// 核间门铃，必须在本 hart 的矩阵块里显式路由。
pub(super) fn init_local(hart: usize) {
    // SAFETY: `sintthresh` 只影响本 hart，此时全局中断仍关闭。
    unsafe {
        core::arch::asm!("csrw 0x147, zero"); // sintthresh = 0
    }

    // 除定时器输入外，先清掉所有本地输入的使能位。
    for id in 0..EXT_IRQ_BASE {
        if id != super::irq::TIMER_CLIC_ID {
            clic_writeb(id, INT_IE, 0);
        }
    }

    // 外部输入统一配置为 S 模式水平触发，默认关闭。
    for id in EXT_IRQ_BASE..NR_IRQS {
        configure_external(id);
        clic_writeb(id, INT_IE, 0);
    }

    // CPU 0 unmasks the comparator when it arms the first deadline.
    clic_writeb(super::irq::TIMER_CLIC_ID, INT_IE, 0);

    // 核间门铃：清挂起，路由到本 hart 的 CLIC 输入 16，再打开。
    set_doorbell(hart, false);
    route(CPU_DOORBELL_SOURCE + hart, super::irq::IPI_CLIC_ID, hart);
    clic_writeb(super::irq::IPI_CLIC_ID, INT_IP, 0);
    clic_writeb(
        super::irq::IPI_CLIC_ID,
        INT_ATTR,
        ATTR_MODE_S | ATTR_TRIG_LEVEL,
    );
    clic_writeb(super::irq::IPI_CLIC_ID, INT_CTL, CTL_MAX);
    clic_writeb(super::irq::IPI_CLIC_ID, INT_IE, 1);
}
