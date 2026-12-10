//! Shared RISC-V backend and XLEN-specific implementations.

#[macro_use]
mod macros;

pub(crate) mod asm;
pub(crate) mod barrier;
pub(crate) mod boot;
pub(crate) mod cache;
pub(crate) mod interrupt;
pub(crate) mod local_state;
pub(crate) mod registers;

#[cfg(target_arch = "riscv32")]
pub(crate) mod riscv32;
#[cfg(target_arch = "riscv64")]
pub(crate) mod riscv64;

#[cfg(target_arch = "riscv32")]
pub(crate) use riscv32 as current;
#[cfg(target_arch = "riscv64")]
pub(crate) use riscv64 as current;
