//! CNA convolution-engine register definitions.

use tock_registers::{
    register_structs,
    registers::{ReadOnly, ReadWrite},
};

register_structs! {
    /// Memory-mapped CNA convolution-engine registers.
    #[allow(non_snake_case)]
    pub CnaRegs {
        /// Read-only CNA scheduler status.
        (0x0000 => pub s_status: ReadOnly<u32>),
        /// Scheduler pointer into the CNA command sequence.
        (0x0004 => pub s_pointer: ReadWrite<u32>),
        /// Enables CNA engine execution.
        (0x0008 => pub operation_enable: ReadWrite<u32>),
        /// Convolution mode, input precision, and processing precision.
        (0x000C => pub conv_con1: ReadWrite<u32>),
        /// Kernel-group count and feature-grain count.
        (0x0010 => pub conv_con2: ReadWrite<u32>),
        /// Horizontal and vertical convolution strides.
        (0x0014 => pub conv_con3: ReadWrite<u32>),
        (0x0018 => _reserved0),
        /// Input feature width and height.
        (0x0020 => pub data_size0: ReadWrite<u32>),
        /// Input feature channel count in both packed channel fields.
        (0x0024 => pub data_size1: ReadWrite<u32>),
        /// Output feature width.
        (0x0028 => pub data_size2: ReadWrite<u32>),
        /// Number of output features processed atomically.
        (0x002C => pub data_size3: ReadWrite<u32>),
        /// Total weight payload size in bytes.
        (0x0030 => pub weight_size0: ReadWrite<u32>),
        /// Weight payload size in bytes per kernel.
        (0x0034 => pub weight_size1: ReadWrite<u32>),
        /// Kernel width, height, and kernel count.
        (0x0038 => pub weight_size2: ReadWrite<u32>),
        (0x003C => _reserved1),
        /// CBUF bank allocation for weights and feature data.
        (0x0040 => pub cbuf_con0: ReadWrite<u32>),
        /// Number of feature-data entries buffered in CBUF.
        (0x0044 => pub cbuf_con1: ReadWrite<u32>),
        (0x0048 => _reserved2),
        /// Input signedness and data-conversion controls.
        (0x004C => pub cvt_con0: ReadWrite<u32>),
        /// Conversion scale 0.
        (0x0050 => pub cvt_con1: ReadWrite<u32>),
        /// Conversion scale 1.
        (0x0054 => pub cvt_con2: ReadWrite<u32>),
        /// Conversion scale 2.
        (0x0058 => pub cvt_con3: ReadWrite<u32>),
        /// Conversion scale 3.
        (0x005C => pub cvt_con4: ReadWrite<u32>),
        /// Fully-connected mode controls, including skip enable.
        (0x0060 => pub fc_con0: ReadWrite<u32>),
        /// Feature data offset for fully-connected operations.
        (0x0064 => pub fc_con1: ReadWrite<u32>),
        /// Left and top feature padding values.
        (0x0068 => pub pad_con0: ReadWrite<u32>),
        /// Device DMA base address of the input feature buffer.
        (0x006C => pub feature_data_addr: ReadWrite<u32>),
        /// Weight offset for fully-connected operations.
        (0x0070 => pub fc_con2: ReadWrite<u32>),
        /// Feature and weight burst lengths for CNA DMA.
        (0x0074 => pub dma_con0: ReadWrite<u32>),
        /// Feature line stride for CNA DMA.
        (0x0078 => pub dma_con1: ReadWrite<u32>),
        /// Feature surface stride for CNA DMA.
        (0x007C => pub dma_con2: ReadWrite<u32>),
        /// DMA transfer width and height.
        (0x0080 => pub fc_data_size0: ReadWrite<u32>),
        /// DMA transfer channel count.
        (0x0084 => pub fc_data_size1: ReadWrite<u32>),
        (0x0088 => _reserved3),
        /// CNA clock-gating control.
        (0x0090 => pub clk_gate: ReadWrite<u32>),
        (0x0094 => _reserved4),
        /// Control register for compressed-weight decompression.
        (0x0100 => pub dcomp_ctrl: ReadWrite<u32>),
        /// Register-number field for the compressed-weight decompressor.
        (0x0104 => pub dcomp_regnum: ReadWrite<u32>),
        (0x0108 => _reserved5),
        /// Device DMA address of compressed weights.
        (0x0110 => pub dcomp_addr0: ReadWrite<u32>),
        (0x0114 => _reserved6),
        /// Compressed-data amount word 0 for the decompression engine.
        (0x0140 => pub dcomp_amount0: ReadWrite<u32>),
        /// Compressed-data amount word 1 for the decompression engine.
        (0x0144 => pub dcomp_amount1: ReadWrite<u32>),
        /// Compressed-data amount word 2 for the decompression engine.
        (0x0148 => pub dcomp_amount2: ReadWrite<u32>),
        /// Compressed-data amount word 3 for the decompression engine.
        (0x014C => pub dcomp_amount3: ReadWrite<u32>),
        /// Compressed-data amount word 4 for the decompression engine.
        (0x0150 => pub dcomp_amount4: ReadWrite<u32>),
        /// Compressed-data amount word 5 for the decompression engine.
        (0x0154 => pub dcomp_amount5: ReadWrite<u32>),
        /// Compressed-data amount word 6 for the decompression engine.
        (0x0158 => pub dcomp_amount6: ReadWrite<u32>),
        /// Compressed-data amount word 7 for the decompression engine.
        (0x015C => pub dcomp_amount7: ReadWrite<u32>),
        /// Compressed-data amount word 8 for the decompression engine.
        (0x0160 => pub dcomp_amount8: ReadWrite<u32>),
        /// Compressed-data amount word 9 for the decompression engine.
        (0x0164 => pub dcomp_amount9: ReadWrite<u32>),
        /// Compressed-data amount word 10 for the decompression engine.
        (0x0168 => pub dcomp_amount10: ReadWrite<u32>),
        /// Compressed-data amount word 11 for the decompression engine.
        (0x016C => pub dcomp_amount11: ReadWrite<u32>),
        /// Compressed-data amount word 12 for the decompression engine.
        (0x0170 => pub dcomp_amount12: ReadWrite<u32>),
        /// Compressed-data amount word 13 for the decompression engine.
        (0x0174 => pub dcomp_amount13: ReadWrite<u32>),
        /// Compressed-data amount word 14 for the decompression engine.
        (0x0178 => pub dcomp_amount14: ReadWrite<u32>),
        /// Compressed-data amount word 15 for the decompression engine.
        (0x017C => pub dcomp_amount15: ReadWrite<u32>),
        /// Additional conversion control register.
        (0x0180 => pub cvt_con5: ReadWrite<u32>),
        /// Additional padding control register.
        (0x0184 => pub pad_con1: ReadWrite<u32>),
        (0x0188 => @END),
    }
}
