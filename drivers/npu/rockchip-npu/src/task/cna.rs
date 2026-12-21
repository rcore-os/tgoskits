//! CNA and CORE descriptor layouts and register-command encodings.

/// Configuration for the CNA convolution engine within one NPU task.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct NpuCnaDesc {
    /// Enables the CNA engine for the task.
    pub enable: u8,
    /// Convolution mode in bits 0-3 of `CNA_CONV_CON1` (0x100C).
    pub conv_mode: u8,
    /// Input precision in bits 4-6 of `CNA_CONV_CON1` (0x100C).
    pub in_precision: u8,
    /// Processing precision in bits 7-9 of `CNA_CONV_CON1` (0x100C).
    pub proc_precision: u8,
    /// Kernel-group count in bits 16-23 of `CNA_CONV_CON2` (0x1010).
    pub kernel_groups: u8,
    /// Feature-grain count in bits 4-13 of `CNA_CONV_CON2` (0x1010).
    pub feature_grains: u16,
    /// Vertical convolution stride in bits 3-5 of `CNA_CONV_CON3` (0x1014).
    pub conv_y_stride: u8,
    /// Horizontal convolution stride in bits 0-2 of `CNA_CONV_CON3` (0x1014).
    pub conv_x_stride: u8,
    /// Input feature width in the upper half of `CNA_DATA_SIZE0` (0x1020).
    pub datain_width: u16,
    /// Input feature height in the lower half of `CNA_DATA_SIZE0` (0x1020).
    pub datain_height: u16,
    /// Input channel count packed into both halves of `CNA_DATA_SIZE1` (0x1024).
    pub datain_channel: u16,
    /// Output feature width in the low 11 bits of `CNA_DATA_SIZE2` (0x1028).
    pub dataout_width: u16,
    /// Atomic output-operation count written to `CNA_DATA_SIZE3` (0x102C).
    pub dataout_atomics: u32,
    /// Total weight payload size in bytes for `CNA_WEIGHT_SIZE0` (0x1030).
    pub weight_bytes: u32,
    /// Weight bytes per kernel for `CNA_WEIGHT_SIZE1` (0x1034).
    pub weight_bytes_per_kernel: u32,
    /// Kernel width in bits 24-28 of `CNA_WEIGHT_SIZE2` (0x1038).
    pub weight_width: u8,
    /// Kernel height in bits 16-20 of `CNA_WEIGHT_SIZE2` (0x1038).
    pub weight_height: u8,
    /// Kernel count in bits 0-13 of `CNA_WEIGHT_SIZE2` (0x1038).
    pub weight_kernels: u16,
    /// CBUF banks reserved for weights in `CNA_CBUF_CON0` (0x1040).
    pub weight_bank: u8,
    /// CBUF banks reserved for input features in `CNA_CBUF_CON0` (0x1040).
    pub data_bank: u8,
    /// Input CBUF entry count written to `CNA_CBUF_CON1` (0x1044).
    pub data_entries: u16,
    /// Input signedness bit in bit 3 of `CNA_CVT_CON0` (0x104C).
    pub data_sign: u8,
    /// Conversion type in bit 1 of `CNA_CVT_CON0` (0x104C).
    pub cvt_type: u8,
    /// Conversion-stage bypass in bit 0 of `CNA_CVT_CON0` (0x104C).
    pub cvt_bypass: u8,
    /// Conversion scale 0 in the upper half of `CNA_CVT_CON1` (0x1050).
    pub cvt_scale0: u16,
    /// Conversion scale 1 in the upper half of `CNA_CVT_CON2` (0x1054).
    pub cvt_scale1: u16,
    /// Conversion scale 2 in the upper half of `CNA_CVT_CON3` (0x1058).
    pub cvt_scale2: u16,
    /// Conversion scale 3 in the upper half of `CNA_CVT_CON4` (0x105C).
    pub cvt_scale3: u16,
    /// Fully-connected skip enable in `CNA_FC_CON0` (0x1060).
    pub fc_skip_en: u8,
    /// Feature data offset written to `CNA_FC_CON1` (0x1064).
    pub data_offset: u16,
    /// Left feature padding in bits 4-7 of `CNA_PAD_CON0` (0x1068).
    pub pad_left: u8,
    /// Top feature padding in bits 0-3 of `CNA_PAD_CON0` (0x1068).
    pub pad_top: u8,
    /// Device DMA base address of the input feature buffer (0x1070).
    pub feature_base_addr: u32,
    /// Weight offset written to `CNA_FC_CON2` (0x1074).
    pub weight_offset: u16,
    /// Weight burst length in bits 16-19 of `CNA_DMA_CON0` (0x1078).
    pub weight_burst_len: u8,
    /// Feature burst length in bits 0-3 of `CNA_DMA_CON0` (0x1078).
    pub data_burst_len: u8,
    /// Feature line stride written to `CNA_DMA_CON1` (0x107C).
    pub line_stride: u32,
    /// Feature surface stride written to `CNA_DMA_CON2` (0x1080).
    pub surf_stride: i32,
    /// DMA transfer width in the upper half of `CNA_FC_DATA_SIZE0` (0x1084).
    pub dma_width: u16,
    /// DMA transfer height in the lower half of `CNA_FC_DATA_SIZE0` (0x1084).
    pub dma_height: u16,
    /// DMA channel count written to `CNA_FC_DATA_SIZE1` (0x1088).
    pub dma_channel: u16,
    /// Device DMA address of compressed weights for `CNA_DCOMP_ADDR0` (0x1110).
    pub decompress_addr0: u32,
    /// Output feature height used to derive CORE output dimensions and atomics.
    pub dataout_height: u16,
}

/// Configuration for the shared CORE output stage of an NPU task.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct NpuCoreDesc {
    /// Processing precision in bits 8-10 of `CORE_MISC_CFG` (0x3010).
    pub proc_precision: u8,
    /// Quantization/dequantization enable in `CORE_MISC_CFG` (0x3010).
    pub qd_en: u8,
    /// Zero-based output height in the upper half of `CORE_DATAOUT_SIZE_0` (0x3014).
    pub dataout_height: u16,
    /// Zero-based output width in the lower half of `CORE_DATAOUT_SIZE_0` (0x3014).
    pub dataout_width: u16,
    /// Zero-based output channel count written to `CORE_DATAOUT_SIZE_1` (0x3018).
    pub dataout_channel: u16,
}

/// Program-counter source and command-size information for an NPU task.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct NpuPcDesc {
    /// Source address of the PC register-command stream (0x0010).
    pub pc_source_addr: u32,
    /// Number of register-command words in the PC stream (0x0014).
    pub pc_data_amount: u32,
}

/// Fixed-size encoded register-command payload for one CNA/CORE task.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NpuCnaCoreTask {
    /// 112 64-bit encoded register-command words.
    pub ops: [u64; 112],
}
