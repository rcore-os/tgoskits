mod direct_dma;
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub(crate) mod handoff;

pub(crate) use direct_dma::install_builtin_direct_dma;
