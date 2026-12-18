//! Architecture-specific configurations for RISC-V 32-bit (Sv32).

/// RV32 的 PSRAM 只有 14.5 MiB，内核镜像就占 8.7 MiB；过大的内核栈会让
/// 调度器在几 MiB 的堆上无法完成栈分配。内核服务线程栈帧普遍很小，取 32 KiB；
/// 用户线程的陷阱/系统调用路径（如 unshare/close_range 有 ~25 KiB 栈帧）仍需
/// 64 KiB，由 `USER_KERNEL_STACK_SIZE` 单独指定。
pub const KERNEL_STACK_SIZE: usize = 0x8000;

/// 用户线程进入内核时使用的内核栈大小。
pub const USER_KERNEL_STACK_SIZE: usize = 0x1_0000;

/// The base address of the user space.
pub const USER_SPACE_BASE: usize = 0x1000;
/// The size of the user space: `0x1000 .. 0x4000_0000`，1 GiB 以上留给内核窗口。
pub const USER_SPACE_MAX_SIZE: usize = 0x3fff_f000;

/// The highest address of the user stack.
pub const USER_STACK_TOP_MAX: usize = 0x4000_0000;
/// The size of the user stack.
pub const USER_STACK_SIZE: usize = 0x8_0000;

/// The lowest address of the user heap.
pub const USER_HEAP_BASE: usize = 0x2000_0000;
/// The size of the user heap.
pub const USER_HEAP_SIZE: usize = 0x1_0000;
/// The maximum size of the user heap (for brk expansion).
pub const USER_HEAP_SIZE_MAX: usize = 0x1000_0000;

/// The address of signal trampoline (placed at top of user heap).
pub const SIGNAL_TRAMPOLINE: usize = 0x3000_1000;
