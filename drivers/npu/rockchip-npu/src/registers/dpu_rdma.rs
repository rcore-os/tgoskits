//! DPU read-DMA register definitions.

use tock_registers::{
    register_structs,
    registers::{ReadOnly, ReadWrite},
};

register_structs! {
    /// Memory-mapped read-DMA registers used by the DPU.
    #[allow(non_snake_case)]
    pub DpuRdmaRegs {
        /// Read-only DPU read-DMA scheduler status.
        (0x0000 => pub s_status: ReadOnly<u32>),
        /// Scheduler pointer into the DPU read-DMA command sequence.
        (0x0004 => pub s_pointer: ReadWrite<u32>),
        /// Enables DPU read-DMA execution.
        (0x0008 => pub operation_enable: ReadWrite<u32>),
        (0x000C => _reserved0),
        /// Width of the DPU source data cube.
        (0x0010 => pub data_cube_width: ReadWrite<u32>),
        /// Height of the DPU source data cube.
        (0x0014 => pub data_cube_height: ReadWrite<u32>),
        /// Channel count of the DPU source data cube.
        (0x0018 => pub data_cube_channel: ReadWrite<u32>),
        /// Device DMA base address of the DPU source surface.
        (0x001C => pub src_base_addr: ReadWrite<u32>),
        /// Block-read DMA configuration for the source transfer.
        (0x0020 => pub brdma_cfg: ReadWrite<u32>),
        /// Source-DMA transfer configuration.
        (0x0024 => pub src_dma_cfg: ReadWrite<u32>),
        /// Surface-notch configuration for the DPU source tensor.
        (0x0028 => pub surf_notch: ReadWrite<u32>),
        /// Padding configuration for the DPU source transfer.
        (0x002C => pub pad_cfg: ReadWrite<u32>),
        /// Weight-access parameter for the DPU read-DMA engine.
        (0x0030 => pub weight: ReadWrite<u32>),
        /// Element-wise surface-notch configuration.
        (0x0034 => pub ew_surf_notch: ReadWrite<u32>),
        /// Feature/output mode and burst configuration for DPU read DMA.
        (0x0038 => pub feature_mode_cfg: ReadWrite<u32>),
        /// Extended source-DMA configuration.
        (0x003C => pub src_dma_cfg_ext: ReadWrite<u32>),
        (0x0040 => @END),
    }
}
