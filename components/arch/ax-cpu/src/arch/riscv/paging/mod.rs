//! RISC-V paging formats.

#[cfg(target_pointer_width = "32")]
#[path = "../riscv32/paging/stage1.rs"]
mod stage1;
#[cfg(target_pointer_width = "64")]
#[path = "../riscv64/paging/stage1.rs"]
mod stage1;

pub use stage1::{DescriptorFlags, Pte};
pub(crate) use stage1::{LEVEL_BITS, MAX_BLOCK_LEVEL, PAGE_SIZE};
