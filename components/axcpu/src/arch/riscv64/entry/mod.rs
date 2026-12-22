//! Boot and guest entries share the current CPU register layout.

pub(crate) mod boot;
#[cfg(all(feature = "virtualization", target_arch = "riscv64"))]
mod guest;
#[cfg(all(feature = "virtualization", target_arch = "riscv64"))]
pub use guest::enter_guest;
