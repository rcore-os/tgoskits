//! DPU descriptor layout and register-command encoding.

/// Configuration for the DPU output-processing stage of an NPU task.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct NpuDpuDesc {
    /// Burst length in bits 5-8 of `DPU_FEATURE_MODE_CFG` (0x400C).
    pub burst_len: u8,
    /// Convolution mode in bits 3-4 of `DPU_FEATURE_MODE_CFG` (0x400C).
    pub conv_mode: u8,
    /// Output mode in bits 1-2 of `DPU_FEATURE_MODE_CFG` (0x400C).
    pub output_mode: u8,
    /// Flying-mode bit in bit 0 of `DPU_FEATURE_MODE_CFG` (0x400C).
    pub flying_mode: u8,
    /// Output precision in bits 29-31 of `DPU_DATA_FORMAT` (0x4010).
    pub out_precision: u8,
    /// Input precision in bits 26-28 of `DPU_DATA_FORMAT` (0x4010).
    pub in_precision: u8,
    /// Processing precision in bits 0-2 of `DPU_DATA_FORMAT` (0x4010).
    pub proc_precision: u8,
    /// Device DMA base address of the output surface (0x4020).
    pub dst_base_addr: u32,
    /// Output surface stride in bits 4-31 of `DPU_DST_SURF_STRIDE` (0x4024).
    pub dst_surf_stride: u32,
    /// Output data-cube width in bits 0-12 of `DPU_DATA_CUBE_WIDTH` (0x4030).
    pub width: u16,
    /// Output data-cube height in bits 0-12 of `DPU_DATA_CUBE_HEIGHT` (0x4034).
    pub height: u16,
    /// Output channel count written to both halves of `DPU_DATA_CUBE_CHANNEL` (0x403C).
    pub channel: u16,
    /// Bypass flag for the DPU BS stage in `DPU_BS_CFG` (0x4040).
    pub bs_bypass: u8,
    /// Bypass flag for the BS ALU stage in `DPU_BS_CFG` (0x4040).
    pub bs_alu_bypass: u8,
    /// Bypass flag for the BS multiplier stage in `DPU_BS_CFG` (0x4040).
    pub bs_mul_bypass: u8,
    /// Bypass flag for the BS ReLU stage in `DPU_BS_CFG` (0x4040).
    pub bs_relu_bypass: u8,
    /// Bypass flag for the DPU OD path in `DPU_BS_OW_CFG` (0x4050).
    pub od_bypass: u8,
    /// Element-size selector 2 in bits 8-10 of `DPU_BS_OW_CFG` (0x4050).
    pub size_e_2: u8,
    /// Element-size selector 1 in bits 5-7 of `DPU_BS_OW_CFG` (0x4050).
    pub size_e_1: u8,
    /// Element-size selector 0 in bits 2-4 of `DPU_BS_OW_CFG` (0x4050).
    pub size_e_0: u8,
    /// Write-DMA channel count in `DPU_WDMA_SIZE_0` (0x4058).
    pub channel_wdma: u16,
    /// Write-DMA height in the upper half of `DPU_WDMA_SIZE_1` (0x405C).
    pub height_wdma: u16,
    /// Write-DMA width in the lower half of `DPU_WDMA_SIZE_1` (0x405C).
    pub width_wdma: u16,
    /// Bypass flag for the BN ReLU stage in `DPU_BN_CFG` (0x4060).
    pub bn_relu_bypass: u8,
    /// Bypass flag for the BN multiplier stage in `DPU_BN_CFG` (0x4060).
    pub bn_mul_bypass: u8,
    /// Bypass flag for the BN ALU stage in `DPU_BN_CFG` (0x4060).
    pub bn_alu_bypass: u8,
    /// Bypass flag for the DPU BN stage in `DPU_BN_CFG` (0x4060).
    pub bn_bypass: u8,
    /// Bypass flag for the DPU EW stage in `DPU_EW_CFG` (0x4070).
    pub ew_bypass: u8,
    /// Bypass flag for the EW operation stage in `DPU_EW_CFG` (0x4070).
    pub ew_op_bypass: u8,
    /// Bypass flag for the EW LUT stage in `DPU_EW_CFG` (0x4070).
    pub ew_lut_bypass: u8,
    /// Bypass flag for the EW operation-conversion stage in `DPU_EW_CFG` (0x4070).
    pub ew_op_cvt_bypass: u8,
    /// Bypass flag for the EW ReLU stage in `DPU_EW_CFG` (0x4070).
    pub ew_relu_bypass: u8,
    /// Enables FP32-to-FP16 output conversion in `DPU_OUT_CVT_SCALE` (0x4084).
    pub fp32tofp16_en: u8,
    /// Output conversion scale in `DPU_OUT_CVT_SCALE` (0x4084).
    pub out_cvt_scale: u16,
    /// Surface address increment in bits 4-31 of `DPU_SURFACE_ADD` (0x40C0).
    pub surf_add: u32,
}
