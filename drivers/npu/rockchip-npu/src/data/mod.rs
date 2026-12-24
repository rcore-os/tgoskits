//! Platform capability data and interrupt descriptors for Rockchip NPUs.

use core::fmt::Debug;

use crate::{Rknpu, RknpuError, RknpuType};

/// Returns a mask with the lowest `n` bits set.
/// Mirrors the C macro: (((n) == 64) ? ~0ULL : ((1ULL<<(n))-1))
pub(crate) const fn dma_bit_mask(n: u32) -> u64 {
    if n >= 64 {
        u64::MAX
    } else {
        (1u64 << n) - 1u64
    }
}

/// Register offsets for one RKNPU read/write amount-statistics block.
#[derive(Copy, Clone, Debug, Default)]
pub struct RknpuAmountData {
    /// MMIO byte offset of the write-only control that clears all counters.
    pub offset_clr_all: u16,
    /// MMIO byte offset of the device-write amount counter.
    pub offset_dt_wr: u16,
    /// MMIO byte offset of the device-read amount counter.
    pub offset_dt_rd: u16,
    /// MMIO byte offset of the weight-read amount counter.
    pub offset_wt_rd: u16,
}

type RknpuInitFn = fn(&mut dyn core::any::Any) -> Result<(), RknpuError>;

/// Per-SoC register constants and capability limits used by the driver.
#[derive(Debug, Clone)]
pub struct RknpuData {
    /// Platform MMIO address of the bandwidth-priority control block.
    pub bw_priority_addr: u32,
    /// Length of the bandwidth-priority register block.
    pub bw_priority_length: u32,
    /// Bitmask of physical-address bits accepted by the NPU DMA master.
    pub dma_mask: u64,
    /// Divisor applied to `regcfg_amount` before programming the PC register count.
    pub pc_data_amount_scale: u32,
    /// Low bit count for the task number and shift for control bits in `PC_TASK_CONTROL`.
    pub pc_task_number_bits: u32,
    /// Mask covering the task-count field in `PC_TASK_CONTROL`.
    pub pc_task_number_mask: u32,
    /// Byte offset of the task-status register within the PC block.
    pub pc_task_status_offset: u32,
    /// Nonzero when counter clearing must first write the PC data address.
    pub pc_dma_ctrl: u32,
    /// Physical base address of the NPU internal SRAM/NBUF, or zero if absent.
    pub nbuf_phyaddr: u64,
    /// Size in bytes of the NPU internal SRAM/NBUF reported to callers.
    pub nbuf_size: u64,
    /// Maximum number of tasks accepted in one hardware submission.
    pub max_submit_number: u64,
    /// Bitmask of NPU cores present on the SoC (bit 0 is core 0).
    pub core_mask: u32,
    /// Per-core interrupt descriptors in core-index order.
    pub irqs: &'static [NpuIrq],
    /// Pointer to top-level amount data (opaque).
    pub amount_top: Option<RknpuAmountData>,
    /// Pointer to per-core amount data (opaque).
    pub amount_core: Option<RknpuAmountData>,
    /// Platform-specific state initialization function
    pub state_init: Option<RknpuInitFn>,
    /// Cache scatter-gather table initialization
    pub cache_sgt_init: Option<RknpuInitFn>,
}

impl RknpuData {
    /// Builds the register constants and capability limits for `ty`.
    pub fn new(ty: RknpuType) -> Self {
        match ty {
            RknpuType::Rk3588 => Self::new_3588(),
        }
    }

    fn new_3588() -> Self {
        Self {
            bw_priority_addr: 0x0,
            bw_priority_length: 0x0,
            dma_mask: dma_bit_mask(40),
            pc_data_amount_scale: 2,
            pc_task_number_bits: 12,
            pc_task_number_mask: 0xfff,
            pc_task_status_offset: 0x3c,
            pc_dma_ctrl: 0,
            irqs: RK3588_IRQS,
            nbuf_phyaddr: 0,
            nbuf_size: 0,
            max_submit_number: (1u64 << 12) - 1u64,
            core_mask: 0x7,
            amount_top: None,
            amount_core: None,
            state_init: None,
            cache_sgt_init: None,
        }
    }
}

const RK3588_IRQS: &[NpuIrq] = &[
    NpuIrq {
        name: "npu0_irq",
        irq_hdl: |_, _| None,
    },
    NpuIrq {
        name: "npu1_irq",
        irq_hdl: |_, _| None,
    },
    NpuIrq {
        name: "npu2_irq",
        irq_hdl: |_, _| None,
    },
];

/// Description of one NPU interrupt line.
pub struct NpuIrq {
    /// Platform-facing interrupt name used for registration and diagnostics.
    pub name: &'static str,
    /// Handler called with `(device, irq)` when the line fires; `Some(())` means handled.
    pub irq_hdl: fn(&mut Rknpu, irq: usize) -> Option<()>,
}

impl Debug for NpuIrq {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NpuIrq").field("name", &self.name).finish()
    }
}
