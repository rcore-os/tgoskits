//! TPU Driver for SG2002 (Cvitek)
//!
//! This is a no_std Rust implementation of the TPU hardware driver.
//! Ported from the original Linux kernel driver.

#![allow(dead_code)]

pub mod device;
pub mod error;
pub mod platform;
pub mod tdma;
pub mod tiu;
pub mod types;

pub use device::{Sg2002Tpu, TpuState, TpuSubmitPath};
pub use platform::TiuIrqCallback;

/// TDMA 物理基地址
pub const TDMA_PHYS_BASE: usize = 0x0C10_0000;

/// TIU 物理基地址
pub const TIU_PHYS_BASE: usize = 0x0C10_1000;

/// 默认超时时间 (毫秒)
pub const DEFAULT_TIMEOUT_MS: u64 = 60 * 1000;

/// DMA buffer 魔数
pub const TPU_DMABUF_HEADER_M: u16 = 0xB5B5;

/// Required DMA buffer alignment in bytes (4 KiB), matching `cvi_tpu_interface.c`.
pub const TPU_DMA_ALIGN: usize = 4096;

/// Maximum DMA address directly representable by the current TDMA programming.
///
/// `TDMA_ARRAYBASE0_H` / `TDMA_ARRAYBASE1_H` are written as zero and no high
/// registers are defined for array bases 2..=7; `TDMA_DES_BASE` and
/// `CpuSyncDesc` descriptor offsets are 32-bit fields.
pub const TPU_DMA_MAX_ADDR: u64 = u32::MAX as u64;

/// Returns the DMA constraints enforced for SG2002 TPU submissions.
pub fn tpu_dma_constraints() -> dma_api::DmaConstraints {
    dma_api::DmaConstraints::new(TPU_DMA_MAX_ADDR).with_align(TPU_DMA_ALIGN)
}
