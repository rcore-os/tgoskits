//! DPU output-processing register definitions.

use tock_registers::{
    register_structs,
    registers::{ReadOnly, ReadWrite},
};

register_structs! {
    /// Memory-mapped DPU output-processing registers.
    #[allow(non_snake_case)]
    pub DpuRegs {
        /// Read-only DPU scheduler status.
        (0x0000 => pub s_status: ReadOnly<u32>),
        /// Scheduler pointer into the DPU command sequence.
        (0x0004 => pub s_pointer: ReadWrite<u32>),
        /// Enables DPU engine execution.
        (0x0008 => pub operation_enable: ReadWrite<u32>),
        /// Burst length, convolution mode, output mode, and flying mode.
        (0x000C => pub feature_mode_cfg: ReadWrite<u32>),
        /// Input, processing, and output data precision.
        (0x0010 => pub data_format: ReadWrite<u32>),
        /// Offset-pending control for DPU output processing.
        (0x0014 => pub offset_pend: ReadWrite<u32>),
        (0x0018 => _reserved0),
        /// Device DMA base address of the destination surface.
        (0x0020 => pub dst_base_addr: ReadWrite<u32>),
        /// Destination surface stride.
        (0x0024 => pub dst_surf_stride: ReadWrite<u32>),
        (0x0028 => _reserved1),
        /// Width of the DPU output data cube.
        (0x0030 => pub data_cube_width: ReadWrite<u32>),
        /// Height of the DPU output data cube.
        (0x0034 => pub data_cube_height: ReadWrite<u32>),
        /// Notch-address field used by DPU data-cube traversal.
        (0x0038 => pub data_cube_notch_addr: ReadWrite<u32>),
        /// Channel count of the DPU output data cube.
        (0x003C => pub data_cube_channel: ReadWrite<u32>),
        /// Bypass controls for the DPU BS stage.
        (0x0040 => pub bs_cfg: ReadWrite<u32>),
        /// Parameter word for the DPU BS ALU stage.
        (0x0044 => pub bs_alu_cfg: ReadWrite<u32>),
        /// Parameter word for the DPU BS multiplier stage.
        (0x0048 => pub bs_mul_cfg: ReadWrite<u32>),
        /// ReLU comparison value for the DPU BS stage.
        (0x004C => pub bs_relux_cmp_value: ReadWrite<u32>),
        /// Element-size selectors and OD bypass for the DPU BS stage.
        (0x0050 => pub bs_ow_cfg: ReadWrite<u32>),
        /// Operation value for the DPU BS output stage.
        (0x0054 => pub bs_ow_op: ReadWrite<u32>),
        /// Channel count of the DPU write-DMA transfer.
        (0x0058 => pub wdma_size0: ReadWrite<u32>),
        /// Width and height of the DPU write-DMA transfer.
        (0x005C => pub wdma_size1: ReadWrite<u32>),
        /// Bypass controls for the DPU BN stage.
        (0x0060 => pub bn_cfg: ReadWrite<u32>),
        /// Parameter word for the DPU BN ALU stage.
        (0x0064 => pub bn_alu_cfg: ReadWrite<u32>),
        /// Parameter word for the DPU BN multiplier stage.
        (0x0068 => pub bn_mul_cfg: ReadWrite<u32>),
        /// ReLU comparison value for the DPU BN stage.
        (0x006C => pub bn_relux_cmp_value: ReadWrite<u32>),
        /// Bypass controls for the DPU element-wise stage.
        (0x0070 => pub ew_cfg: ReadWrite<u32>),
        /// Conversion offset for the DPU element-wise stage.
        (0x0074 => pub ew_cvt_offset_value: ReadWrite<u32>),
        /// Conversion scale for the DPU element-wise stage.
        (0x0078 => pub ew_cvt_scale_value: ReadWrite<u32>),
        /// ReLU comparison value for the DPU element-wise stage.
        (0x007C => pub ew_relux_cmp_value: ReadWrite<u32>),
        /// Offset applied by the DPU output converter.
        (0x0080 => pub out_cvt_offset: ReadWrite<u32>),
        /// Scale and FP32-to-FP16 control for the DPU output converter.
        (0x0084 => pub out_cvt_scale: ReadWrite<u32>),
        /// Shift applied by the DPU output converter.
        (0x0088 => pub out_cvt_shift: ReadWrite<u32>),
        (0x008C => _reserved2),
        /// Operand word 0 consumed by the DPU element-wise stage.
        (0x0090 => pub ew_op_value0: ReadWrite<u32>),
        /// Operand word 1 consumed by the DPU element-wise stage.
        (0x0094 => pub ew_op_value1: ReadWrite<u32>),
        /// Operand word 2 consumed by the DPU element-wise stage.
        (0x0098 => pub ew_op_value2: ReadWrite<u32>),
        /// Operand word 3 consumed by the DPU element-wise stage.
        (0x009C => pub ew_op_value3: ReadWrite<u32>),
        /// Operand word 4 consumed by the DPU element-wise stage.
        (0x00A0 => pub ew_op_value4: ReadWrite<u32>),
        /// Operand word 5 consumed by the DPU element-wise stage.
        (0x00A4 => pub ew_op_value5: ReadWrite<u32>),
        /// Operand word 6 consumed by the DPU element-wise stage.
        (0x00A8 => pub ew_op_value6: ReadWrite<u32>),
        /// Operand word 7 consumed by the DPU element-wise stage.
        (0x00AC => pub ew_op_value7: ReadWrite<u32>),
        (0x00B0 => _reserved3),
        /// Adder applied to the output surface address.
        (0x00C0 => pub surface_add: ReadWrite<u32>),
        (0x00C4 => _reserved4),
        /// Control register for DPU lookup-table access.
        (0x0100 => pub lut_access_cfg: ReadWrite<u32>),
        /// Data register for DPU lookup-table access.
        (0x0104 => pub lut_access_data: ReadWrite<u32>),
        /// Lookup-table configuration register.
        (0x0108 => pub lut_cfg: ReadWrite<u32>),
        /// Lookup-table metadata register.
        (0x010C => pub lut_info: ReadWrite<u32>),
        /// Start input of the lookup-table LE segment.
        (0x0110 => pub lut_le_start: ReadWrite<u32>),
        /// End input of the lookup-table LE segment.
        (0x0114 => pub lut_le_end: ReadWrite<u32>),
        /// Start input of the lookup-table LO segment.
        (0x0118 => pub lut_lo_start: ReadWrite<u32>),
        /// End input of the lookup-table LO segment.
        (0x011C => pub lut_lo_end: ReadWrite<u32>),
        /// Slope scale for the lookup-table LE segment.
        (0x0120 => pub lut_le_slope_scale: ReadWrite<u32>),
        /// Slope shift for the lookup-table LE segment.
        (0x0124 => pub lut_le_slope_shift: ReadWrite<u32>),
        /// Slope scale for the lookup-table LO segment.
        (0x0128 => pub lut_lo_slope_scale: ReadWrite<u32>),
        /// Slope shift for the lookup-table LO segment.
        (0x012C => pub lut_lo_slope_shift: ReadWrite<u32>),
        (0x0130 => @END),
    }
}
