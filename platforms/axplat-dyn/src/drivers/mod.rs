mod bus_dma;
mod direct_dma;
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub(crate) mod handoff;

pub(crate) use bus_dma::install_builtin_bus_dma;
pub(crate) use direct_dma::install_builtin_direct_dma;
#[cfg(all(target_arch = "riscv64", not(feature = "thead-mae")))]
pub(crate) use direct_dma::is_enabled;
