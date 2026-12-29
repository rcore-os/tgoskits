//! Boot and guest entries share the current CPU register layout.

pub(crate) mod boot;

#[cfg(all(target_pointer_width = "64", feature = "virtualization"))]
pub use super::riscv64::enter_guest;
