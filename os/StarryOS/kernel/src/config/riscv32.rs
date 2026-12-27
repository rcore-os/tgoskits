//! ESP32-S31 (Sv32, 1.5 GiB user space) user-address policy.

/// The size of the kernel stack.
pub const KERNEL_STACK_SIZE: usize = 0x2_0000;

/// The base address of the user space.
pub const USER_SPACE_BASE: usize = 0x1000;
/// The size of the user space. The platform user end is 0x6000_0000.
pub const USER_SPACE_MAX_SIZE: usize = 0x5fff_f000;

/// The highest address of the user stack.
pub const USER_STACK_TOP_MAX: usize = 0x6000_0000;
/// The size of the user stack.
pub const USER_STACK_SIZE: usize = 0x80_0000;

/// The lowest address of the user heap.
pub const USER_HEAP_BASE: usize = 0x4000_0000;
/// The size of the user heap.
pub const USER_HEAP_SIZE: usize = 0x1_0000;
/// The maximum size of the user heap (for brk expansion).
pub const USER_HEAP_SIZE_MAX: usize = 0x1000_0000;

/// The address of signal trampoline, below the initial stack VMA.
pub const SIGNAL_TRAMPOLINE: usize = 0x5f00_0000;
