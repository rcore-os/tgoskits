// ESP32-S31（RV32）：PSRAM 与 CPU 区域恒等映射，低 1 GiB 留给用户进程。
// 内核虚拟区从 PSRAM 起始处开始；物理设备经 0x6000_0000 起的窗口别名访问，
// 这样内核虚拟区只需覆盖 [0x5000_0000, 0x8000_0000) 共 768 MiB，
// 避免 Sv32 下为 3 GiB 内核窗口预分配过多二级页表。
pub const PAGE_OFFSET: usize = 0;
pub const PERCPU_BASE: usize = 0;
/// 内核虚拟区起点，与内核镜像/PSRAM 的物理基址一致。
pub const KERNEL_BASE: usize = 0x5000_0000;
/// 内核虚拟区上界（不含）：覆盖 PSRAM 与设备别名窗口。
pub const ADDRESS_SPACE_END: usize = 0x8000_0000;
/// 设备物理窗口：0x1000_0000..0x3000_0000。
pub const IO_PADDR_BASE: usize = 0x1000_0000;
pub const IO_PADDR_END: usize = 0x3000_0000;
/// 设备虚拟窗口起点：物理窗口整体搬到 0x6000_0000。
pub const IO_VADDR_BASE: usize = 0x6000_0000;
