//! RISC-V hardware capability probes.

pub use super::privilege::supervisor::capability::has_hypervisor_extension;
#[cfg(all(target_pointer_width = "64", feature = "virtualization"))]
pub(crate) use super::privilege::supervisor::capability::read_hstateen0;
#[cfg(all(target_pointer_width = "64", feature = "virtualization"))]
pub use super::privilege::supervisor::capability::vector_register_bytes;
