// ESP32-S31（RV32）：内核镜像、PSRAM 与 CPU 区域都是恒等映射，
// 低 1 GiB 留给用户进程（旧基线 axplat 的 kernel-base-paddr == vaddr 方案）。
pub const PAGE_OFFSET: usize = 0;
pub const PERCPU_BASE: usize = 0;
